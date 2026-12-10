//! The transaction mix of the sampled public chain, and a seeded generator of signed transactions
//! that follow it: shares by type, calldata and gas-used buckets, the authorization count of
//! EIP-7702 transactions and how skewed senders are, read from `fixtures/mainnet_mix.json`.
//!
//! Calls go to a gas burner, a contract that loops until the call's gas is spent, so gas used and
//! calldata size follow the sample; the opcodes and the calldata bytes do not. The validity share is not observable on
//! chain: it is a parameter. Shapes the sample does not have (the 0x79 type: none in it) are not
//! generated. The spam kinds are the bad transactions of the spam scenario.

use alloy_consensus::{TxEip1559, TxEip7702, TxLegacy};
use alloy_eips::{
    eip2718::Encodable2718,
    eip7702::{Authorization, SignedAuthorization},
};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, hex};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::test_utils::{generate_signer_from_seed, sign_base_tx, validity_expiry};
use base_common_consensus::BaseTypedTransaction;
use base_mempool_rpc::{ValidityOperator, ValidityPredicate};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::Value;

use crate::load::Tx;

/// One gwei in wei.
pub(crate) const GWEI: u128 = 1_000_000_000;

/// Runtime code of the gas burner: `while gas() >= 5000 {}`. A call spends all of its gas but
/// the last 5,000 at most, whatever its input.
pub(crate) const BURNER_CODE: &[u8] = &hex!("5b6113885a10600c576000565b00");
/// Runtime code of the slot setter: `sstore(0, calldataload(0))`. The validity scenarios point
/// their storage predicates at its slot 0.
pub(crate) const SETTER_CODE: &[u8] = &hex!("60003560005500");
/// Gas the setter's call takes, with margin: a fresh slot write costs 22.1k.
pub(crate) const SETTER_GAS: u64 = 50_000;

/// Gas per byte of calldata the transaction must at least pay: the calldata floor counts a
/// nonzero byte as 4 tokens of 10 gas.
const FLOOR_GAS_PER_BYTE: u64 = 40;
/// Gas the burner's call needs beyond the intrinsic gas and the calldata floor.
const CALL_MARGIN: u64 = 10_000;
/// Gas one EIP-7702 authorization costs at most.
const AUTHORIZATION_GAS: u64 = 25_000;
/// Most transactions the generator plans for one sender within one block, so that at a high
/// rate a frequent sender stays under the pool's account cap of 16.
const PER_SENDER_PER_BLOCK: u32 = 8;

/// Init code that returns `runtime` as the contract's code.
pub(crate) fn init_code(runtime: &[u8]) -> Bytes {
    let len = u8::try_from(runtime.len()).expect("a short contract");
    // PUSH1 len PUSH1 12 PUSH1 0 CODECOPY PUSH1 len PUSH1 0 RETURN, then the runtime at 12.
    let header = [0x60, len, 0x60, 12, 0x60, 0, 0x39, 0x60, len, 0x60, 0, 0xf3];
    [header.as_slice(), runtime].concat().into()
}

/// Shares and buckets of the sampled public chain.
#[derive(Debug, Clone)]
pub(crate) struct Mix {
    /// Share of legacy transactions.
    pub(crate) legacy: f64,
    /// Share of EIP-7702 transactions.
    pub(crate) eip7702: f64,
    /// Share of plain transfers among the rest; the others are calls.
    pub(crate) transfers: f64,
    /// EIP-7702 authorization counts and their weights.
    pub(crate) authorizations: Vec<(usize, f64)>,
    /// Calldata sizes in bytes, `[low, high)`, and their shares.
    pub(crate) calldata: Vec<(u64, u64, f64)>,
    /// Gas used, `[low, high)`, and their shares.
    pub(crate) gas: Vec<(u64, u64, f64)>,
    /// Exponent of the senders' Zipf law.
    pub(crate) zipf: f64,
    /// Block gas limit.
    pub(crate) gas_limit: u64,
    /// Block interval in milliseconds.
    pub(crate) interval_ms: u64,
    /// Transactions per second a block at the gas limit holds: the peak rate.
    pub(crate) peak_tx_s: f64,
    /// Share of the valid transactions carrying validity predicates: a parameter.
    pub(crate) validity: f64,
    /// Where the sample comes from, for the reports.
    pub(crate) source: String,
}

