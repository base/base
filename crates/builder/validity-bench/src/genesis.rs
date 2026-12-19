//! Benchmark genesis: funded senders, watched accounts, the gate storage contract, and the
//! Denim-at-genesis chain configuration.

use std::{collections::BTreeMap, sync::Arc, time::Instant};

use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{Address, B64, B256, Bytes, U256, address, bytes};
use base_common_consensus::JovianExtraData;
use base_execution_chainspec::BaseChainSpec;
use base_test_utils::build_test_genesis_everest;
use eyre::Result;
use serde::Serialize;
use serde_json::json;

use crate::{GateKind, WorkloadArgs};

/// One ether in wei.
pub const ETHER: u128 = 1_000_000_000_000_000_000;

/// Runtime code that stores calldata word 1 into the slot named by calldata word 0:
/// `PUSH1 0x20 CALLDATALOAD PUSH1 0x00 CALLDATALOAD SSTORE STOP`.
pub const STORAGE_WRITER_CODE: Bytes = bytes!("6020356000355500");

/// Address of the storage-writer contract whose slots gates and filler predicates watch.
pub const STORAGE_CONTRACT: Address = address!("0x00000000000000000000000000000000000ba5e1");

/// Recipient of every generated value transfer.
pub const SINK: Address = address!("0x000000000000000000000000000000000005151c");

/// Fee recipient requested in every payload attribute.
pub const FEE_RECIPIENT: Address = address!("0x00000000000000000000000000000000000fee00");

/// Balance a balance gate must reach to be open.
pub const BALANCE_GATE_OPEN: u128 = 2 * ETHER;

/// Per-sender genesis balance for validity and churn senders: enough for an hour of recycled
/// sends to be included at a fee cap of 10 000 gwei.
pub const VALIDITY_SENDER_BALANCE: u128 = 100 * ETHER;

/// Per-sender genesis balance for ordinary-traffic senders.
pub const ORDINARY_SENDER_BALANCE: u128 = 1_000 * ETHER;

/// Genesis balance of the gate flipper.
pub const FLIPPER_BALANCE: u128 = 1_000_000 * ETHER;

/// Disjoint storage-slot ranges of [`STORAGE_CONTRACT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotSpace;

impl SlotSpace {
    /// Slot of storage gate `gate`.
    pub fn gate(gate: usize) -> U256 {
        (U256::from(1) << 64) + U256::from(gate)
    }

    /// Slot of shared filler location `location`.
    pub fn shared(location: usize) -> U256 {
        (U256::from(2) << 64) + U256::from(location)
    }

    /// Distinct, never-written slot for filler `filler` of transaction `index`.
    pub fn diverse(index: u64, filler: usize) -> U256 {
        (U256::from(3) << 64) + (U256::from(index) << 8) + U256::from(filler)
    }

    /// Scratch slot written by ordinary storage traffic; never watched.
    pub fn scratch(word: u64) -> U256 {
        (U256::from(4) << 64) + U256::from(word)
    }

    /// Genesis value of shared filler location `location`; never zero.
    pub fn shared_value(location: usize) -> U256 {
        U256::from(location as u64 + 1)
    }
}

/// Gates and shared watched locations allocated in genesis.
#[derive(Debug, Clone, Serialize)]
pub struct GenesisLayout {
    /// Kind of every gate.
    pub gate_kind: GateKind,
    /// Gates per class.
    pub gates_per_class: usize,
    /// Number of eligibility phases.
    pub phases: usize,
    /// Balance-gate accounts, indexed by gate; empty for storage gates.
    pub gate_accounts: Vec<Address>,
    /// Shared watched accounts, indexed by location.
    pub watched_accounts: Vec<Address>,
}

impl GenesisLayout {
    /// Total gates: the open class, one class per phase, and the dormant class.
    pub const fn gate_count(&self) -> usize {
        self.gates_per_class * (self.phases + 2)
    }

    /// First gate of the open class.
    pub const fn open_gates(&self) -> usize {
        0
    }

    /// First gate of phase `phase`.
    pub const fn phase_gates(&self, phase: usize) -> usize {
        self.gates_per_class * (phase + 1)
    }

    /// First gate of the dormant class.
    pub const fn dormant_gates(&self) -> usize {
        self.gates_per_class * (self.phases + 1)
    }

