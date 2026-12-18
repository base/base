//! Deterministic validity, ordinary, and gate-flip transaction generation.

use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_execution_txpool::{ValidityOperator, ValidityPredicate};
use eyre::Result;
use rayon::prelude::*;
use serde::Serialize;

use crate::{
    BALANCE_GATE_OPEN, Diversity, DrawTag, ETHER, GateKind, GenesisLayout, KeyRole,
    MIXED_PREDICATE_COUNTS, PredicateCount, SINK, STORAGE_CONTRACT, SeedStream, SlotSpace,
    WorkloadArgs,
};

/// Intrinsic gas of a plain transaction.
const BASE_GAS: u64 = 21_000;

/// Upper bound on calldata gas per non-zero byte, covering the EIP-7623 floor.
const CALLDATA_GAS_PER_BYTE: u64 = 40;

/// Gas limit of a storage-writer call; a fresh `SSTORE` costs 22,100 gas.
const STORAGE_CALL_GAS: u64 = 60_000;

/// Priority fee of gate flips, high enough to lead every block.
const FLIP_PRIORITY_FEE: u128 = 10_000_000_000;

/// Fee cap of gate flips and ordinary transactions.
const SYSTEM_MAX_FEE: u128 = 200_000_000_000;

/// Eligibility class of a validity transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TxClass {
    /// Gate open at genesis.
    Eligible,
    /// Gate opened and closed by the eligibility phase with this index.
    Phase(usize),
    /// Gate never opens.
    Dormant,
}

/// A signed validity transaction and its predicates.
#[derive(Debug, Clone)]
pub struct ValidityTx {
    /// EIP-2718 encoding.
    pub raw: Bytes,
    /// Transaction hash.
    pub hash: B256,
    /// Predicates submitted with it.
    pub predicates: Vec<ValidityPredicate>,
}

/// One gate change scheduled by an eligibility phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct GateFlip {
    /// Block that includes the flip.
    pub block: u64,
    /// Gate index.
    pub gate: usize,
    /// Whether the flip opens the gate.
    pub open: bool,
}

/// Generates every transaction of the run from the seed.
#[derive(Debug, Clone)]
pub struct Workload {
    /// Seeded randomness.
    pub stream: SeedStream,
    /// Workload knobs.
    pub args: WorkloadArgs,
    /// Gate and watched-location layout.
    pub layout: GenesisLayout,
    /// Chain id of generated transactions.
    pub chain_id: u64,
}

impl Workload {
    /// Derives the genesis layout and generator for `args`.
    pub fn new(args: WorkloadArgs, chain_id: u64) -> Self {
        let stream = SeedStream::new(args.seed);
        let phases = args.flips.len();
        let gates = args.gates_per_phase * (phases + 2);
        let gate_accounts = if args.gate_kind == GateKind::Balance {
            stream
                .signers(KeyRole::Gate, gates)
                .into_iter()
                .map(|signer| signer.address())
                .collect()
        } else {
            Vec::new()
        };
        let watched_accounts = if args.diversity == Diversity::Shared {
            (0..args.shared_locations as u64).map(|location| stream.address(1, location)).collect()
        } else {
            Vec::new()
        };
        let layout = GenesisLayout {
            gate_kind: args.gate_kind,
            gates_per_class: args.gates_per_phase,
            phases,
            gate_accounts,
            watched_accounts,
        };
        Self { stream, args, layout, chain_id }
    }

    /// Eligibility class of transaction `index`.
    pub fn class(&self, index: u64) -> TxClass {
        let draw = self.stream.unit(DrawTag::Class, index, 0);
        let mut bound = self.args.eligible_fraction;
        if draw < bound {
            return TxClass::Eligible;
        }
        for (phase, flip) in self.args.flips.iter().enumerate() {
            bound += flip.fraction;
            if draw < bound {
                return TxClass::Phase(phase);
            }
        }
        TxClass::Dormant
    }

    /// Gate watched by transaction `index`.
    pub fn gate(&self, index: u64) -> usize {
        let offset = (self.stream.word(DrawTag::Gate, index, 0)
            % self.layout.gates_per_class as u64) as usize;
        let first = match self.class(index) {
            TxClass::Eligible => self.layout.open_gates(),
            TxClass::Phase(phase) => self.layout.phase_gates(phase),
            TxClass::Dormant => self.layout.dormant_gates(),
        };
        first + offset
    }