impl Mix {
    /// The sampled public chain's mix, with `validity` as the validity share.
    pub(crate) fn sampled(validity: f64) -> Self {
        let json: Value = serde_json::from_str(include_str!("../fixtures/mainnet_mix.json"))
            .expect("the fixture is JSON");
        let number = |value: &Value| value.as_f64().expect("a number");
        let types = &json["type_shares"];
        let buckets = |object: &Value| -> Vec<(u64, u64, f64)> {
            let object = object.as_object().expect("buckets");
            object
                .iter()
                .filter_map(|(range, share)| {
                    let share = share.as_f64()?;
                    let (low, high) = match range.strip_prefix(">=") {
                        Some(low) => {
                            let low: u64 = low.parse().ok()?;
                            (low, low * 2)
                        }
                        None => {
                            let (low, high) = range.split_once('-')?;
                            (low.parse().ok()?, high.parse().ok()?)
                        }
                    };
                    Some((low, high, share))
                })
                .collect()
        };
        let authorizations = json["eip7702_auth_count_histogram"]
            .as_object()
            .expect("a histogram")
            .iter()
            .map(|(count, weight)| (count.parse().expect("a count"), number(weight)))
            .collect();
        Self {
            legacy: number(&types["legacy"]),
            eip7702: number(&types["eip7702"]),
            transfers: number(&json["calls"]["plain_transfer_share_estimate"]),
            authorizations,
            calldata: buckets(&json["calldata_bytes_buckets"]),
            gas: buckets(&json["gas_used_buckets"]),
            zipf: number(&json["senders"]["zipf_exponent_top1000"]),
            gas_limit: number(&json["blocks_stats"]["gas_limit"]["p50"]) as u64,
            interval_ms: number(&json["blocks_stats"]["interval_ms"]["p50"]) as u64,
            peak_tx_s: number(&json["rates"]["tx_per_s_at_gas_limit"]),
            validity,
            source: format!(
                "blocks {}..={} of the sampled public chain, taken {}",
                json["block_range"][0],
                json["block_range"][1],
                json["taken_at"].as_str().unwrap_or("?"),
            ),
        }
    }
}

/// What a generated transaction is, and so the verdict it should get.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Kind {
    /// A valid transaction of the mix.
    Valid,
    /// A valid transaction of the honest traffic a scenario measures apart.
    Honest,
    /// A valid validity transaction a scenario fills a budget with.
    Filler,
    /// A transaction that sets the setter's slot.
    Setter,
    /// Spam: a sender with no funds.
    Unfunded,
    /// Spam: a nonce the sender already used.
    NonceLow,
    /// Spam: a nonce 100 past the sender's next one, parked.
    NonceGap,
    /// Spam: the same bytes as a valid transaction, sent again.
    Duplicate,
    /// Spam: a replacement of a valid transaction at the same fees.
    NoBump,
    /// Spam: an EIP-7702 transaction of 15 authorizations from a sender with no funds.
    Authorities,
    /// Spam: a fee cap of zero.
    FeeCapZero,
}

impl Kind {
    /// The spam kinds, in the order the spam scenario runs them alone.
    pub(crate) const SPAM: [Self; 7] = [
        Self::Unfunded,
        Self::NonceLow,
        Self::NonceGap,
        Self::Duplicate,
        Self::NoBump,
        Self::Authorities,
        Self::FeeCapZero,
    ];

    /// Whether a pool should hold it.
    pub(crate) const fn valid(self) -> bool {
        matches!(self, Self::Valid | Self::Honest | Self::Filler | Self::Setter)
    }
}

/// The shape of a transaction to sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    Legacy,
    Transfer,
    /// A call to the burner with this much calldata.
    Call(usize),
    /// An EIP-7702 call to the burner with this many authorizations.
    Eip7702(usize),
}