    /// Whether `gate` is open at genesis.
    pub const fn initially_open(&self, gate: usize) -> bool {
        gate < self.gates_per_class
    }
}

/// Funded accounts and the timings of building them into a chain spec.
#[derive(Debug)]
pub struct BenchGenesis {
    /// Chain spec with Denim and Everest active at genesis.
    pub chain_spec: Arc<BaseChainSpec>,
    /// Genesis accounts.
    pub accounts: usize,
    /// Milliseconds spent assembling the genesis allocation.
    pub alloc_ms: f64,
    /// Milliseconds spent building the chain spec, including the genesis state root.
    pub chain_spec_ms: f64,
}

/// Addresses funded by [`BenchGenesis::build`].
#[derive(Debug)]
pub struct FundedAccounts<'a> {
    /// Validity senders.
    pub validity: &'a [Address],
    /// Churn senders.
    pub churn: &'a [Address],
    /// Ordinary-traffic senders.
    pub ordinary: &'a [Address],
    /// Gate flipper.
    pub flipper: Address,
}

impl BenchGenesis {
    /// Builds the genesis and chain spec.
    pub fn build(
        args: &WorkloadArgs,
        layout: &GenesisLayout,
        funded: FundedAccounts<'_>,
    ) -> Result<Self> {
        let started = Instant::now();
        let mut genesis = build_test_genesis_everest();
        genesis.gas_limit = args.gas_limit;
        genesis.timestamp = args.genesis_timestamp;
        let mut alloc = std::mem::take(&mut genesis.alloc);
        let fund = |alloc: &mut BTreeMap<Address, GenesisAccount>, address, wei: u128| {
            alloc.insert(address, GenesisAccount::default().with_balance(U256::from(wei)));
        };
        for &address in funded.validity.iter().chain(funded.churn) {
            fund(&mut alloc, address, VALIDITY_SENDER_BALANCE);
        }
        for &address in funded.ordinary {
            fund(&mut alloc, address, ORDINARY_SENDER_BALANCE);
        }
        fund(&mut alloc, funded.flipper, FLIPPER_BALANCE);
        for &address in &layout.watched_accounts {
            fund(&mut alloc, address, ETHER);
        }
        for (gate, &address) in layout.gate_accounts.iter().enumerate() {
            let wei = if layout.initially_open(gate) { BALANCE_GATE_OPEN } else { ETHER };
            fund(&mut alloc, address, wei);
        }
        let mut storage: BTreeMap<B256, B256> = (0..layout.watched_accounts.len())
            .map(|location| {
                (SlotSpace::shared(location).into(), SlotSpace::shared_value(location).into())
            })
            .collect();
        if layout.gate_kind == GateKind::Storage {
            storage.extend(
                (0..layout.gates_per_class)
                    .map(|gate| (SlotSpace::gate(gate).into(), B256::from(U256::from(1)))),
            );
        }
        alloc.insert(
            STORAGE_CONTRACT,
            GenesisAccount::default()
                .with_code(Some(STORAGE_WRITER_CODE))
                .with_storage(Some(storage)),
        );
        let accounts = alloc.len();
        genesis.alloc = alloc;
        genesis.config.extra_fields.insert(
            "base".into(),
            json!({ "azul": 0, "beryl": 0, "cobalt": 0, "denim": 0, "everest": 0 }),
        );
        let alloc_ms = started.elapsed().as_secs_f64() * 1e3;

        let started = Instant::now();
        let chain_spec = Self::chain_spec(genesis)?;
        Ok(Self {
            chain_spec,
            accounts,
            alloc_ms,
            chain_spec_ms: started.elapsed().as_secs_f64() * 1e3,
        })
    }

    /// Writes Jovian extra data, which needs the chain's own base-fee parameters, then builds
    /// the chain spec. The parameters are read from an allocation-free copy so the large
    /// genesis state root is computed only once.
    fn chain_spec(mut genesis: Genesis) -> Result<Arc<BaseChainSpec>> {
        let alloc = std::mem::take(&mut genesis.alloc);
        let params = BaseChainSpec::from_genesis(genesis.clone())
            .base_fee_params_at_timestamp(genesis.timestamp);
        genesis.alloc = alloc;
        genesis.extra_data = JovianExtraData::encode(B64::ZERO, params, 0)?;
        Ok(Arc::new(BaseChainSpec::from_genesis(genesis)))
    }
}