    /// Predicates carried by transaction `index`, including the deadline.
    pub fn predicate_count(&self, index: u64) -> usize {
        match self.args.predicates {
            PredicateCount::Fixed(count) => count,
            PredicateCount::Mixed => {
                let draw = self.stream.word(DrawTag::PredicateCount, index, 0);
                MIXED_PREDICATE_COUNTS[(draw % MIXED_PREDICATE_COUNTS.len() as u64) as usize]
            }
        }
    }

    /// Last block through which transaction `index` stays includable when admitted while
    /// `current_block` is being built.
    pub fn deadline(&self, index: u64, current_block: u64) -> u64 {
        let max = self.args.deadline_blocks;
        let min = self.args.deadline_min_blocks.unwrap_or(max);
        let spread = self.stream.word(DrawTag::Deadline, index, 0) % (max - min + 1);
        current_block + min + spread
    }

    /// Predicates of transaction `index` admitted while `current_block` is being built.
    ///
    /// The list is a block-number deadline, then the class gate, then fillers that always hold:
    /// storage, balance, and nonce comparisons cycling in that order.
    pub fn predicates(&self, index: u64, current_block: u64) -> Vec<ValidityPredicate> {
        let count = self.predicate_count(index);
        let mut predicates = Vec::with_capacity(count);
        predicates.push(ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(self.deadline(index, current_block)),
        });
        if count >= 2 {
            predicates.push(self.gate_predicate(self.gate(index)));
        }
        for filler in 0..count.saturating_sub(2) {
            predicates.push(self.filler(index, filler));
        }
        predicates
    }

    /// Predicate that holds while `gate` is open.
    pub fn gate_predicate(&self, gate: usize) -> ValidityPredicate {
        match self.layout.gate_kind {
            GateKind::Storage => ValidityPredicate::Storage {
                address: STORAGE_CONTRACT,
                slot: SlotSpace::gate(gate),
                mask: U256::MAX,
                op: ValidityOperator::Equal,
                value: U256::from(1),
            },
            GateKind::Balance => ValidityPredicate::Balance {
                address: self.layout.gate_accounts[gate],
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::from(BALANCE_GATE_OPEN),
            },
        }
    }

    /// Filler predicate `filler` of transaction `index`; always satisfied.
    fn filler(&self, index: u64, filler: usize) -> ValidityPredicate {
        match self.args.diversity {
            Diversity::Shared => {
                let location = (self.stream.word(DrawTag::Location, index, filler as u64)
                    % self.layout.watched_accounts.len() as u64)
                    as usize;
                let account = self.layout.watched_accounts[location];
                match filler % 3 {
                    0 => ValidityPredicate::Storage {
                        address: STORAGE_CONTRACT,
                        slot: SlotSpace::shared(location),
                        mask: U256::MAX,
                        op: ValidityOperator::Equal,
                        value: SlotSpace::shared_value(location),
                    },
                    1 => ValidityPredicate::Balance {
                        address: account,
                        op: ValidityOperator::GreaterThanOrEqual,
                        value: U256::from(1),
                    },
                    _ => ValidityPredicate::Nonce {
                        address: account,
                        op: ValidityOperator::Equal,
                        value: U256::ZERO,
                    },
                }
            }
            Diversity::Diverse => {
                let account = self.stream.address(2 + filler as u64, index);
                match filler % 3 {
                    0 => ValidityPredicate::Storage {
                        address: STORAGE_CONTRACT,
                        slot: SlotSpace::diverse(index, filler),
                        mask: U256::MAX,
                        op: ValidityOperator::Equal,
                        value: U256::ZERO,
                    },
                    1 => ValidityPredicate::Balance {
                        address: account,
                        op: ValidityOperator::Equal,
                        value: U256::ZERO,
                    },
                    _ => ValidityPredicate::Nonce {
                        address: account,
                        op: ValidityOperator::Equal,
                        value: U256::ZERO,
                    },
                }
            }
        }
    }

    /// Priority fee of transaction `index` after `bump` fee bumps of 25% each.
    pub fn priority_fee(&self, index: u64, bump: u32) -> u128 {
        let span = (self.args.priority_fee_max - self.args.priority_fee_min) as u64 + 1;
        let base = self.args.priority_fee_min
            + (self.stream.word(DrawTag::PriorityFee, index, 0) % span) as u128;
        Self::bumped(base, bump)
    }

    /// Applies `bump` 25% increases, rounding up so every bump clears a 10% price-bump rule.
    pub const fn bumped(mut fee: u128, bump: u32) -> u128 {
        let mut step = 0;
        while step < bump {
            fee = fee + fee / 4 + 1;
            step += 1;
        }
        fee
    }

    /// Signs transaction `index` with `signer`, admitted while `current_block` is being built.
    pub fn validity_tx(
        &self,
        signer: &PrivateKeySigner,
        index: u64,
        nonce: u64,
        bump: u32,
        current_block: u64,
    ) -> Result<ValidityTx> {
        let input: Bytes = (0..self.args.calldata_bytes)
            .map(|byte| (self.stream.word(DrawTag::Calldata, index, byte as u64) as u8).max(1))
            .collect::<Vec<u8>>()
            .into();
        let tx = TxEip1559 {
            chain_id: self.chain_id,
            nonce,
            gas_limit: BASE_GAS + CALLDATA_GAS_PER_BYTE * self.args.calldata_bytes as u64,
            max_fee_per_gas: Self::bumped(self.args.max_fee_per_gas, bump),
            max_priority_fee_per_gas: self.priority_fee(index, bump),
            to: TxKind::Call(SINK),
            value: U256::from(1),
            access_list: Default::default(),
            input,
        };
        let raw = Self::sign(signer, tx)?;
        Ok(ValidityTx {
            hash: keccak256(&raw),
            raw,
            predicates: self.predicates(index, current_block),
        })
    }

    /// Signs the initial load in parallel: transaction `i` from `signers[i]` at nonce zero.
    pub fn initial_load(
        &self,
        signers: &[PrivateKeySigner],
        current_block: u64,
    ) -> Result<Vec<ValidityTx>> {
        signers
            .par_iter()
            .enumerate()
            .map(|(index, signer)| self.validity_tx(signer, index as u64, 0, 0, current_block))
            .collect()
    }

    /// Gate changes of every eligibility phase, ordered by block.
    pub fn flips(&self) -> Vec<GateFlip> {
        let mut flips = Vec::new();
        for (phase, flip) in self.args.flips.iter().enumerate() {
            let first = self.layout.phase_gates(phase);
            for gate in first..first + self.layout.gates_per_class {
                flips.push(GateFlip { block: flip.on_block, gate, open: true });
                if let Some(off) = flip.off_block {
                    flips.push(GateFlip { block: off, gate, open: false });
                }
            }
        }
        flips.sort_by_key(|flip| (flip.block, flip.gate, flip.open));
        flips
    }

    /// Signs a gate flip. Storage gates are written by `flipper`; balance gates are funded by
    /// `flipper` and drained by their own `gate_signer`, which must be the signer for the
    /// account sending the returned transaction.
    pub fn flip_tx(
        &self,
        flip: GateFlip,
        sender: &PrivateKeySigner,
        nonce: u64,
        flipper: Address,
    ) -> Result<Bytes> {
        let (to, value, input, gas_limit) = match self.layout.gate_kind {
            GateKind::Storage => (
                STORAGE_CONTRACT,
                U256::ZERO,
                Self::storage_call(SlotSpace::gate(flip.gate), U256::from(u8::from(flip.open))),
                STORAGE_CALL_GAS,
            ),
            GateKind::Balance if flip.open => {
                (self.layout.gate_accounts[flip.gate], U256::from(ETHER), Bytes::new(), BASE_GAS)
            }
            GateKind::Balance => (flipper, U256::from(ETHER), Bytes::new(), BASE_GAS),
        };
        Self::sign(
            sender,
            TxEip1559 {
                chain_id: self.chain_id,
                nonce,
                gas_limit,
                max_fee_per_gas: SYSTEM_MAX_FEE,
                max_priority_fee_per_gas: FLIP_PRIORITY_FEE,
                to: TxKind::Call(to),
                value,
                access_list: Default::default(),
                input,
            },
        )
    }

    /// Signs ordinary transaction `sequence` from `sender`: a value transfer, or with
    /// probability `storage_fraction` a scratch-slot write.
    pub fn ordinary_tx(
        &self,
        sender: &PrivateKeySigner,
        nonce: u64,
        sequence: u64,
        storage_fraction: f64,
    ) -> Result<Bytes> {
        let storage = self.stream.unit(DrawTag::Ordinary, sequence, 0) < storage_fraction;
        let fee = self.priority_fee(u64::MAX - sequence, 0);
        let (to, value, input, gas_limit) = if storage {
            let word = self.stream.word(DrawTag::Ordinary, sequence, 1);
            (
                STORAGE_CONTRACT,
                U256::ZERO,
                Self::storage_call(SlotSpace::scratch(word), U256::from(word | 1)),
                STORAGE_CALL_GAS,
            )
        } else {
            (SINK, U256::from(1), Bytes::new(), BASE_GAS)
        };
        Self::sign(
            sender,
            TxEip1559 {
                chain_id: self.chain_id,
                nonce,
                gas_limit,
                max_fee_per_gas: SYSTEM_MAX_FEE,
                max_priority_fee_per_gas: fee,
                to: TxKind::Call(to),
                value,
                access_list: Default::default(),
                input,
            },
        )
    }

    /// Calldata for the storage writer: `slot` then `value`, as 32-byte words.
    fn storage_call(slot: U256, value: U256) -> Bytes {
        let mut input = Vec::with_capacity(64);
        input.extend_from_slice(&slot.to_be_bytes::<32>());
        input.extend_from_slice(&value.to_be_bytes::<32>());
        input.into()
    }

    fn sign(signer: &PrivateKeySigner, tx: TxEip1559) -> Result<Bytes> {
        let signature = signer.sign_hash_sync(&tx.signature_hash())?;
        Ok(tx.into_signed(signature).encoded_2718().into())
    }
}