/// A transaction to sign.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) signer: PrivateKeySigner,
    pub(crate) nonce: u64,
    pub(crate) shape: Shape,
    pub(crate) gas_limit: u64,
    /// The fee cap; the tip is `tip`.
    pub(crate) max_fee: u128,
    pub(crate) tip: u128,
    pub(crate) to: Address,
    /// Wei sent.
    pub(crate) value: u128,
    /// Calldata of a call, when not random bytes of the shape's size.
    pub(crate) input: Option<Bytes>,
    pub(crate) validity: Vec<ValidityPredicate>,
    pub(crate) kind: Kind,
}

impl Plan {
    /// A transfer of one wei from `signer` to itself, tipping `tip` gwei.
    pub(crate) fn transfer(signer: &PrivateKeySigner, nonce: u64, tip: u128, kind: Kind) -> Self {
        Self {
            signer: signer.clone(),
            nonce,
            shape: Shape::Transfer,
            gas_limit: 21_000,
            max_fee: (100 + tip) * GWEI,
            tip: tip * GWEI,
            to: signer.address(),
            value: 1,
            input: None,
            validity: Vec::new(),
            kind,
        }
    }

    /// A call from `signer` to `to` with `input`, tipping `tip` gwei.
    pub(crate) fn call(
        signer: &PrivateKeySigner,
        nonce: u64,
        to: Address,
        input: Bytes,
        gas_limit: u64,
        tip: u128,
        kind: Kind,
    ) -> Self {
        Self {
            signer: signer.clone(),
            nonce,
            shape: Shape::Call(input.len()),
            gas_limit,
            max_fee: (100 + tip) * GWEI,
            tip: tip * GWEI,
            to,
            value: 0,
            input: Some(input),
            validity: Vec::new(),
            kind,
        }
    }

    /// Signs the plan for chain `chain_id`. Random calldata and authorities are seeded by the
    /// sender and nonce, so the same plan signs to the same bytes.
    pub(crate) fn sign(&self, chain_id: u64) -> Tx<Kind> {
        let address = self.signer.address();
        let seed = u64::from_be_bytes(address[..8].try_into().expect("8 bytes")) ^ self.nonce;
        let mut rng = StdRng::seed_from_u64(seed);
        // Calldata shaped like ABI words: 12 zero bytes, then 20 random ones, as an address or an
        // amount pads, so it compresses about as call data does rather than not at all.
        let random = |rng: &mut StdRng, len: usize| -> Bytes {
            let mut input = vec![0u8; len];
            for word in input.chunks_mut(32) {
                let start = word.len().min(12);
                rng.fill(&mut word[start..]);
            }
            input.into()
        };
        let tx = match self.shape {
            Shape::Legacy => BaseTypedTransaction::Legacy(TxLegacy {
                chain_id: Some(chain_id),
                nonce: self.nonce,
                gas_price: self.max_fee,
                gas_limit: self.gas_limit,
                to: TxKind::Call(self.to),
                value: U256::from(self.value),
                input: Bytes::new(),
            }),
            Shape::Transfer | Shape::Call(_) => {
                let input = match (&self.input, self.shape) {
                    (Some(input), _) => input.clone(),
                    (None, Shape::Call(len)) => random(&mut rng, len),
                    _ => Bytes::new(),
                };
                BaseTypedTransaction::Eip1559(TxEip1559 {
                    chain_id,
                    nonce: self.nonce,
                    gas_limit: self.gas_limit,
                    max_fee_per_gas: self.max_fee,
                    max_priority_fee_per_gas: self.tip,
                    to: TxKind::Call(self.to),
                    value: U256::from(self.value),
                    input,
                    ..Default::default()
                })
            }
            Shape::Eip7702(count) => {
                let authorization_list = (0..count)
                    .map(|_| {
                        let authority =
                            PrivateKeySigner::from_bytes(&B256::from(rng.random::<[u8; 32]>()))
                                .expect("a key");
                        authorize(&authority, chain_id, self.to, 0)
                    })
                    .collect();
                BaseTypedTransaction::Eip7702(TxEip7702 {
                    chain_id,
                    nonce: self.nonce,
                    gas_limit: self.gas_limit,
                    max_fee_per_gas: self.max_fee,
                    max_priority_fee_per_gas: self.tip,
                    to: self.to,
                    authorization_list,
                    input: self.input.clone().unwrap_or_default(),
                    ..Default::default()
                })
            }
        };
        let raw = sign_base_tx(&self.signer, tx).expect("signs").encoded_2718().into();
        let validity = (!self.validity.is_empty()).then(|| self.validity.clone());
        Tx { raw, validity, kind: self.kind }
    }

    /// Signs `plans` on every core.
    pub(crate) fn sign_all(plans: &[Self], chain_id: u64) -> Vec<Tx<Kind>> {
        let threads = std::thread::available_parallelism().map_or(4, usize::from);
        let chunk = plans.len().div_ceil(threads).max(1);
        std::thread::scope(|scope| {
            let signers: Vec<_> = plans
                .chunks(chunk)
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk.iter().map(|plan| plan.sign(chain_id)).collect::<Vec<_>>()
                    })
                })
                .collect();
            signers.into_iter().flat_map(|signer| signer.join().expect("signs")).collect()
        })
    }
}

/// `authority`'s signed authorization to delegate to `to` at `nonce`.
pub(crate) fn authorize(
    authority: &PrivateKeySigner,
    chain_id: u64,
    to: Address,
    nonce: u64,
) -> SignedAuthorization {
    let authorization = Authorization { chain_id: U256::from(chain_id), address: to, nonce };
    let signature = authority.sign_hash_sync(&authorization.signature_hash()).expect("signs");
    authorization.into_signed(signature)
}

/// `count` signers named `kind`, the same in every run.
pub(crate) fn signers(kind: &str, count: usize) -> Vec<PrivateKeySigner> {
    (0..count).map(|n| generate_signer_from_seed(&format!("bench2/{kind}/{n}"))).collect()
}

/// A seeded generator of the mix, over funded senders that each start at nonce 1 (their
/// funding deposit used nonce 0).
#[derive(Debug)]
pub(crate) struct Generator {
    pub(crate) mix: Mix,
    pub(crate) senders: Vec<PrivateKeySigner>,
    pub(crate) nonces: Vec<u64>,
    /// Unfunded senders of the spam.
    pub(crate) poor: Vec<PrivateKeySigner>,
    /// The burner's address.
    pub(crate) burner: Address,
    /// Cumulative Zipf weights of the senders.
    cdf: Vec<f64>,
    /// The block slot each sender last sent in, and how many it sent there.
    slots: Vec<(u64, u32)>,
    /// Recent valid plans, which the spam sends again or replaces.
    recent: Vec<Plan>,
    rng: StdRng,
}

impl Generator {
    /// A generator of `mix` from `senders`, calling `burner`.
    pub(crate) fn new(
        mix: Mix,
        senders: Vec<PrivateKeySigner>,
        burner: Address,
        seed: u64,
    ) -> Self {
        let mut total = 0.0;
        let cdf = (1..=senders.len())
            .map(|rank| {
                total += (rank as f64).powf(-mix.zipf);
                total
            })
            .collect();
        Self {
            mix,
            nonces: vec![1; senders.len()],
            slots: vec![(u64::MAX, 0); senders.len()],
            senders,
            poor: signers("poor", 1_000),
            burner,
            cdf,
            recent: Vec::new(),
            rng: StdRng::seed_from_u64(seed),
        }
    }

    /// A sender by the Zipf law, skipping those that sent their share of block `slot` already.
    fn sender(&mut self, slot: u64) -> usize {
        let total = *self.cdf.last().expect("senders");
        let mut index =
            self.cdf.partition_point(|&weight| weight < self.rng.random::<f64>() * total);
        loop {
            let index_slot = &mut self.slots[index];
            if index_slot.0 != slot {
                *index_slot = (slot, 0);
            }
            if index_slot.1 < PER_SENDER_PER_BLOCK {
                index_slot.1 += 1;
                return index;
            }
            index = (index + 1) % self.senders.len();
        }
    }

    fn pick(&mut self, buckets: &[(u64, u64, f64)]) -> u64 {
        let total: f64 = buckets.iter().map(|bucket| bucket.2).sum();
        let mut roll = self.rng.random::<f64>() * total;
        for &(low, high, share) in buckets {
            if roll < share {
                return self.rng.random_range(low..high.max(low + 1));
            }
            roll -= share;
        }
        buckets.last().map_or(0, |bucket| bucket.0)
    }