#[cfg(test)]
mod tests {
    use base_execution_txpool::DEFAULT_MAX_VALIDITY_PREDICATES;
    use clap::Parser;

    use super::*;
    use crate::BenchArgs;

    fn workload(extra: &[&str]) -> Workload {
        let mut argv = vec!["validity-bench"];
        argv.extend_from_slice(extra);
        Workload::new(BenchArgs::try_parse_from(argv).unwrap().workload, 8453)
    }

    #[test]
    fn class_fractions_follow_the_configured_split() {
        let workload = workload(&["--eligible-fraction", "0.2", "--flip", "5:9:0.3"]);
        let classes: Vec<_> = (0..10_000).map(|index| workload.class(index)).collect();
        let eligible = classes.iter().filter(|class| **class == TxClass::Eligible).count();
        let phase = classes.iter().filter(|class| **class == TxClass::Phase(0)).count();
        assert!((1_800..2_200).contains(&eligible), "eligible {eligible}");
        assert!((2_700..3_300).contains(&phase), "phase {phase}");
    }

    #[test]
    fn predicates_lead_with_a_finite_deadline_within_the_ingress_window() {
        let workload = workload(&["--predicates", "16", "--deadline-blocks", "300"]);
        for index in 0..64 {
            let predicates = workload.predicates(index, 11);
            assert_eq!(predicates.len(), 16);
            ValidityPredicate::validate_batch(&predicates, DEFAULT_MAX_VALIDITY_PREDICATES)
                .unwrap();
            ValidityPredicate::validate_block_expiry_bounds(&predicates, 11, 60, 200).unwrap();
        }
    }

    #[test]
    fn gates_of_each_class_are_disjoint() {
        let workload = workload(&[
            "--gates-per-phase",
            "3",
            "--eligible-fraction",
            "0.3",
            "--flip",
            "2:4:0.3",
        ]);
        for index in 0..1_000 {
            let gate = workload.gate(index);
            let open_at_genesis = workload.layout.initially_open(gate);
            assert_eq!(open_at_genesis, workload.class(index) == TxClass::Eligible);
            assert!(gate < workload.layout.gate_count());
        }
    }

    #[test]
    fn signed_transactions_are_reproducible_and_bumps_change_the_hash() {
        let workload = workload(&["--calldata-bytes", "32"]);
        let signer = workload.stream.signer(crate::KeyRole::Validity, 0);
        let first = workload.validity_tx(&signer, 0, 0, 0, 1).unwrap();
        let again = workload.validity_tx(&signer, 0, 0, 0, 1).unwrap();
        let bumped = workload.validity_tx(&signer, 0, 0, 1, 1).unwrap();
        assert_eq!(first.raw, again.raw);
        assert_ne!(first.hash, bumped.hash);
        assert!(workload.priority_fee(0, 1) * 10 >= workload.priority_fee(0, 0) * 11);
    }
}