    /// The next valid transaction of the mix, due in block slot `slot` of a chain at `head`,
    /// tipping 1 to 4 gwei.
    pub(crate) fn next(&mut self, slot: u64, head: u64, kind: Kind) -> Plan {
        let sender = self.sender(slot);
        let roll: f64 = self.rng.random();
        let shape = if roll < self.mix.legacy {
            Shape::Legacy
        } else if roll < self.mix.legacy + self.mix.eip7702 {
            let total: f64 = self.mix.authorizations.iter().map(|(_, weight)| weight).sum();
            let mut pick = self.rng.random::<f64>() * total;
            let count = self
                .mix
                .authorizations
                .iter()
                .find(|(_, weight)| {
                    pick -= weight;
                    pick < 0.0
                })
                .map_or(1, |(count, _)| *count);
            Shape::Eip7702(count)
        } else if self.rng.random_bool(self.mix.transfers) {
            Shape::Transfer
        } else {
            Shape::Call(self.pick(&self.mix.calldata.clone()) as usize)
        };
        let floor = match shape {
            Shape::Legacy | Shape::Transfer => 21_000,
            Shape::Call(len) => 21_000 + FLOOR_GAS_PER_BYTE * len as u64 + CALL_MARGIN,
            Shape::Eip7702(count) => 21_000 + AUTHORIZATION_GAS * count as u64 + CALL_MARGIN,
        };
        let gas_limit = match shape {
            Shape::Legacy | Shape::Transfer => 21_000,
            _ => self.pick(&self.mix.gas.clone()).clamp(floor, self.mix.gas_limit / 4),
        };
        let tip = self.rng.random_range(1..=4);
        let validity = if self.rng.random_bool(self.mix.validity) && shape != Shape::Legacy {
            let balance = ValidityPredicate::Balance {
                address: self.senders[sender].address(),
                op: ValidityOperator::GreaterThanOrEqual,
                value: U256::ONE,
            };
            vec![balance, validity_expiry(head)]
        } else {
            Vec::new()
        };
        let to = match shape {
            Shape::Legacy | Shape::Transfer => {
                self.senders[self.rng.random_range(0..self.senders.len())].address()
            }
            _ => self.burner,
        };
        let plan = Plan {
            signer: self.senders[sender].clone(),
            nonce: self.nonces[sender],
            shape,
            gas_limit,
            max_fee: (100 + tip) * GWEI,
            tip: tip * GWEI,
            to,
            value: u128::from(matches!(shape, Shape::Legacy | Shape::Transfer)),
            input: None,
            validity,
            kind,
        };
        self.nonces[sender] += 1;
        if self.recent.len() < 1_024 {
            self.recent.push(plan.clone());
        } else {
            let index = self.rng.random_range(0..self.recent.len());
            self.recent[index] = plan.clone();
        }
        plan
    }

    /// A bad transaction of `kind`, one of [`Kind::SPAM`].
    pub(crate) fn spam(&mut self, kind: Kind, slot: u64, head: u64) -> Plan {
        let poor = self.poor[self.rng.random_range(0..self.poor.len())].clone();
        let index = self.rng.random_range(0..self.recent.len().max(1));
        let mut plan =
            self.recent.get(index).cloned().unwrap_or_else(|| self.next(slot, head, Kind::Valid));
        plan.kind = kind;
        match kind {
            Kind::Unfunded => {
                plan.signer = poor;
                plan.nonce = 0;
            }
            Kind::NonceLow => plan.nonce = 0,
            Kind::NonceGap => plan.nonce += 100,
            Kind::Duplicate => {}
            Kind::NoBump => plan.to = Address::from(self.rng.random::<[u8; 20]>()),
            Kind::Authorities => {
                plan.signer = poor;
                plan.nonce = 0;
                plan.shape = Shape::Eip7702(15);
                plan.to = self.burner;
                plan.gas_limit = 21_000 + AUTHORIZATION_GAS * 15 + CALL_MARGIN;
                plan.validity.clear();
            }
            Kind::FeeCapZero => {
                plan.max_fee = 0;
                plan.tip = 0;
            }
            _ => unreachable!("not a spam kind: {kind:?}"),
        }
        plan
    }
}
