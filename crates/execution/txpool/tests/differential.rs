//! Differential test of the old sequencer transaction pool against the new one-tier mempool.
//!
//! The old pool is [`BaseTransactionPool`]: reth's pool, the Base nonce sidecar and the validity
//! pool, built on reth's `MockEthProvider` with the [`BaseTransactionValidator`]. The new pool
//! is the `base-mempool` core [`Pool`](NewPool) fed by the `base-mempool-check` [`Check`]. One
//! fake world (accounts, base fee, timestamp, block number) feeds both with the same signed
//! bytes and the same blocks, and after every step the harness compares what each answered:
//! the admission verdict, each transaction's status, the order of the next block's best
//! transactions, each sender's pending nonce, and what each removed. The pending nonce is
//! reth's highest consecutive pooled nonce on the old side and, on the new side, the txpool
//! RPC's mempool rule mirrored over the core pool's held transactions (the RPC itself reads the
//! actor's read table, which this harness does not run).
//!
//! Every difference is reduced to a signature that starts with the limits it ran under
//! (`default` or `small`). `CLASSIFIED` lists the known signatures with a class and an in-repo
//! source: `Expected` (a README section, a doc comment, or the PR #6763 description documents
//! the new behavior), `Known` (a known finding, tracked by a failing test in `base-mempool`
//! `tests/failing_cases.rs` or a known difference from reth set by the cited code), or
//! `Consequence` (follows from another difference). An entry justified only by default limits
//! starts with `default`.
//!
//! The deterministic tests pin behavior on both pools: `agree_*` pin what both pools do alike,
//! `expected_*` assert the documented new behavior where it differs from the old pool, and
//! `known_*` pin today's difference for a known finding, so they change when that finding is
//! fixed. `differential_random` drives both pools through generated sequences and allows only
//! classified signatures, so it fails only on a new, unclassified difference.
//! `differential_explore` (ignored) runs many seeds and prints every signature with an example;
//! set `DIFF_SEEDS` (count, default 200) and `DIFF_SMALL=1` for small limits.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fmt,
    sync::{Arc, OnceLock},
};

use alloy_consensus::{
    Header, SignableTransaction, TxEip1559, TxEip2930, TxEip7702, TxLegacy,
    transaction::{Recovered, SignerRecoverable},
};
use alloy_eips::{
    BlockNumHash,
    eip2718::Encodable2718,
    eip2930::{AccessList, AccessListItem},
    eip7702::Authorization,
};
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_consensus::{
    BaseBlock, BasePooledTransaction as ConsensusPooledTransaction, BasePrimitives, BaseTxEnvelope,
    TxBase, TxBaseConstants, TxBaseSigned,
};
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use base_common_precompiles::NonceManagerStorage;
use base_execution_base_tx::TxBaseGasSchedule;
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::BaseEvmConfig;
use base_execution_txpool::{
    AccountStateDiff, BaseL1BlockInfo, BaseOrdering, BasePooledTransaction, BaseTransactionPool,
    BaseTransactionValidator, DEFAULT_MAX_VALIDITY_EXPIRY_SECS, GuardLimits, InvalidationCause,
    PoolStore, StateDiffInvalidation, ValidityExpiry,
};
use base_mempool::{
    AccountState, Admission, Block, BudgetLimits, Change, Changes, CodeHash, Config, Env,
    Pool as NewPool, PoolRefusal, Removal, Status, StorageSlot, Wait,
};
use base_mempool_check::{
    Check, CheckConfig, CheckError, CheckRefusal, Head, PooledTx, State, StateError, Submission,
    SubmittedPredicate, Validity,
};
use base_test_utils::build_test_genesis_everest;
use proptest::{
    prelude::*,
    strategy::ValueTree,
    test_runner::{Config as ProptestConfig, RngAlgorithm, TestRng, TestRunner},
};
use reth_execution_types::ChangedAccount;
use reth_primitives_traits::SealedBlock;
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_tasks::Runtime;
use reth_transaction_pool::{
    BlockInfo, CanonicalStateUpdate, Pool as RethPool, PoolConfig, PoolTransaction, PoolUpdateKind,
    SubPoolLimit, TransactionOrigin, TransactionPool, TransactionPoolExt,
    blobstore::InMemoryBlobStore, error::PoolError, validate::EthTransactionValidatorBuilder,
};

/// Base mainnet's chain id, which the old fixture's genesis also uses.
const CHAIN_ID: u64 = 8453;
/// Block gas limit of every block.
const GAS_LIMIT: u64 = 30_000_000;
/// Timestamp of the first head, in seconds.
const GENESIS_SECS: u64 = 1_700_000_000;
/// Seconds between blocks.
const BLOCK_SECS: u64 = 2;
/// Gas a transfer uses when a block includes it.
const TRANSFER_GAS: u64 = 21_000;
/// Base fee of the first block.
const START_BASE_FEE: u64 = 100;
/// Where every transfer sends its value: not a sender, so no sender's balance grows by it.
const RECIPIENT: Address = Address::repeat_byte(0xEE);

/// Shared runtime: the old pool validates on tasks of the runtime it was built in.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
    })
}

/// The test keys: five funded senders and one with no balance.
fn signers() -> &'static [PrivateKeySigner] {
    static SIGNERS: OnceLock<Vec<PrivateKeySigner>> = OnceLock::new();
    SIGNERS.get_or_init(|| {
        (1..=6u8)
            .map(|byte| PrivateKeySigner::from_bytes(&B256::repeat_byte(byte)).expect("key"))
            .collect()
    })
}

/// Starting balance of test sender `index`.
fn start_balance(index: usize) -> U256 {
    // In units of one transfer at a fee cap of 1,000: some senders fund a few, some many, one none.
    const UNITS: [u64; 6] = [4, 2, 40, 1, 1_000, 0];
    U256::from(UNITS[index]) * U256::from(TRANSFER_GAS * 1_000)
}

/// Ethereum transaction types the harness signs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Kind {
    Legacy,
    Eip2930,
    Eip1559,
    Eip7702,
    /// A Base transaction (`0x79`).
    Base,
}

/// The replay namespace of a Base transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum BaseKey {
    /// Nonce key zero: the sender's account nonce.
    Account,
    /// A nonce channel.
    Channel(u64),
    /// The maximum key: a one-time id, valid before `valid_before_ms`.
    Nonceless,
}

/// A validity predicate, in the form each pool takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pred {
    /// The test sender's balance is at least this many transfers' worth at a fee cap of 1,000.
    BalanceAtLeast(usize, u64),
    /// The including block's number is at most this.
    BlockAtMost(u64),
    /// The test sender's account nonce equals this.
    NonceIs(usize, u64),
}

impl Pred {
    fn to_old(self) -> base_execution_txpool::ValidityPredicate {
        use base_execution_txpool::{ValidityOperator, ValidityPredicate};
        match self {
            Self::BalanceAtLeast(sender, units) => ValidityPredicate::Balance {
                address: signers()[sender].address(),
                op: ValidityOperator::GreaterThanOrEqual,
                value: Self::units(units),
            },
            Self::BlockAtMost(number) => ValidityPredicate::BlockNumber {
                op: ValidityOperator::LessThanOrEqual,
                value: U256::from(number),
            },
            Self::NonceIs(sender, nonce) => ValidityPredicate::Nonce {
                address: signers()[sender].address(),
                op: ValidityOperator::Equal,
                value: U256::from(nonce),
            },
        }
    }

    fn to_new(self) -> SubmittedPredicate {
        match self {
            Self::BalanceAtLeast(sender, units) => SubmittedPredicate::Balance {
                address: signers()[sender].address(),
                op: base_mempool::Op::Ge,
                value: Self::units(units),
            },
            Self::BlockAtMost(number) => SubmittedPredicate::BlockNumber {
                op: base_mempool::Op::Le,
                value: U256::from(number),
            },
            Self::NonceIs(sender, nonce) => SubmittedPredicate::Nonce {
                address: signers()[sender].address(),
                op: base_mempool::Op::Eq,
                value: U256::from(nonce),
            },
        }
    }

    fn units(units: u64) -> U256 {
        U256::from(units) * U256::from(TRANSFER_GAS * 1_000)
    }

    /// Whether it holds in a block numbered `number` on `world`.
    fn holds(self, world: &World, number: u64) -> bool {
        match self {
            Self::BalanceAtLeast(sender, units) => {
                world.account(signers()[sender].address()).balance >= Self::units(units)
            }
            Self::BlockAtMost(bound) => number <= bound,
            Self::NonceIs(sender, nonce) => {
                world.account(signers()[sender].address()).nonce == nonce
            }
        }
    }
}

/// A transaction to sign: every field the harness varies.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TxSpec {
    sender: usize,
    nonce: u64,
    kind: Kind,
    max_fee_per_gas: u128,
    /// Ignored for legacy and EIP-2930, whose gas price is `max_fee_per_gas`.
    max_priority_fee_per_gas: u128,
    gas_limit: u64,
    value: U256,
    /// Signer of the EIP-7702 authorization.
    authority: usize,
    /// Replay namespace of a Base transaction.
    key: BaseKey,
    /// Payer of a Base transaction, when not its sender.
    payer: Option<usize>,
    /// End of a nonceless Base transaction's window, in milliseconds.
    valid_before_ms: u64,
    /// Validity predicates.
    predicates: Vec<Pred>,
}

impl TxSpec {
    /// A 21,000-gas EIP-1559 transfer of nothing at fee cap 1,000 and tip 10.
    const fn new(sender: usize, nonce: u64) -> Self {
        Self {
            sender,
            nonce,
            kind: Kind::Eip1559,
            max_fee_per_gas: 1_000,
            max_priority_fee_per_gas: 10,
            gas_limit: TRANSFER_GAS,
            value: U256::ZERO,
            authority: 0,
            key: BaseKey::Account,
            payer: None,
            valid_before_ms: 0,
            predicates: Vec::new(),
        }
    }

    /// A self-paid Base transaction on `key`, at 100,000 gas.
    fn base(sender: usize, key: BaseKey, nonce: u64) -> Self {
        let mut spec = Self::new(sender, nonce).kind(Kind::Base).gas(100_000);
        spec.key = key;
        if key == BaseKey::Nonceless {
            spec.nonce = 0;
            spec.valid_before_ms = (GENESIS_SECS + 10) * 1_000;
        }
        spec
    }

    const fn payer(mut self, payer: usize) -> Self {
        self.payer = Some(payer);
        self
    }

    fn predicates(mut self, predicates: Vec<Pred>) -> Self {
        self.predicates = predicates;
        self
    }

    /// The replay slot it takes: sender, namespace and position.
    const fn slot(&self) -> (usize, BaseKey, u64, Option<usize>) {
        match (self.kind, self.key) {
            (Kind::Base, BaseKey::Nonceless) => {
                (self.sender, BaseKey::Nonceless, self.valid_before_ms, self.payer)
            }
            (Kind::Base, key) => (self.sender, key, self.nonce, None),
            _ => (self.sender, BaseKey::Account, self.nonce, None),
        }
    }

    /// The lane it joins: a nonce sequence, or its own slot when nonceless.
    const fn lane(&self) -> (usize, BaseKey, u64, Option<usize>) {
        match (self.kind, self.key) {
            (Kind::Base, BaseKey::Nonceless) => self.slot(),
            (Kind::Base, key) => (self.sender, key, 0, None),
            _ => (self.sender, BaseKey::Account, 0, None),
        }
    }

    /// Whether it takes an account nonce.
    fn takes_account_nonce(&self) -> bool {
        self.kind != Kind::Base || self.key == BaseKey::Account
    }

    /// The account that pays its fees.
    fn fee_payer(&self) -> usize {
        self.payer.unwrap_or(self.sender)
    }

    const fn kind(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }

    const fn fees(mut self, max_fee_per_gas: u128, max_priority_fee_per_gas: u128) -> Self {
        self.max_fee_per_gas = max_fee_per_gas;
        self.max_priority_fee_per_gas = max_priority_fee_per_gas;
        self
    }

    const fn gas(mut self, gas_limit: u64) -> Self {
        self.gas_limit = gas_limit;
        self
    }

    fn value(mut self, value: u64) -> Self {
        self.value = U256::from(value);
        self
    }

    /// The tip it pays, as both pools read it: the gas price for legacy and EIP-2930.
    const fn tip_cap(&self) -> u128 {
        match self.kind {
            Kind::Legacy | Kind::Eip2930 => self.max_fee_per_gas,
            Kind::Eip1559 | Kind::Eip7702 | Kind::Base => self.max_priority_fee_per_gas,
        }
    }

    /// The tip per gas it pays at `base_fee`, or `None` below it.
    fn effective_tip(&self, base_fee: u64) -> Option<u128> {
        let base_fee = u128::from(base_fee);
        (self.max_fee_per_gas >= base_fee)
            .then(|| self.tip_cap().min(self.max_fee_per_gas - base_fee))
    }

    /// The most it can take from its fee payer: gas limit plus any payer authentication gas,
    /// times fee cap, plus the value of an Ethereum transaction.
    fn max_cost(&self) -> U256 {
        let value = if self.kind == Kind::Base { U256::ZERO } else { self.value };
        let payer_auth = if self.payer.is_some() { TxBaseGasSchedule::K1_AUTH_COST } else { 0 };
        U256::from(self.gas_limit + payer_auth) * U256::from(self.max_fee_per_gas) + value
    }

    /// Signs it, giving the bytes the new pool takes and the transaction the old pool takes.
    fn sign(&self) -> Signed {
        if self.kind == Kind::Base {
            return self.sign_base();
        }
        let signer = &signers()[self.sender];
        let to = TxKind::Call(RECIPIENT);
        let envelope = match self.kind {
            Kind::Legacy => {
                let tx = TxLegacy {
                    chain_id: Some(CHAIN_ID),
                    nonce: self.nonce,
                    gas_price: self.max_fee_per_gas,
                    gas_limit: self.gas_limit,
                    to,
                    value: self.value,
                    input: Bytes::new(),
                };
                let signature = signer.sign_hash_sync(&tx.signature_hash()).expect("sign");
                BaseTxEnvelope::Legacy(tx.into_signed(signature))
            }
            Kind::Eip2930 => {
                let tx = TxEip2930 {
                    chain_id: CHAIN_ID,
                    nonce: self.nonce,
                    gas_price: self.max_fee_per_gas,
                    gas_limit: self.gas_limit,
                    to,
                    value: self.value,
                    access_list: AccessList(vec![AccessListItem {
                        address: RECIPIENT,
                        storage_keys: Vec::new(),
                    }]),
                    input: Bytes::new(),
                };
                let signature = signer.sign_hash_sync(&tx.signature_hash()).expect("sign");
                BaseTxEnvelope::Eip2930(tx.into_signed(signature))
            }
            Kind::Eip1559 => {
                let tx = TxEip1559 {
                    chain_id: CHAIN_ID,
                    nonce: self.nonce,
                    gas_limit: self.gas_limit,
                    max_fee_per_gas: self.max_fee_per_gas,
                    max_priority_fee_per_gas: self.max_priority_fee_per_gas,
                    to,
                    value: self.value,
                    access_list: AccessList::default(),
                    input: Bytes::new(),
                };
                let signature = signer.sign_hash_sync(&tx.signature_hash()).expect("sign");
                BaseTxEnvelope::Eip1559(tx.into_signed(signature))
            }
            Kind::Eip7702 => {
                let authority = &signers()[self.authority];
                let authorization = Authorization {
                    chain_id: U256::from(CHAIN_ID),
                    address: Address::repeat_byte(0xDE),
                    nonce: 0,
                };
                let auth_signature =
                    authority.sign_hash_sync(&authorization.signature_hash()).expect("sign");
                let tx = TxEip7702 {
                    chain_id: CHAIN_ID,
                    nonce: self.nonce,
                    gas_limit: self.gas_limit,
                    max_fee_per_gas: self.max_fee_per_gas,
                    max_priority_fee_per_gas: self.max_priority_fee_per_gas,
                    to: RECIPIENT,
                    value: self.value,
                    access_list: AccessList::default(),
                    authorization_list: vec![authorization.into_signed(auth_signature)],
                    input: Bytes::new(),
                };
                let signature = signer.sign_hash_sync(&tx.signature_hash()).expect("sign");
                BaseTxEnvelope::Eip7702(tx.into_signed(signature))
            }
            Kind::Base => unreachable!("signed by sign_base"),
        };
        let raw: Bytes = envelope.encoded_2718().into();
        let recovered = envelope.try_into_recovered().expect("recover");
        let old = BasePooledTransaction::new(recovered, raw.len());
        self.signed(raw, old)
    }

    /// Attaches the predicates to the old pool's transaction.
    fn signed(&self, raw: Bytes, old: BasePooledTransaction) -> Signed {
        let old = old
            .with_validity_predicates(self.predicates.iter().map(|pred| pred.to_old()).collect());
        Signed { hash: *old.hash(), raw, old, spec: self.clone(), replay_id: None }
    }

    /// Signs a Base transaction, by its sender and its payer.
    fn sign_base(&self) -> Signed {
        let signer = &signers()[self.sender];
        let nonce_key = match self.key {
            BaseKey::Account => U256::ZERO,
            BaseKey::Channel(key) => U256::from(key),
            BaseKey::Nonceless => TxBaseConstants::NONCE_KEY_MAX,
        };
        let tx = TxBase {
            chain_id: CHAIN_ID,
            sender: None,
            nonce_key,
            nonce_sequence: self.nonce,
            valid_after: 0,
            valid_before: self.valid_before_ms,
            max_priority_fee_per_gas: self.max_priority_fee_per_gas,
            max_fee_per_gas: self.max_fee_per_gas,
            gas_limit: self.gas_limit,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: self.payer.map(|payer| signers()[payer].address()),
        };
        let sender_auth = signer.sign_hash_sync(&tx.sender_signature_hash()).expect("sign");
        let payer_auth = self.payer.map_or_else(Bytes::new, |payer| {
            let signature = signers()[payer]
                .sign_hash_sync(&tx.payer_signature_hash(signer.address()))
                .expect("sign");
            let mut auth = TxBaseConstants::K1_AUTHENTICATOR.to_vec();
            auth.extend_from_slice(&signature.as_bytes());
            Bytes::from(auth)
        });
        let replay_id = (self.key == BaseKey::Nonceless).then(|| tx.replay_id(signer.address()));
        let signed =
            TxBaseSigned::new(tx, Bytes::from(sender_auth.as_bytes().to_vec()), payer_auth);
        let pooled = ConsensusPooledTransaction::Base(signed);
        let raw: Bytes = pooled.encoded_2718().into();
        let old =
            BasePooledTransaction::from_pooled(Recovered::new_unchecked(pooled, signer.address()));
        Signed { replay_id, ..self.signed(raw, old) }
    }
}

/// One signed transaction, in the form each pool takes.
#[derive(Debug, Clone)]
struct Signed {
    hash: TxHash,
    raw: Bytes,
    old: BasePooledTransaction,
    spec: TxSpec,
    /// The one-time id of a nonceless Base transaction.
    replay_id: Option<B256>,
}

/// The answer to a submission, as one category both pools map their errors to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Verdict {
    Accepted,
    NonceTooLow,
    ReplacementUnderpriced,
    InsufficientFunds,
    /// Fee cap below a fixed floor: reth's minimum protocol base fee, or zero.
    FeeCapBelowMinimum,
    /// Gas limit times fee cap above the node's transaction fee cap.
    FeeAboveTxFeeCap,
    TipBelowMinimum,
    GasLimit,
    IntrinsicGas,
    Size,
    AccountFull,
    PoolFull,
    AlreadyKnown,
    Eip7702Policy,
    /// A window or predicate that can no longer hold.
    Expired,
    /// A nonceless Base transaction's window ends too far ahead.
    NoncelessWindow,
    /// Validity predicates refused: no or a passed block-number bound, or one too far ahead.
    ValidityRefused,
    Other(String),
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Other(other) => write!(f, "Other({other})"),
            verdict => write!(f, "{verdict:?}"),
        }
    }
}

impl Verdict {
    /// The category of an old pool error, from the variant names of its kind.
    fn of_old(error: &PoolError) -> Self {
        let debug = format!("{:?}", error.kind);
        let debug = format!("{debug} {error}");
        let table: [(&str, Self); 21] = [
            ("payment limit reached", Self::AccountFull),
            ("payer cannot fund", Self::InsufficientFunds),
            ("exceeds the admission window", Self::NoncelessWindow),
            ("intrinsic gas too low", Self::IntrinsicGas),
            ("validity window has elapsed", Self::Expired),
            ("AlreadyImported", Self::AlreadyKnown),
            ("ReplacementUnderpriced", Self::ReplacementUnderpriced),
            ("FeeCapBelowMinimumProtocolFeeCap", Self::FeeCapBelowMinimum),
            ("SpammerExceededCapacity", Self::AccountFull),
            ("DiscardedOnInsert", Self::PoolFull),
            ("NonceNotConsistent", Self::NonceTooLow),
            ("InsufficientFunds", Self::InsufficientFunds),
            ("Overdraft", Self::InsufficientFunds),
            ("ExceedsFeeCap", Self::FeeAboveTxFeeCap),
            ("ExceedsGasLimit", Self::GasLimit),
            ("MaxTxGasLimitExceeded", Self::GasLimit),
            ("GasLimitTooHigh", Self::GasLimit),
            ("IntrinsicGasTooLow", Self::IntrinsicGas),
            ("OversizedData", Self::Size),
            ("Underpriced", Self::TipBelowMinimum),
            ("Eip7702", Self::Eip7702Policy),
        ];
        table.into_iter().find(|(name, _)| debug.contains(name)).map_or_else(
            || Self::Other(format!("{}: {error}", Self::head_word(&debug))),
            |(_, verdict)| verdict,
        )
    }

    /// The category of a check refusal.
    fn of_check(refusal: &CheckRefusal) -> Self {
        match refusal {
            CheckRefusal::NonceTooLow { .. } => Self::NonceTooLow,
            CheckRefusal::GasAboveTxCap { .. } | CheckRefusal::GasAboveBlockLimit { .. } => {
                Self::GasLimit
            }
            CheckRefusal::IntrinsicGasTooLow => Self::IntrinsicGas,
            CheckRefusal::Oversized { .. } => Self::Size,
            CheckRefusal::MaxPriorityFeeBelowMinimum { .. } => Self::TipBelowMinimum,
            CheckRefusal::InsufficientFunds { .. } => Self::InsufficientFunds,
            CheckRefusal::ZeroMaxFee => Self::FeeCapBelowMinimum,
            CheckRefusal::Validity(_) => Self::ValidityRefused,
            CheckRefusal::NoncelessWindowTooFar => Self::NoncelessWindow,
            other => Self::Other(Self::head_word(&format!("{other:?}"))),
        }
    }

    /// The category of a pool refusal.
    fn of_pool(refusal: &PoolRefusal) -> Self {
        match refusal {
            PoolRefusal::ReplaySlotConsumed { .. } => Self::NonceTooLow,
            PoolRefusal::InsufficientFunds { .. } => Self::InsufficientFunds,
            PoolRefusal::ReplacementUnderpriced { .. } => Self::ReplacementUnderpriced,
            PoolRefusal::AccountFull { .. } => Self::AccountFull,
            PoolRefusal::PoolFull { .. } => Self::PoolFull,
            PoolRefusal::Expired(_) => Self::Expired,
            other => Self::Other(Self::head_word(&format!("{other:?}"))),
        }
    }

    fn head_word(debug: &str) -> String {
        debug.split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default().to_owned()
    }
}

/// A transaction's status, normalized: old pending is Ready, old queued, basefee and parked are
/// Parked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum St {
    Ready,
    Parked,
}

/// The chain both pools follow.
#[derive(Debug, Clone)]
struct World {
    accounts: BTreeMap<Address, AccountState>,
    /// Storage; absent is zero. Holds the nonce channels' counters.
    storage: BTreeMap<StorageSlot, U256>,
    /// One-time ids blocks consumed.
    one_time_ids: BTreeSet<B256>,
    number: u64,
    hash: B256,
    timestamp_secs: u64,
    /// Base fee of the next block.
    base_fee: u64,
}

impl World {
    fn new() -> Self {
        let accounts = signers()
            .iter()
            .enumerate()
            .filter(|(index, _)| !start_balance(*index).is_zero())
            .map(|(index, signer)| {
                let state = AccountState {
                    balance: start_balance(index),
                    nonce: 0,
                    code_hash: CodeHash::NONE,
                };
                (signer.address(), state)
            })
            .collect();
        Self {
            accounts,
            storage: BTreeMap::new(),
            one_time_ids: BTreeSet::new(),
            number: 0,
            hash: B256::repeat_byte(0xB0),
            timestamp_secs: GENESIS_SECS,
            base_fee: START_BASE_FEE,
        }
    }

    fn account(&self, address: Address) -> AccountState {
        self.accounts.get(&address).copied().unwrap_or_default()
    }

    /// The storage slot of `sender`'s nonce channel `key`.
    fn channel_slot(sender: usize, key: u64) -> StorageSlot {
        let slot = NonceManagerStorage::nonce_slot(signers()[sender].address(), U256::from(key))
            .expect("nonzero key");
        StorageSlot { address: NonceManagerStorage::ADDRESS, slot }
    }

    /// The next position of `sender`'s nonce channel `key`.
    fn channel(&self, sender: usize, key: u64) -> u64 {
        self.storage
            .get(&Self::channel_slot(sender, key))
            .copied()
            .unwrap_or_default()
            .saturating_to()
    }

    /// Whether the next block can consume `tx`'s replay slot now.
    fn is_next(&self, tx: &Signed) -> bool {
        let spec = &tx.spec;
        match (spec.kind, spec.key) {
            (Kind::Base, BaseKey::Channel(key)) => spec.nonce == self.channel(spec.sender, key),
            (Kind::Base, BaseKey::Nonceless) => {
                spec.valid_before_ms > (self.timestamp_secs + BLOCK_SECS) * 1_000
                    && !self.one_time_ids.contains(&tx.replay_id.expect("nonceless"))
            }
            _ => spec.nonce == self.account(signers()[spec.sender].address()).nonce,
        }
    }

    const fn id(&self) -> BlockNumHash {
        BlockNumHash { number: self.number, hash: self.hash }
    }

    /// The head the new check reads at: no rollup fees.
    fn head(&self) -> Head {
        let fees = L1FeeParams {
            l1_blob_base_fee: Some(U256::ZERO),
            l1_blob_base_fee_scalar: Some(U256::ZERO),
            operator_fee_scalar: Some(U256::ZERO),
            operator_fee_constant: Some(U256::ZERO),
            ..L1FeeParams::default()
        };
        Head::new(self.id(), self.timestamp_secs * 1_000, GAS_LIMIT, BaseUpgrade::Everest, fees)
            .expect("head")
    }

    /// The environment of the next block.
    fn env(&self) -> Env {
        Env {
            number: self.number + 1,
            timestamp_ms: self.timestamp_secs * 1_000,
            base_fee_per_gas: self.base_fee,
            prices: self.head().prices(),
            rules: 0,
        }
    }
}

impl State for World {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        Ok(Self::account(self, address))
    }

    fn code(&self, _address: Address) -> Result<Bytes, StateError> {
        Ok(Bytes::new())
    }

    fn storage(&self, slot: StorageSlot) -> Result<U256, StateError> {
        Ok(self.storage.get(&slot).copied().unwrap_or_default())
    }
}

/// Limits of both pools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Limits {
    /// Each pool's defaults: reth's `PoolConfig::default`, the node's, and `Config::default`.
    Default,
    /// Small limits on both: 4 transactions per account, 6 per old subpool and 6 in the new
    /// regular budget.
    Small,
}

impl Limits {
    /// The tag that starts every signature recorded under these limits.
    const fn tag(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Small => "small",
        }
    }

    fn old_config(self) -> PoolConfig {
        match self {
            Self::Default => PoolConfig::default(),
            Self::Small => {
                let limit = SubPoolLimit { max_txs: 6, max_size: usize::MAX / 4 };
                PoolConfig {
                    pending_limit: limit,
                    basefee_limit: limit,
                    queued_limit: limit,
                    max_account_slots: 4,
                    ..PoolConfig::default()
                }
            }
        }
    }

    fn new_config(self) -> Config {
        match self {
            Self::Default => Config::default(),
            Self::Small => Config {
                regular: BudgetLimits { max_count: 6, max_bytes: usize::MAX / 4 },
                max_account_txs: 4.try_into().expect("nonzero"),
                ..Config::default()
            },
        }
    }
}

type Client = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
type OldPool = BaseTransactionPool<Client, InMemoryBlobStore, BaseEvmConfig>;

/// The old pool, built like the node builds it, on reth's mock provider.
struct OldSide {
    pool: OldPool,
    client: Client,
}

impl OldSide {
    fn new(world: &World, config: PoolConfig) -> Self {
        let _runtime = runtime().enter();
        let mut genesis = build_test_genesis_everest();
        genesis.config.chain_id = CHAIN_ID;
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis));
        let client = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_genesis_block();
        for (address, state) in &world.accounts {
            client.add_account(*address, ExtendedAccount::new(state.nonce, state.balance));
        }
        let evm_config = BaseEvmConfig::base(Arc::clone(&chain_spec));
        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(client.clone(), evm_config)
            .no_eip4844()
            .set_block_gas_limit(GAS_LIMIT)
            .build_with_tasks(Runtime::test(), blob_store.clone())
            .map(|inner| {
                let validator =
                    BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default())
                        .require_l1_data_gas_fee(false);
                let header = Header { timestamp: world.timestamp_secs, ..Default::default() };
                validator.update_l1_block_info::<_, TxEip1559>(&header, &[]);
                validator
            });
        let ordering = BaseOrdering::default();
        let pool = RethPool::new(validator, ordering.clone(), blob_store, config);
        let pool =
            BaseTransactionPool::new(pool, ordering).with_guard_limits(GuardLimits::default());
        pool.set_block_info(BlockInfo {
            last_seen_block_hash: world.hash,
            last_seen_block_number: world.number,
            block_gas_limit: GAS_LIMIT,
            pending_basefee: world.base_fee,
            pending_blob_fee: None,
        });
        Self { pool, client }
    }

    fn submit(&self, world: &World, tx: &Signed) -> Verdict {
        // The raw validity ingress checks the predicates' expiry (`txpool-rpc` `rpc.rs`), then
        // the builder RPC inserts the transaction as private.
        if !tx.spec.predicates.is_empty() {
            let predicates: Vec<_> = tx.spec.predicates.iter().map(|pred| pred.to_old()).collect();
            let expiry = ValidityExpiry::validate_block_expiry_bounds(
                &predicates,
                world.number + 1,
                DEFAULT_MAX_VALIDITY_EXPIRY_SECS,
                world.head().block_interval_ms(),
            );
            if expiry.is_err() {
                return Verdict::ValidityRefused;
            }
        }
        let origin = if tx.spec.predicates.is_empty() {
            TransactionOrigin::External
        } else {
            TransactionOrigin::Private
        };
        let added = runtime().block_on(self.pool.add_transaction(origin, tx.old.clone()));
        match added {
            Ok(_) => Verdict::Accepted,
            Err(error) => Verdict::of_old(&error),
        }
    }

    fn statuses(&self) -> BTreeMap<TxHash, St> {
        let all = self.pool.all_transactions();
        let pending = all.pending.iter().map(|tx| (*tx.hash(), St::Ready));
        let queued = all.queued.iter().map(|tx| (*tx.hash(), St::Parked));
        pending.chain(queued).collect()
    }

    fn best(&self) -> Vec<TxHash> {
        self.pool.best_transactions().map(|tx| *tx.hash()).collect()
    }

    /// The old pool's pending nonce: the mined nonce, or one past reth's highest pooled nonce
    /// consecutive from it.
    fn pending_nonce(&self, world: &World, sender: Address) -> u64 {
        let mined = world.account(sender).nonce;
        self.pool
            .get_highest_consecutive_transaction_by_sender(sender, mined)
            .map_or(mined, |tx| tx.nonce() + 1)
    }

    /// Follows a block, or a reorg to `world`'s head, as reth's maintenance task does.
    fn follow(
        &self,
        world: &World,
        changed: &[Address],
        slots: &[StorageSlot],
        mined: &[TxHash],
        reorg: bool,
    ) {
        for address in changed {
            let state = world.account(*address);
            self.client.add_account(*address, ExtendedAccount::new(state.nonce, state.balance));
        }
        let word = |slot: &StorageSlot| world.storage.get(slot).copied().unwrap_or_default();
        let channels: Vec<(B256, U256)> =
            world.storage.keys().map(|slot| (B256::from(slot.slot), word(slot))).collect();
        self.client.add_account(
            NonceManagerStorage::ADDRESS,
            ExtendedAccount::new(0, U256::ZERO).extend_storage(channels),
        );
        let header = Header {
            number: world.number,
            timestamp: world.timestamp_secs,
            gas_limit: GAS_LIMIT,
            base_fee_per_gas: Some(world.base_fee),
            extra_data: world.hash.to_vec().into(),
            ..Default::default()
        };
        let block = SealedBlock::seal_slow(BaseBlock { header, body: Default::default() });
        let changed_accounts = changed
            .iter()
            .map(|address| {
                let state = world.account(*address);
                ChangedAccount { address: *address, nonce: state.nonce, balance: state.balance }
            })
            .collect();
        self.pool.on_canonical_state_change(CanonicalStateUpdate {
            new_tip: &block,
            pending_block_base_fee: world.base_fee,
            pending_block_blob_fee: None,
            changed_accounts,
            mined_transactions: mined.to_vec(),
            update_kind: if reorg { PoolUpdateKind::Reorg } else { PoolUpdateKind::Commit },
        });
        // The node's state-diff listener: targeted on a commit, a flush on a reorg.
        if reorg {
            self.pool.invalidate_all_tracked(InvalidationCause::Reorg);
        } else {
            let mut diffs: Vec<AccountStateDiff> = changed
                .iter()
                .map(|address| {
                    let state = world.account(*address);
                    AccountStateDiff {
                        balance: Some(state.balance),
                        nonce: Some(state.nonce),
                        ..AccountStateDiff::new(*address)
                    }
                })
                .collect();
            if !slots.is_empty() {
                diffs.push(AccountStateDiff {
                    changed_slots: slots
                        .iter()
                        .map(|slot| (B256::from(slot.slot), word(slot)))
                        .collect(),
                    ..AccountStateDiff::new(NonceManagerStorage::ADDRESS)
                });
            }
            self.pool.invalidate_from_state_diff(&diffs);
        }
    }
}

/// The new pool, fed by the check.
struct NewSide {
    pool: NewPool<PooledTx>,
    check: Check,
}

impl NewSide {
    fn new(world: &World, config: Config) -> Self {
        Self {
            pool: NewPool::new(config, world.id(), world.env()),
            check: Check::new(CheckConfig::new(CHAIN_ID)),
        }
    }

    /// Checks `tx` at the world's head and admits it; returns the verdict and what left.
    fn submit(&mut self, world: &World, tx: &Signed) -> (Verdict, Vec<(TxHash, Removal)>) {
        let validity = Validity {
            predicates: tx.spec.predicates.iter().map(|pred| pred.to_new()).collect(),
            signature: None,
        };
        let submission = Submission { raw: tx.raw.clone(), sender: None, validity };
        let checked = match self.check.check(&world.head(), world, submission) {
            Ok(checked) => checked,
            Err(CheckError::Refused(refusal)) => return (Verdict::of_check(&refusal), Vec::new()),
            Err(CheckError::State(error)) => panic!("world state read failed: {error}"),
        };
        let (admission, effects) = self.pool.admit(checked);
        let removed =
            effects.removed.iter().map(|removed| (removed.hash, removed.reason)).collect();
        let verdict = match admission {
            Admission::Held => Verdict::Accepted,
            Admission::Refused(refusal) => Verdict::of_pool(&refusal),
            Admission::Stale => panic!("checked at the pool's own head"),
        };
        (verdict, removed)
    }

    fn statuses(&self, known: &BTreeMap<TxHash, Signed>) -> BTreeMap<TxHash, (St, Vec<Wait>)> {
        known
            .keys()
            .filter_map(|hash| {
                let info = self.pool.get(hash)?;
                let status = match info.status {
                    Status::Ready => St::Ready,
                    Status::Parked => St::Parked,
                };
                let waits = [Wait::BelowBaseFee, Wait::Funds, Wait::Condition]
                    .into_iter()
                    .filter(|wait| info.waits.contains(*wait))
                    .collect();
                Some((*hash, (status, waits)))
            })
            .collect()
    }

    fn best(&self) -> Vec<TxHash> {
        self.pool.ready().map(|ranked| ranked.hash).collect()
    }

    /// Mirrors the pending-nonce rule of the txpool RPC on a mempool node
    /// (`crates/execution/txpool-rpc/src/mempool.rs`) over the core pool: the mined nonce, then
    /// every account nonce the pool holds (Ready or Parked) that follows it without a gap. The
    /// RPC reads the actor's read table, which this harness does not run, so the comparison
    /// catches status and membership differences that would change the pending nonce, not bugs
    /// in the RPC's own code.
    fn pending_nonce(&self, world: &World, known: &BTreeMap<TxHash, Signed>, sender: usize) -> u64 {
        let pooled: BTreeSet<u64> = known
            .values()
            .filter(|tx| tx.spec.sender == sender && tx.spec.takes_account_nonce())
            .filter(|tx| self.pool.get(&tx.hash).is_some())
            .map(|tx| tx.spec.nonce)
            .collect();
        let mut next = world.account(signers()[sender].address()).nonce;
        while pooled.contains(&next) {
            next += 1;
        }
        next
    }
}

/// How a block moves the next block's base fee.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaseFeeMove {
    Same,
    Up,
    Down,
    /// Times three.
    Spike,
    /// Divided by three, not below 10.
    Crash,
}

impl BaseFeeMove {
    fn apply(self, base_fee: u64) -> u64 {
        match self {
            Self::Same => base_fee,
            Self::Up => base_fee + base_fee / 8,
            Self::Down => (base_fee - base_fee / 8).max(10),
            Self::Spike => base_fee * 3,
            Self::Crash => (base_fee / 3).max(10),
        }
    }
}

/// A change a block makes to an account besides the transactions it includes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum External {
    /// A transaction neither pool saw consumed the sender's next nonce (charging nothing).
    NonceBump,
    /// The sender received this many transfers' worth of fees at a fee cap of 1,000.
    Credit(u64),
    /// The sender spent this many transfers' worth of fees at a fee cap of 1,000.
    Debit(u64),
}

/// A block to build.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockSpec {
    /// Most transactions it includes, from the ones either pool holds.
    include: usize,
    /// Base fee of the block after it.
    base_fee: BaseFeeMove,
    /// Changes outside the included transactions, per sender.
    external: Vec<(usize, External)>,
}

impl BlockSpec {
    const fn empty() -> Self {
        Self { include: 0, base_fee: BaseFeeMove::Same, external: Vec::new() }
    }

    const fn including(include: usize) -> Self {
        Self { include, base_fee: BaseFeeMove::Same, external: Vec::new() }
    }

    const fn base_fee(mut self, base_fee: BaseFeeMove) -> Self {
        self.base_fee = base_fee;
        self
    }

    fn external(mut self, sender: usize, external: External) -> Self {
        self.external.push((sender, external));
        self
    }
}

/// A block applied to both pools, kept to undo it.
#[derive(Debug, Clone)]
struct Mined {
    before: World,
    block: Arc<Block>,
    txs: Vec<Signed>,
}

/// One difference, by signature, with the step that showed it.
#[derive(Debug, Clone)]
struct Diff {
    signature: String,
    detail: String,
}

/// What both pools showed between steps.
#[derive(Debug, Clone, Default)]
struct Snapshot {
    old: BTreeMap<TxHash, St>,
    new: BTreeMap<TxHash, (St, Vec<Wait>)>,
    old_best: Vec<TxHash>,
    new_best: Vec<TxHash>,
    old_nonce: Vec<u64>,
    new_nonce: Vec<u64>,
}

/// Both pools, the world feeding them, and every difference seen.
struct Harness {
    /// The limits both pools run with, the first field of every signature.
    limits: Limits,
    world: World,
    old: OldSide,
    new: NewSide,
    /// Every transaction submitted, by hash.
    known: BTreeMap<TxHash, Signed>,
    /// Hashes in submission order.
    submitted: Vec<TxHash>,
    /// The step of each transaction's latest submission.
    submitted_at: BTreeMap<TxHash, usize>,
    /// The step at which the new pool last started holding each transaction.
    new_arrival: BTreeMap<TxHash, usize>,
    /// Steps of the blocks that lowered the base fee.
    fee_drops: Vec<usize>,
    /// Hashes a block included and no reorg undid.
    included: BTreeSet<TxHash>,
    history: Vec<Mined>,
    /// Senders whose nonce a reorg lowered, with the nonce it lowered from, until a block
    /// raises it back there.
    reorged: BTreeMap<usize, u64>,
    diffs: Vec<Diff>,
    steps: usize,
    trace: Vec<String>,
}

impl Harness {
    fn new(limits: Limits) -> Self {
        let world = World::new();
        let old = OldSide::new(&world, limits.old_config());
        let new = NewSide::new(&world, limits.new_config());
        Self {
            limits,
            world,
            old,
            new,
            known: BTreeMap::new(),
            submitted: Vec::new(),
            submitted_at: BTreeMap::new(),
            new_arrival: BTreeMap::new(),
            fee_drops: Vec::new(),
            included: BTreeSet::new(),
            history: Vec::new(),
            reorged: BTreeMap::new(),
            diffs: Vec::new(),
            steps: 0,
            trace: Vec::new(),
        }
    }

    fn address(sender: usize) -> Address {
        signers()[sender].address()
    }

    fn snapshot(&self) -> Snapshot {
        let senders = 0..signers().len();
        Snapshot {
            old: self.old.statuses(),
            new: self.new.statuses(&self.known),
            old_best: self.old.best(),
            new_best: self.new.best(),
            old_nonce: senders
                .clone()
                .map(|sender| self.old.pending_nonce(&self.world, Self::address(sender)))
                .collect(),
            new_nonce: senders
                .map(|sender| self.new.pending_nonce(&self.world, &self.known, sender))
                .collect(),
        }
    }

    /// Records a difference; its signature starts with the limits tag (`default` or `small`).
    fn record(&mut self, signature: String, detail: String) {
        let signature = format!("{}|{signature}", self.limits.tag());
        self.diffs.push(Diff { signature, detail: format!("step {}: {detail}", self.steps) });
    }

    /// Signs and submits `spec` to both pools; returns the old and new verdicts.
    fn send(&mut self, spec: TxSpec) -> (Verdict, Verdict) {
        let tx = spec.sign();
        self.submit(&tx, "admit")
    }

    /// Submits a transaction already submitted once.
    fn resend(&mut self, hash: TxHash) -> (Verdict, Verdict) {
        let tx = self.known[&hash].clone();
        self.submit(&tx, "resend")
    }

    fn submit(&mut self, tx: &Signed, step: &str) -> (Verdict, Verdict) {
        self.steps += 1;
        let before = self.snapshot();
        let context = self.context(tx, &before);
        if let Entry::Vacant(entry) = self.known.entry(tx.hash) {
            entry.insert(tx.clone());
            self.submitted.push(tx.hash);
        }
        self.submitted_at.insert(tx.hash, self.steps);
        let old = self.old.submit(&self.world, tx);
        let (new, removed) = self.new.submit(&self.world, tx);
        self.trace.push(format!("{step} {:?} -> old {old}, new {new}", tx.spec));
        if old != new {
            let evicted = removed.iter().any(|(_, reason)| *reason == Removal::Evicted);
            let room = match new {
                Verdict::PoolFull if self.room_below(&tx.spec, &before) => ",room_below",
                Verdict::PoolFull => ",no_room_below",
                Verdict::Accepted if old == Verdict::PoolFull && evicted => ",new_evicted",
                _ => "",
            };
            self.record(
                format!("{step}|old={old}|new={new}|{context}{room}"),
                format!("{:?} at base fee {}", tx.spec, self.world.base_fee),
            );
        }
        let after = self.snapshot();
        let reasons = removed.into_iter().collect();
        self.compare(step, &before, &after, &reasons, Some(tx.hash));
        (old, new)
    }

    /// What a submission's signature says about it: its type, whether it takes a held nonce,
    /// follows a gap, pays less than the base fee, or was submitted or included before.
    fn context(&self, tx: &Signed, before: &Snapshot) -> String {
        let spec = &tx.spec;
        let mut flags = Vec::new();
        let held_in_slot = |held: &BTreeMap<TxHash, St>| {
            self.known.values().find(|other| {
                other.hash != tx.hash
                    && other.spec.slot() == spec.slot()
                    && held.contains_key(&other.hash)
            })
        };
        let new_held: BTreeMap<TxHash, St> =
            before.new.iter().map(|(hash, (status, _))| (*hash, *status)).collect();
        match (held_in_slot(&before.old), held_in_slot(&new_held)) {
            (Some(old), Some(new)) => {
                flags.push("replace".to_owned());
                flags.push(Self::replacement_cause(&old.spec, &new.spec, spec).to_owned());
            }
            (Some(_), None) => flags.push("replace_old_only".to_owned()),
            (None, Some(_)) => flags.push("replace_new_only".to_owned()),
            (None, None) => {}
        }
        if self.gapped(spec, before) {
            flags.push("gap".to_owned());
        }
        if spec.max_fee_per_gas < u128::from(self.world.base_fee) {
            flags.push("below_base_fee".to_owned());
        }
        if before.old.contains_key(&tx.hash) || before.new.contains_key(&tx.hash) {
            flags.push("pooled".to_owned());
        } else if self.included.contains(&tx.hash) {
            flags.push("included".to_owned());
        }
        if self.lanes_differ(spec.sender, before) {
            flags.push("lanes_differ".to_owned());
        }
        if flags.is_empty() { "-".to_owned() } else { flags.join(",") }
    }

    /// Which replacement rule separates the pools for `replacement` of `old` (the old pool's
    /// copy) and `new` (the new pool's): reth's rule
    /// (`PriceBumpConfig::is_replacement_underpriced`) against the new pool's
    /// (`Config::replacement_floor`).
    fn replacement_cause(old: &TxSpec, new: &TxSpec, replacement: &TxSpec) -> &'static str {
        let reth_tip = |spec: &TxSpec| match spec.kind {
            Kind::Legacy | Kind::Eip2930 => 0,
            Kind::Eip1559 | Kind::Eip7702 | Kind::Base => spec.max_priority_fee_per_gas,
        };
        let reth_bump = |fee: u128| (fee * 110).div_ceil(100);
        // `BasePooledTransaction::is_replacement_underpriced`: a Base transaction on either side
        // bumps both fees, zero tips included; predicates on both sides need a higher fee cap.
        let reth_underpriced = if old.kind == Kind::Base || replacement.kind == Kind::Base {
            replacement.max_fee_per_gas < reth_bump(old.max_fee_per_gas)
                || reth_tip(replacement) < reth_bump(reth_tip(old))
        } else if !old.predicates.is_empty() && !replacement.predicates.is_empty() {
            replacement.max_fee_per_gas <= old.max_fee_per_gas
        } else {
            replacement.max_fee_per_gas < reth_bump(old.max_fee_per_gas)
                || (reth_tip(old) != 0
                    && reth_tip(replacement) != 0
                    && reth_tip(replacement) < reth_bump(reth_tip(old)))
        };
        let new_bump = |fee: u128| fee + (fee / 10).max(1);
        let new_underpriced = replacement.max_fee_per_gas < new_bump(new.max_fee_per_gas)
            || (new.tip_cap() != 0 && replacement.tip_cap() < new_bump(new.tip_cap()));
        match (reth_underpriced, new_underpriced) {
            (false, false) | (true, true) => "same_rule",
            (true, false) => "reth_rounds_up",
            (false, true) if !old.predicates.is_empty() && !replacement.predicates.is_empty() => {
                "validity_fee_cap_only"
            }
            (false, true) if reth_tip(replacement) == 0 && reth_tip(old) != 0 => "zero_tip",
            (false, true) if reth_tip(old) == 0 && new.tip_cap() != 0 => "gas_price_as_tip",
            (false, true) => "other_rule",
        }
    }

    /// Records every difference between the pools after a step.
    fn compare(
        &mut self,
        step: &str,
        before: &Snapshot,
        after: &Snapshot,
        reasons: &BTreeMap<TxHash, Removal>,
        submitted: Option<TxHash>,
    ) {
        for hash in after.new.keys().filter(|hash| !before.new.contains_key(*hash)) {
            self.new_arrival.insert(*hash, self.steps);
        }
        let mut found = Vec::new();
        // Removals of transactions both held.
        for (hash, tx) in &self.known {
            if Some(*hash) == submitted
                || !before.old.contains_key(hash)
                || !before.new.contains_key(hash)
            {
                continue;
            }
            let old_gone = !after.old.contains_key(hash);
            let new_gone = !after.new.contains_key(hash);
            if old_gone != new_gone {
                let new = if new_gone {
                    reasons
                        .get(hash)
                        .map_or_else(|| "removed".to_owned(), |reason| format!("{reason:?}"))
                } else {
                    let (status, waits) = &after.new[hash];
                    let waits: Vec<String> = waits.iter().map(|wait| format!("{wait:?}")).collect();
                    format!("kept_{status:?}:{}", waits.join("+"))
                };
                let old = if old_gone {
                    "removed".to_owned()
                } else {
                    format!("kept_{:?}", after.old[hash])
                };
                let slot = submitted.is_some_and(|submitted| {
                    let submitted = &self.known[&submitted].spec;
                    submitted.slot() == tx.spec.slot()
                });
                let slot = if slot {
                    "same_slot,".to_owned()
                } else if reasons.get(hash) == Some(&Removal::Evicted) {
                    let newcomer = submitted
                        .and_then(|submitted| after.new.get(&submitted))
                        .map_or_else(|| "absent".to_owned(), |(status, _)| format!("{status:?}"));
                    let newcomer_gap = submitted
                        .is_some_and(|submitted| self.gapped(&self.known[&submitted].spec, after));
                    let victim_gap = self.gapped(&tx.spec, before);
                    let gap = |gapped: bool| if gapped { "_gapped" } else { "" };
                    format!(
                        "victim_{:?}{},newcomer_{newcomer}{},",
                        before.new[hash].0,
                        gap(victim_gap),
                        gap(newcomer_gap)
                    )
                } else {
                    String::new()
                };
                // The old guard drops a transaction whose own most cost exceeds its payer's
                // balance (`MempoolGuard::on_balance_changed`).
                let payer_balance = self.world.account(Self::address(tx.spec.fee_payer())).balance;
                let short = if old_gone && !new_gone && payer_balance < tx.spec.max_cost() {
                    "payer_short,"
                } else {
                    ""
                };
                found.push((
                    format!(
                        "removed|{step}|old={old}|new={new}|{slot}{short}{}",
                        self.status_context(tx, before)
                    ),
                    format!("{:?}", tx.spec),
                ));
            }
        }
        // Status of transactions both hold.
        for (hash, old) in &after.old {
            let Some((new, waits)) = after.new.get(hash) else { continue };
            if old == new {
                continue;
            }
            let tx = &self.known[hash];
            let waits = if *new == St::Parked && waits.is_empty() {
                if self.gapped(&tx.spec, after) {
                    "behind_gap".to_owned()
                } else {
                    "behind_parked".to_owned()
                }
            } else {
                waits.iter().map(|wait| format!("{wait:?}")).collect::<Vec<_>>().join("+")
            };
            found.push((
                format!(
                    "status|{step}|old={old:?}|new={new:?}:{waits}|{}",
                    self.status_context(tx, after)
                ),
                format!("{:?}, base fee {}", tx.spec, self.world.base_fee),
            ));
        }
        // Order of the next block, over what both offer.
        let both: BTreeSet<TxHash> =
            after.old_best.iter().filter(|hash| after.new_best.contains(hash)).copied().collect();
        let old_order: Vec<TxHash> =
            after.old_best.iter().filter(|hash| both.contains(*hash)).copied().collect();
        let new_order: Vec<TxHash> =
            after.new_best.iter().filter(|hash| both.contains(*hash)).copied().collect();
        if old_order != new_order {
            found.push((
                format!("order|{}", self.order_context(&old_order, &new_order, after)),
                format!("old {:?} new {:?}", self.describe(&old_order), self.describe(&new_order)),
            ));
        }
        // Pending nonce.
        for sender in 0..signers().len() {
            let (old, new) = (after.old_nonce[sender], after.new_nonce[sender]);
            if old != new {
                let lanes = if self.lanes_differ(sender, after) { "lanes_differ" } else { "same" };
                found.push((
                    format!("pending_nonce|{lanes}"),
                    format!("sender {sender}: old {old} new {new}"),
                ));
            }
        }
        for (signature, detail) in found {
            self.record(signature, detail);
        }
    }

    /// Whether `spec` waits behind a nonce the new pool does not hold in `snapshot`.
    fn gapped(&self, spec: &TxSpec, snapshot: &Snapshot) -> bool {
        let next = match (spec.kind, spec.key) {
            (Kind::Base, BaseKey::Nonceless) => return false,
            (Kind::Base, BaseKey::Channel(key)) => self.world.channel(spec.sender, key),
            _ => self.world.account(Self::address(spec.sender)).nonce,
        };
        (next..spec.nonce).any(|nonce| {
            !self.known.values().any(|other| {
                let (sender, key, _, _) = other.spec.slot();
                (sender, key, nonce) == (spec.sender, spec.slot().1, nonce)
                    && other.spec.nonce == nonce
                    && snapshot.new.contains_key(&other.hash)
            })
        })
    }

    /// Whether the new pool's budget for `spec` held, before it arrived, a transaction outside
    /// its lane ranked below it, which admission may evict (`Pool::make_room` picks victims
    /// "strictly below the newcomer", and `base_mempool::Standing` puts Ready above Parked): any
    /// Parked one when the newcomer would be Ready, else one of the same status with a lower
    /// rank. The newcomer arrives last, so it is funded only if its payer's balance covers every
    /// pooled charge with no gap ahead of it plus its own (`base-mempool` README, Funding).
    fn room_below(&self, spec: &TxSpec, before: &Snapshot) -> bool {
        let world = &self.world;
        let payer = spec.fee_payer();
        let charged: U256 = self
            .known
            .values()
            .filter(|tx| {
                tx.spec.fee_payer() == payer
                    && before.new.contains_key(&tx.hash)
                    && !self.gapped(&tx.spec, before)
            })
            .map(|tx| tx.spec.max_cost())
            .fold(spec.max_cost(), |sum, cost| sum + cost);
        let ready = !self.gapped(spec, before)
            && charged <= world.account(Self::address(payer)).balance
            && spec.max_fee_per_gas >= u128::from(world.base_fee)
            && spec.predicates.iter().all(|pred| pred.holds(world, world.number + 1))
            && self.known.values().all(|tx| {
                tx.spec.lane() != spec.lane()
                    || tx.spec.nonce >= spec.nonce
                    || before.new.get(&tx.hash).is_none_or(|(status, _)| *status == St::Ready)
            });
        let rank = self.new_rank(spec, before);
        self.known
            .values()
            .filter(|tx| {
                tx.spec.lane() != spec.lane()
                    && tx.spec.predicates.is_empty() == spec.predicates.is_empty()
            })
            .filter_map(|tx| before.new.get(&tx.hash).map(|(status, _)| (tx, *status)))
            .any(|(tx, status)| match (ready, status == St::Ready) {
                (true, false) => true,
                (false, true) => false,
                _ => self.new_rank(&tx.spec, before) < rank,
            })
    }

    /// The new pool's rank of `spec` at the current base fee: the least payment per gas over
    /// its lane prefix in the new pool (`base_mempool` order module).
    fn new_rank(&self, spec: &TxSpec, before: &Snapshot) -> i128 {
        let base_fee = i128::from(self.world.base_fee);
        let own = |spec: &TxSpec| {
            let fee_cap = i128::try_from(spec.max_fee_per_gas).unwrap_or(i128::MAX);
            let tip_cap = i128::try_from(spec.tip_cap()).unwrap_or(i128::MAX);
            tip_cap.min(fee_cap - base_fee)
        };
        self.known
            .values()
            .filter(|tx| {
                tx.spec.lane() == spec.lane()
                    && tx.spec.nonce < spec.nonce
                    && before.new.contains_key(&tx.hash)
            })
            .map(|tx| own(&tx.spec))
            .fold(own(spec), i128::min)
    }

    /// Whether the two pools hold different transactions of `sender`.
    fn lanes_differ(&self, sender: usize, snapshot: &Snapshot) -> bool {
        self.known
            .values()
            .filter(|tx| tx.spec.sender == sender)
            .any(|tx| snapshot.old.contains_key(&tx.hash) != snapshot.new.contains_key(&tx.hash))
    }

    /// What a status or removal signature says about a transaction both held.
    fn status_context(&self, tx: &Signed, snapshot: &Snapshot) -> String {
        let mut flags = Vec::new();
        if self.lanes_differ(tx.spec.sender, snapshot) {
            flags.push("lanes_differ");
        }
        if tx.spec.max_fee_per_gas < u128::from(self.world.base_fee) {
            flags.push("below_base_fee");
        }
        if tx.spec.takes_account_nonce()
            && tx.spec.nonce < self.world.account(Self::address(tx.spec.sender)).nonce
        {
            flags.push("nonce_used");
        }
        if self.reorged.contains_key(&tx.spec.sender) {
            flags.push("nonce_lowered_by_reorg");
        }
        let payer = tx.spec.fee_payer();
        let shared = self.known.values().any(|other| {
            other.spec.fee_payer() == payer
                && other.spec.sender != tx.spec.sender
                && (snapshot.old.contains_key(&other.hash)
                    || snapshot.new.contains_key(&other.hash))
        });
        if tx.spec.payer.is_some_and(|payer| payer != tx.spec.sender) || shared {
            flags.push("shared_payer");
        }
        if !tx.spec.predicates.is_empty() {
            flags.push("predicates");
        }
        if self.cross_store(tx, snapshot) {
            flags.push("cross_store");
        }
        let stores: BTreeSet<usize> = self
            .known
            .values()
            .filter(|other| other.spec.fee_payer() == payer)
            .filter(|other| {
                snapshot.old.contains_key(&other.hash) || snapshot.new.contains_key(&other.hash)
            })
            .map(|other| PoolStore::of(&other.old).index())
            .collect();
        if stores.len() > 1 {
            flags.push("multi_store_charges");
        }
        flags.push(match PoolStore::of(&tx.old) {
            PoolStore::Protocol => "store_protocol",
            PoolStore::Sidecar => "store_sidecar",
            PoolStore::Validity => "store_validity",
        });
        flags.join(",")
    }

    /// Whether a pooled account-nonce predecessor of `tx` lives in another store of the old
    /// pool (`PoolStore::of`).
    fn cross_store(&self, tx: &Signed, snapshot: &Snapshot) -> bool {
        let spec = &tx.spec;
        spec.takes_account_nonce()
            && self.known.values().any(|other| {
                other.spec.sender == spec.sender
                    && other.spec.takes_account_nonce()
                    && other.spec.nonce < spec.nonce
                    && PoolStore::of(&other.old) != PoolStore::of(&tx.old)
                    && (snapshot.old.contains_key(&other.hash)
                        || snapshot.new.contains_key(&other.hash))
            })
    }

    /// Why the old and new orders first differ.
    fn order_context(&self, old: &[TxHash], new: &[TxHash], after: &Snapshot) -> String {
        if old.iter().collect::<BTreeSet<_>>().len() < old.len() {
            return "old_yields_twice".to_owned();
        }
        let Some(index) = old.iter().zip(new).position(|(old, new)| old != new) else {
            return "length".to_owned();
        };
        let (a, b) = (&self.known[&old[index]].spec, &self.known[&new[index]].spec);
        let base_fee = self.world.base_fee;
        let (tip_a, tip_b) = (a.effective_tip(base_fee), b.effective_tip(base_fee));
        if a.lane() == b.lane() {
            let (store_a, store_b) = (
                PoolStore::of(&self.known[&old[index]].old),
                PoolStore::of(&self.known[&new[index]].old),
            );
            if store_a != store_b {
                return "same_lane_cross_store".to_owned();
            }
            return "same_lane".to_owned();
        }
        if self.lanes_differ(a.sender, after) || self.lanes_differ(b.sender, after) {
            return "lanes_differ".to_owned();
        }
        // Reth keeps the priority it computed when the base fee falls (`TxPool::update_basefee`).
        let since = self.submitted_at[&old[index]].min(self.submitted_at[&new[index]]);
        let fell =
            if self.fee_drops.iter().any(|step| *step > since) { "after_fee_drop," } else { "" };
        if tip_a == tip_b {
            // Reth's ordering breaks a tie by the fewer predicates (`UnifiedTipPriority`).
            if a.predicates.len() < b.predicates.len() {
                return format!("{fell}tie_fewer_predicates_first");
            }
            // The new pool breaks a tie by funding order: the latest arrival among a
            // transaction and its pooled lane predecessors.
            if self.funding_key(b) <= self.funding_key(a) {
                return format!("{fell}tie_funding_order");
            }
            return format!("{fell}tie");
        }
        if tip_b < tip_a {
            // The new pool ranks a lane by the lowest tip of its prefix.
            let prefix_min = self
                .known
                .values()
                .filter(|tx| {
                    tx.spec.sender == a.sender
                        && tx.spec.nonce <= a.nonce
                        && self.new.pool.get(&tx.hash).is_some()
                })
                .filter_map(|tx| tx.spec.effective_tip(base_fee))
                .min();
            if prefix_min <= tip_b {
                return format!("{fell}new_prefix_min");
            }
            return format!("{fell}new_lower_tip_first");
        }
        format!("{fell}old_lower_tip_first")
    }

    /// The latest arrival among `spec` and its lane predecessors the new pool holds.
    fn funding_key(&self, spec: &TxSpec) -> usize {
        self.known
            .values()
            .filter(|tx| {
                tx.spec.lane() == spec.lane()
                    && tx.spec.nonce <= spec.nonce
                    && self.new.pool.get(&tx.hash).is_some()
            })
            .filter_map(|tx| self.new_arrival.get(&tx.hash).copied())
            .max()
            .unwrap_or_default()
    }

    fn describe(&self, hashes: &[TxHash]) -> Vec<String> {
        hashes
            .iter()
            .map(|hash| {
                let spec = &self.known[hash].spec;
                format!(
                    "s{}n{}:{}@{}",
                    spec.sender,
                    spec.nonce,
                    spec.effective_tip(self.world.base_fee).unwrap_or_default(),
                    self.new_arrival.get(hash).copied().unwrap_or_default()
                )
            })
            .collect()
    }

    /// Builds the next block: up to `include` transactions either pool holds, in nonce order
    /// per sender, that execution can run; then the external changes; then the base fee move.
    fn block(&mut self, spec: BlockSpec) {
        self.steps += 1;
        let before_snapshot = self.snapshot();
        let before = self.world.clone();
        let base_fee = self.world.base_fee;
        let mut changed = BTreeSet::new();
        let mut txs = Vec::new();
        let mut storage_changes: BTreeMap<StorageSlot, U256> = BTreeMap::new();
        let mut one_time_ids = Vec::new();
        'fill: while txs.len() < spec.include {
            let mut progressed = false;
            for sender in 0..signers().len() {
                if txs.len() >= spec.include {
                    break 'fill;
                }
                // A held transaction execution can run next, old pool's copy first.
                let candidate = self
                    .submitted
                    .iter()
                    .map(|hash| &self.known[hash])
                    .filter(|tx| tx.spec.sender == sender && self.world.is_next(tx))
                    .filter(|tx| {
                        before_snapshot.old.contains_key(&tx.hash)
                            || before_snapshot.new.contains_key(&tx.hash)
                    })
                    .filter(|tx| tx.spec.effective_tip(base_fee).is_some())
                    .filter(|tx| tx.spec.gas_limit <= GAS_LIMIT)
                    .filter(|tx| {
                        self.world.account(Self::address(tx.spec.fee_payer())).balance
                            >= tx.spec.max_cost()
                    })
                    .filter(|tx| {
                        tx.spec
                            .predicates
                            .iter()
                            .all(|pred| pred.holds(&self.world, self.world.number + 1))
                    })
                    .max_by_key(|tx| {
                        (before_snapshot.old.contains_key(&tx.hash), tx.spec.max_fee_per_gas)
                    })
                    .cloned();
                let Some(tx) = candidate else { continue };
                let tip = tx.spec.effective_tip(base_fee).expect("above the base fee");
                let price = U256::from(u128::from(base_fee) + tip);
                let payer = Self::address(tx.spec.fee_payer());
                let mut paying = self.world.account(payer);
                let value = if tx.spec.kind == Kind::Base { U256::ZERO } else { tx.spec.value };
                paying.balance -= U256::from(TRANSFER_GAS) * price + value;
                self.world.accounts.insert(payer, paying);
                changed.insert(payer);
                match (tx.spec.kind, tx.spec.key) {
                    (Kind::Base, BaseKey::Channel(key)) => {
                        let slot = World::channel_slot(sender, key);
                        let next = U256::from(tx.spec.nonce + 1);
                        self.world.storage.insert(slot, next);
                        storage_changes.insert(slot, next);
                    }
                    (Kind::Base, BaseKey::Nonceless) => {
                        let id = tx.replay_id.expect("nonceless");
                        self.world.one_time_ids.insert(id);
                        one_time_ids.push(id);
                    }
                    _ => {
                        let address = Self::address(sender);
                        let mut account = self.world.account(address);
                        account.nonce += 1;
                        self.world.accounts.insert(address, account);
                        changed.insert(address);
                    }
                }
                self.included.insert(tx.hash);
                txs.push(tx);
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        let unit = U256::from(TRANSFER_GAS * 1_000);
        for (sender, external) in &spec.external {
            let address = Self::address(*sender);
            let mut account = self.world.account(address);
            match external {
                External::NonceBump => account.nonce += 1,
                External::Credit(units) => account.balance += unit * U256::from(*units),
                External::Debit(units) => {
                    account.balance = account.balance.saturating_sub(unit * U256::from(*units));
                }
            }
            self.world.accounts.insert(address, account);
            changed.insert(address);
        }
        self.world.number += 1;
        self.world.hash = B256::from(U256::from(self.world.number) + U256::from(self.steps << 20));
        self.world.timestamp_secs += BLOCK_SECS;
        self.world.base_fee = spec.base_fee.apply(base_fee);
        if self.world.base_fee < base_fee {
            self.fee_drops.push(self.steps);
        }
        let changed: Vec<Address> = changed.into_iter().collect();
        for sender in 0..signers().len() {
            let address = Self::address(sender);
            if self
                .reorged
                .get(&sender)
                .is_some_and(|nonce| self.world.account(address).nonce >= *nonce)
            {
                self.reorged.remove(&sender);
            }
        }
        let changes = Changes {
            accounts: changed
                .iter()
                .map(|address| {
                    let change = Change {
                        before: before.account(*address),
                        after: self.world.account(*address),
                    };
                    (*address, change)
                })
                .collect(),
            storage: storage_changes
                .iter()
                .map(|(slot, after)| {
                    let before = before.storage.get(slot).copied().unwrap_or_default();
                    (*slot, Change { before, after: *after })
                })
                .collect(),
        };
        let mined: Vec<TxHash> = txs.iter().map(|tx| tx.hash).collect();
        let block = Arc::new(Block {
            id: self.world.id(),
            parent: before.hash,
            changes,
            txs: mined.clone(),
            one_time_ids,
        });
        self.trace.push(format!("block {spec:?} -> included {:?}", self.describe(&mined)));
        let slots: Vec<StorageSlot> = block.changes.storage.iter().map(|(slot, _)| *slot).collect();
        self.old.follow(&self.world, &changed, &slots, &mined, false);
        let effects = self.new.pool.extend(&block, self.world.env());
        let reasons: BTreeMap<TxHash, Removal> =
            effects.removed.iter().map(|removed| (removed.hash, removed.reason)).collect();
        self.history.push(Mined { before, block, txs });
        let after = self.snapshot();
        let mut removed_included_old: Vec<_> = Vec::new();
        for hash in &mined {
            if after.old.contains_key(hash) {
                removed_included_old.push(*hash);
            }
        }
        if !removed_included_old.is_empty() {
            self.record("block|old_keeps_included".to_owned(), format!("{removed_included_old:?}"));
        }
        self.compare("block", &before_snapshot, &after, &reasons, None);
    }

    /// Undoes the head block on both pools, then lets each caller resubmit the transactions it
    /// included, as reth's maintenance task and the mempool actor do.
    fn reorg(&mut self) {
        let Some(mined) = self.history.pop() else { return };
        self.steps += 1;
        let before_snapshot = self.snapshot();
        let changed: Vec<Address> =
            mined.block.changes.accounts.iter().map(|(address, _)| *address).collect();
        for sender in 0..signers().len() {
            let address = Self::address(sender);
            let lowered_from = self.world.account(address).nonce;
            if mined.before.account(address).nonce < lowered_from {
                let entry = self.reorged.entry(sender).or_insert(lowered_from);
                *entry = (*entry).max(lowered_from);
            }
        }
        if mined.before.base_fee < self.world.base_fee {
            self.fee_drops.push(self.steps);
        }
        self.world = mined.before.clone();
        self.trace.push(format!("reorg undoing {:?}", self.describe(&mined.block.txs)));
        let slots: Vec<StorageSlot> =
            mined.block.changes.storage.iter().map(|(slot, _)| *slot).collect();
        self.old.follow(&self.world, &changed, &slots, &[], true);
        let effects = self.new.pool.rewind(&mined.block, self.world.env());
        let reasons: BTreeMap<TxHash, Removal> =
            effects.removed.iter().map(|removed| (removed.hash, removed.reason)).collect();
        let after = self.snapshot();
        self.compare("reorg", &before_snapshot, &after, &reasons, None);
        for tx in &mined.txs {
            self.included.remove(&tx.hash);
        }
        for tx in mined.txs {
            self.submit(&tx, "reorg_readd");
        }
    }
}

/// How a replacement prices itself against the transaction it replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bump {
    /// Both caps raised by exactly 10%.
    Exact,
    /// Both caps raised by 10% less one wei.
    Under,
    /// Both caps doubled.
    Double,
    /// The fee cap doubled and a zero tip cap.
    ZeroTip,
    /// The fee cap raised by 10% and the tip cap unchanged.
    FeeCapOnly,
}

/// One step of a random sequence.
#[derive(Debug, Clone)]
enum Step {
    /// A new transaction from `sender` at its mined nonce plus `offset`, or one below it when
    /// `offset` is `None`.
    Send {
        sender: usize,
        offset: Option<u64>,
        kind: Kind,
        fee: usize,
        tip: usize,
        gas: usize,
        value: usize,
        authority: usize,
    },
    /// A Base transaction from `sender` on `key`, at its next position plus `offset`, paid by
    /// `payer` when set. A nonceless one's window ends `offset * 4 + 3` seconds after the head.
    SendBase {
        sender: usize,
        key: BaseKey,
        offset: u64,
        fee: usize,
        tip: usize,
        gas: u64,
        payer: Option<usize>,
    },
    /// An EIP-1559 transaction with predicates: a block-number bound `bound` blocks after the
    /// next, and optionally a balance and an account nonce condition.
    SendValidity {
        sender: usize,
        offset: u64,
        fee: usize,
        tip: usize,
        bound: u64,
        balance: Option<(usize, u64)>,
        nonce: Option<u64>,
    },
    /// A replacement of the `pick`th submitted transaction, possibly as another type.
    Replace {
        pick: usize,
        bump: Bump,
        kind: Option<Kind>,
    },
    /// The `pick`th submitted transaction again.
    Resend {
        pick: usize,
    },
    Block(BlockSpec),
    Reorg,
}

const FEE_CAPS: [u128; 8] = [5, 50, 100, 120, 150, 300, 1_000, 2_000];
const TIP_CAPS: [u128; 7] = [0, 1, 10, 50, 100, 200, u128::MAX];
const GAS_LIMITS: [u64; 8] =
    [21_000, 21_000, 21_000, 50_000, 100_000, 20_000, 17_000_000, 31_000_000];
const VALUES: [u64; 5] = [0, 0, 1_000_000, 10_000_000, 30_000_000];

impl Harness {
    /// Applies one random step.
    fn apply(&mut self, op: &Step) {
        match op {
            Step::Send { sender, offset, kind, fee, tip, gas, value, authority } => {
                let mined = self.world.account(Self::address(*sender)).nonce;
                let nonce = match offset {
                    Some(offset) => mined + offset,
                    None if mined > 0 => mined - 1,
                    None => mined,
                };
                let max_fee = FEE_CAPS[*fee];
                let spec = TxSpec {
                    authority: *authority,
                    ..TxSpec::new(*sender, nonce)
                        .kind(*kind)
                        .fees(max_fee, TIP_CAPS[*tip].min(max_fee))
                        .gas(GAS_LIMITS[*gas])
                        .value(VALUES[*value])
                };
                self.send(spec);
            }
            Step::SendBase { sender, key, offset, fee, tip, gas, payer } => {
                let next = match key {
                    BaseKey::Account => self.world.account(Self::address(*sender)).nonce,
                    BaseKey::Channel(channel) => self.world.channel(*sender, *channel),
                    BaseKey::Nonceless => 0,
                };
                let max_fee = FEE_CAPS[*fee];
                let mut spec = TxSpec::base(*sender, *key, next + offset)
                    .fees(max_fee, TIP_CAPS[*tip].min(max_fee))
                    .gas(*gas);
                if *key == BaseKey::Nonceless {
                    spec.nonce = 0;
                    spec.valid_before_ms = (self.world.timestamp_secs + offset * 4 + 3) * 1_000;
                }
                spec.payer = *payer;
                self.send(spec);
            }
            Step::SendValidity { sender, offset, fee, tip, bound, balance, nonce } => {
                let mined = self.world.account(Self::address(*sender)).nonce;
                let max_fee = FEE_CAPS[*fee];
                let mut predicates = vec![Pred::BlockAtMost(self.world.number + 1 + bound)];
                if let Some((account, units)) = balance {
                    predicates.push(Pred::BalanceAtLeast(*account, *units));
                }
                if let Some(nonce) = nonce {
                    predicates.push(Pred::NonceIs(*sender, mined + nonce));
                }
                let spec = TxSpec::new(*sender, mined + offset)
                    .fees(max_fee, TIP_CAPS[*tip].min(max_fee))
                    .predicates(predicates);
                self.send(spec);
            }
            Step::Replace { pick, bump, kind } => {
                if self.submitted.is_empty() {
                    return;
                }
                let old = self.known[&self.submitted[pick % self.submitted.len()]].spec.clone();
                let ten = |fee: u128| fee + fee / 10;
                let (max_fee, tip) = match bump {
                    Bump::Exact => (ten(old.max_fee_per_gas), ten(old.max_priority_fee_per_gas)),
                    Bump::Under => (
                        ten(old.max_fee_per_gas).saturating_sub(1),
                        ten(old.max_priority_fee_per_gas).saturating_sub(1),
                    ),
                    Bump::Double => (old.max_fee_per_gas * 2, old.max_priority_fee_per_gas * 2),
                    Bump::ZeroTip => (old.max_fee_per_gas * 2, 0),
                    Bump::FeeCapOnly => (ten(old.max_fee_per_gas), old.max_priority_fee_per_gas),
                };
                let mut spec = old.fees(max_fee, tip.min(max_fee));
                if let Some(kind) = kind {
                    spec.kind = *kind;
                }
                if spec.sign().hash == self.known[&self.submitted[pick % self.submitted.len()]].hash
                {
                    return;
                }
                self.send(spec);
            }
            Step::Resend { pick } => {
                if self.submitted.is_empty() {
                    return;
                }
                let hash = self.submitted[pick % self.submitted.len()];
                self.resend(hash);
            }
            Step::Block(spec) => self.block(spec.clone()),
            Step::Reorg => self.reorg(),
        }
    }
}

fn kind_strategy() -> impl Strategy<Value = Kind> {
    prop_oneof![
        2 => Just(Kind::Eip1559),
        1 => Just(Kind::Legacy),
        1 => Just(Kind::Eip2930),
        1 => Just(Kind::Eip7702),
    ]
}

fn op_strategy() -> impl Strategy<Value = Step> {
    let senders = signers().len();
    let send =
        (
            0..senders,
            prop_oneof![1 => Just(None), 12 => (0u64..4).prop_map(Some)],
            kind_strategy(),
            0..FEE_CAPS.len(),
            0..TIP_CAPS.len(),
            0..GAS_LIMITS.len(),
            0..VALUES.len(),
            0..senders,
        )
            .prop_map(|(sender, offset, kind, fee, tip, gas, value, authority)| {
                Step::Send { sender, offset, kind, fee, tip, gas, value, authority }
            });
    let bump = prop_oneof![
        Just(Bump::Exact),
        Just(Bump::Under),
        Just(Bump::Double),
        Just(Bump::ZeroTip),
        Just(Bump::FeeCapOnly),
    ];
    let replace = (any::<usize>(), bump, proptest::option::weighted(0.3, kind_strategy()))
        .prop_map(|(pick, bump, kind)| Step::Replace { pick, bump, kind });
    let base_fee = prop_oneof![
        4 => Just(BaseFeeMove::Same),
        2 => Just(BaseFeeMove::Up),
        2 => Just(BaseFeeMove::Down),
        1 => Just(BaseFeeMove::Spike),
        1 => Just(BaseFeeMove::Crash),
    ];
    let external = prop_oneof![
        Just(External::NonceBump),
        (1u64..5).prop_map(External::Credit),
        (1u64..5).prop_map(External::Debit),
    ];
    let block = (0usize..6, base_fee, proptest::collection::vec((0..senders, external), 0..2))
        .prop_map(|(include, base_fee, external)| {
            Step::Block(BlockSpec { include, base_fee, external })
        });
    let send_base = (
        0..senders,
        prop_oneof![
            2 => Just(BaseKey::Account),
            2 => (1u64..3).prop_map(BaseKey::Channel),
            1 => Just(BaseKey::Nonceless),
        ],
        0u64..4,
        0..FEE_CAPS.len(),
        0..TIP_CAPS.len(),
        prop_oneof![Just(60_000u64), Just(100_000), Just(40_000)],
        proptest::option::weighted(0.4, 0..senders),
    )
        .prop_map(|(sender, key, offset, fee, tip, gas, payer)| Step::SendBase {
            sender,
            key,
            offset,
            fee,
            tip,
            gas,
            payer,
        });
    let send_validity =
        (
            0..senders,
            0u64..3,
            0..FEE_CAPS.len(),
            0..TIP_CAPS.len(),
            prop_oneof![4 => 0u64..30, 1 => 30u64..40],
            proptest::option::weighted(
                0.4,
                (0..senders, prop_oneof![Just(1u64), Just(10), Just(100)]),
            ),
            proptest::option::weighted(0.3, 0u64..2),
        )
            .prop_map(|(sender, offset, fee, tip, bound, balance, nonce)| {
                Step::SendValidity { sender, offset, fee, tip, bound, balance, nonce }
            });
    prop_oneof![
        10 => send,
        4 => send_base,
        3 => send_validity,
        3 => replace,
        1 => any::<usize>().prop_map(|pick| Step::Resend { pick }),
        4 => block,
        1 => Just(Step::Reorg),
    ]
}

fn ops_strategy() -> impl Strategy<Value = Vec<Step>> {
    proptest::collection::vec(op_strategy(), 1..40)
}

/// Runs `ops` on fresh pools with `limits`.
fn run(ops: &[Step], limits: Limits) -> Harness {
    let mut harness = Harness::new(limits);
    for op in ops {
        harness.apply(op);
    }
    harness
}

/// The sequence the explorer samples for `seed`.
fn sample(seed: u64) -> Vec<Step> {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let mut runner = TestRunner::new_with_rng(
        ProptestConfig::default(),
        TestRng::from_seed(RngAlgorithm::ChaCha, &bytes),
    );
    ops_strategy().new_tree(&mut runner).expect("sample").current()
}

/// Samples `cases` sequences from consecutive seeds starting at `first` and returns every
/// signature with its count and first example, and the number of steps run.
fn explore(first: u64, cases: u64, limits: Limits) -> (BTreeMap<String, (usize, String)>, usize) {
    let mut found: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let mut steps = 0;
    for seed in first..first + cases {
        let ops = sample(seed);
        steps += ops.len();
        for diff in run(&ops, limits).diffs {
            let entry = found.entry(diff.signature).or_insert((0, String::new()));
            if entry.0 == 0 {
                entry.1 = format!("seed {seed}, {}", diff.detail);
            }
            entry.0 += 1;
        }
    }
    (found, steps)
}

#[test]
#[ignore = "exploration: prints every difference signature over many seeds"]
fn differential_explore() {
    let cases = std::env::var("DIFF_SEEDS").ok().and_then(|n| n.parse().ok()).unwrap_or(200);
    let first = std::env::var("DIFF_FIRST").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    let limits = if std::env::var("DIFF_SMALL").is_ok() { Limits::Small } else { Limits::Default };
    let (found, steps) = explore(first, cases, limits);
    println!("{cases} cases from seed {first}, {steps} steps, {limits:?} limits");
    for (signature, (count, example)) in &found {
        println!("{count:>7}  {signature}\n         {example}");
    }
}

#[test]
#[ignore = "exploration: replays one seed (`DIFF_SEED`) and prints its trace and differences"]
fn differential_replay() {
    let seed = std::env::var("DIFF_SEED").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    let limits = if std::env::var("DIFF_SMALL").is_ok() { Limits::Small } else { Limits::Default };
    let harness = run(&sample(seed), limits);
    for (step, line) in harness.trace.iter().enumerate() {
        println!("{:>3} {line}", step + 1);
    }
    for diff in &harness.diffs {
        println!("{} :: {}", diff.signature, diff.detail);
    }
}

/// How a difference is classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// An in-repo source documents the new behavior: a README section, a doc comment in
    /// `base-mempool` or `base-mempool-check`, or the PR #6763 description.
    Expected,
    /// A known finding: tracked by a failing test in `base-mempool` `tests/failing_cases.rs`, or a
    /// known difference from reth set by the cited code.
    Known,
    /// Follows from an earlier classified difference: the pools already hold different
    /// transactions of that sender.
    Consequence,
}

/// Every classified signature pattern (`*` matches any text), with its class and reason. A
/// signature matching none fails the random test.
const CLASSIFIED: &[(&str, Class, &str)] = &[
    (
        "*|old=FeeCapBelowMinimum|*",
        Class::Known,
        "known difference from reth: `base_mempool_check::CheckConfig` has no minimum max fee (only `min_max_priority_fee_per_gas`, default 0); reth refuses a fee cap below its minimum protocol base fee (7 wei)",
    ),
    (
        "*|old=Eip7702Policy|*",
        Class::Known,
        "known difference from reth: no EIP-7702 in-flight or authority limit; the `base-mempool-check` README (Overview) says an EIP-7702 authority \"is not named\"; reth refuses in `check_delegation_limit`",
    ),
    (
        "*|replace,reth_rounds_up*",
        Class::Known,
        "known difference from reth: `base_mempool::Config::replacement_floor` rounds the bump down with at least 1 wei; reth rounds it up",
    ),
    (
        "*|removed|*|new=Evicted|victim_Parked,newcomer_Parked_gapped,*",
        Class::Known,
        "tracked by `base-mempool` tests/failing_cases.rs `gapped_newcomer_does_not_evict_executable_parked`",
    ),
    (
        "*|old=AccountFull|new=*|replace,*",
        Class::Expected,
        "`base_mempool::Pool::admit` decides the replacement before the account limit, so a replacement leaves the count unchanged; reth checks its account cap before replacement",
    ),
    (
        "*|old=AlreadyKnown|new=Accepted|*pooled*",
        Class::Expected,
        "`base-mempool` README, Answers: `Held` includes \"the same bytes with matching predicate conditions\"",
    ),
    (
        "*|old=Accepted|new=ReplacementUnderpriced|replace,zero_tip*",
        Class::Expected,
        "`base_mempool::Config::replacement_floor` raises a nonzero old max priority fee; reth exempts a zero new tip",
    ),
    (
        "*|old=Accepted|new=ReplacementUnderpriced|replace,gas_price_as_tip*",
        Class::Expected,
        "the gas price is the max priority fee of legacy and EIP-2930 transactions (`base-mempool-check` `Check::check_gas`), which `base_mempool::Config::replacement_floor` raises",
    ),
    (
        "*|order|after_fee_drop,*",
        Class::Expected,
        "`base-mempool` order module (src/order.rs): rank is the payment at the current base fee; reth keeps stale priorities when the base fee falls",
    ),
    (
        "*|status|*|old=Ready|new=Parked:behind_*|*nonce_lowered_by_reorg*",
        Class::Expected,
        "`base-mempool` README, Lanes (\"Ready is a prefix of a lane\") and Chain (a rewind restores before); reth keeps a successor pending when a reorg lowers the nonce",
    ),
    (
        "*|removed|*|new=Evicted|victim_Parked*",
        Class::Expected,
        "`base-mempool` README, Order: one fee order per budget, read \"from the bottom by eviction, Parked first\", taking the victim's lane suffix; reth has three subpool limits",
    ),
    (
        "*|removed|*|new=Evicted|victim_Ready*,newcomer_Ready*",
        Class::Expected,
        "`base-mempool` README, Order, and src/admit.rs `Pool::make_room` (\"Parked first, then Ready, each strictly below the newcomer\"): a Ready newcomer may evict a lower-ranked Ready transaction",
    ),
    (
        "*|old=Accepted|new=PoolFull|*,no_room_below",
        Class::Expected,
        "src/admit.rs `Pool::make_room` evicts only \"strictly below the newcomer\" and `base_mempool::Standing` ranks Ready above Parked: no pooled transaction ranked below it; reth files it in another subpool",
    ),
    (
        "*|admit|old=PoolFull|new=Accepted|*,new_evicted",
        Class::Expected,
        "`base-mempool` README, Order (one fee order per budget, evicted \"from the bottom ..., Parked first\") and the order module (src/order.rs) rank by payment at the base fee; the old sidecar evicts unexecutable candidates by lowest fee cap first, so it discarded the newcomer (two_d_nonce_pool.rs `EvictionKey`)",
    ),
    (
        "*|removed|admit|old=removed|new=kept_*",
        Class::Expected,
        "`base_mempool::Pool::admit` removes only a replaced transaction or eviction victims (`base-mempool` README, Order); reth truncates a full subpool",
    ),
    (
        "default|*|old=AccountFull|new=Accepted|*",
        Class::Known,
        "known difference from reth: `base_mempool::Config` default `max_account_txs` is 1,024, counting sender and payer; reth allows 16 slots and the old guard 16 payments per payer (`DEFAULT_PAYMENT_LIMIT`)",
    ),
    (
        "*|order|*new_prefix_min",
        Class::Expected,
        "`base-mempool` order module (src/order.rs): \"a transaction ranks at the minimum over its lane prefix\"",
    ),
    (
        "*|order|*tie_fewer_predicates_first",
        Class::Expected,
        "`base_mempool::Standing` orders equal ranks \"older first\"; reth's `UnifiedTipPriority` puts fewer predicates first",
    ),
    (
        "*|status|*|old=Ready|new=Parked:Condition|*predicates*",
        Class::Expected,
        "`base_mempool::Wait::Condition` (\"A condition does not hold\"), conditions derived from predicates (`base-mempool` README); the old validity store leaves them to the build",
    ),
    (
        "*|old=Accepted|new=ReplacementUnderpriced|replace,validity_fee_cap_only*",
        Class::Expected,
        "`base_mempool::Config::replacement_floor` applies to every replay slot; the old validity store takes any higher fee cap",
    ),
    (
        "*|status|*|old=Parked|new=Ready:*cross_store*",
        Class::Expected,
        "`base-mempool` README, Lanes: an account's nonce sequence is one lane whatever the type (PR #6763 description, Why: \"a sender's lane can span three stores\")",
    ),
    (
        "*|status|*|old=Ready|new=Parked:Funds|*shared_payer*",
        Class::Expected,
        "`base-mempool` README, Funding: per account, the charges of every pooled transaction \"in any role\" are summed",
    ),
    (
        "*|status|*|old=Ready|new=Parked:*|*store_sidecar*",
        Class::Expected,
        "`base_mempool::Wait` (BelowBaseFee, Funds) parks it; the old sidecar files a lane prefix pending and leaves base fee and funding to the build (pool.rs `sync_base_fee`: base fee only ranks eviction)",
    ),
    (
        "*|status|*|old=Ready|new=Parked:*|*store_validity*",
        Class::Expected,
        "`base_mempool::Wait` (BelowBaseFee, Funds, Condition) parks it; the old validity store files a lane prefix pending and leaves the rest to the build",
    ),
    (
        "*|status|*|old=Ready|new=Parked:*Funds*|*multi_store_charges*",
        Class::Expected,
        "`base-mempool` README, Lanes: \"One account's lanes share its balance\" (PR #6763 description, Why: \"each store prices a transaction alone\")",
    ),
    (
        "*|removed|reorg|old=removed|new=kept_*",
        Class::Expected,
        "`base-mempool` README, Chain: rewinding restores `before`; the old state-diff listener flushes every guarded Base and validity transaction on a reorg",
    ),
    (
        "*|removed|block|old=removed|new=kept_Parked:*Funds*",
        Class::Expected,
        "`base-mempool` README, Funding: \"those the balance does not cover wait\"; the old guard evicts them on a balance diff",
    ),
    (
        "*|removed|block|old=removed|new=kept_Parked:*|payer_short,*",
        Class::Expected,
        "`base-mempool` README, Funding (\"those the balance does not cover wait\") and Lanes (a gapped one takes \"none of the balance\"); the old guard drops a transaction whose own cost exceeds the new balance (guard.rs `on_balance_changed`)",
    ),
    (
        "*|order|old_yields_twice",
        Class::Expected,
        "`base-mempool` order module (src/order.rs): reading from the top \"yields every lane in nonce order\"; after a reorg lowers a nonce the old merge yields a protocol successor both from reth's pool and as a bridged descendant of the validity run (best.rs `BridgedDescendants`)",
    ),
    (
        "*|order|same_lane_cross_store",
        Class::Expected,
        "`base-mempool` order module (src/order.rs): reading from the top \"yields every lane in nonce order\"; the old merge yields a protocol successor before its validity-store predecessor after a reorg lowers the nonce",
    ),
    (
        "*|order|*tie_funding_order",
        Class::Expected,
        "`base_mempool::Terms::arrival`: the newest arrival over the lane prefix \"orders transactions of equal rank\"; reth uses the transaction's own submission id",
    ),
    (
        "*|old=Accepted|new=AccountFull|*",
        Class::Expected,
        "`base-mempool` README, Lanes (\"One account's lanes share its balance and its cap\") and Account cap (counts transactions charging an account \"as sender or payer\"); reth's `max_account_slots` counts only the sender's transactions in its own pool, not the sidecar's or the validity store's",
    ),
    (
        "*|old=AlreadyKnown|new=Other(OtherPredicates)|*",
        Class::Expected,
        "`base_mempool::PoolRefusal::OtherPredicates`: \"The pooled copy keeps its own\"",
    ),
    (
        "*|old=Expired|new=InsufficientFunds|*",
        Class::Expected,
        "`base-mempool-check` README, Overview: an account that cannot pay is refused before the pool, which decides the window's expiry on its own values",
    ),
    (
        "*|removed|*|same_slot,*",
        Class::Consequence,
        "the replaced transaction of a submission (admit, resend or reorg re-add) the pools answered differently",
    ),
    (
        "*|removed|reorg_readd|old=removed|new=kept_*",
        Class::Consequence,
        "the old reorg flush emptied the guarded stores, so a re-added transaction competes for room the new pool's rewind kept occupied",
    ),
    ("*lanes_differ*", Class::Consequence, "the pools hold different transactions of this sender"),
    ("*replace_old_only*", Class::Consequence, "only one pool holds the replaced transaction"),
    ("*replace_new_only*", Class::Consequence, "only one pool holds the replaced transaction"),
];

/// Whether `text` matches `pattern`, where `*` matches any text.
fn matches(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else { return false };
    let parts: Vec<&str> = parts.collect();
    for (index, part) in parts.iter().enumerate() {
        if index + 1 == parts.len() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

/// The classification of `signature`, if any.
fn classify(signature: &str) -> Option<(Class, &'static str)> {
    CLASSIFIED
        .iter()
        .find(|(pattern, ..)| matches(pattern, signature))
        .map(|(_, class, reason)| (*class, *reason))
}

/// Prints every difference `harness` recorded and returns their signatures.
fn differences(harness: &Harness) -> BTreeSet<String> {
    for line in &harness.trace {
        println!("  {line}");
    }
    for diff in &harness.diffs {
        println!("{} :: {}", diff.signature, diff.detail);
    }
    harness.diffs.iter().map(|diff| diff.signature.clone()).collect()
}

fn random_cases() -> u32 {
    std::env::var("PROPTEST_CASES").ok().and_then(|cases| cases.parse().ok()).unwrap_or(64)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: random_cases(), ..ProptestConfig::default() })]

    /// Random sequences over six senders, with default and small limits: every difference must
    /// be classified.
    #[test]
    fn differential_random(ops in ops_strategy(), small in any::<bool>()) {
        let limits = if small { Limits::Small } else { Limits::Default };
        let harness = run(&ops, limits);
        let unclassified: Vec<&Diff> =
            harness.diffs.iter().filter(|diff| classify(&diff.signature).is_none()).collect();
        prop_assert!(
            unclassified.is_empty(),
            "unclassified differences with {limits:?} limits:\n{}\ntrace:\n{}",
            unclassified
                .iter()
                .map(|diff| format!("{} :: {}", diff.signature, diff.detail))
                .collect::<Vec<_>>()
                .join("\n"),
            harness.trace.join("\n")
        );
    }
}

#[test]
fn classification_patterns_match() {
    assert!(matches("*|old=Eip7702Policy|*", "default|admit|old=Eip7702Policy|new=Accepted|gap"));
    assert!(matches("*|order|after_fee_drop,*", "small|order|after_fee_drop,tie"));
    assert!(!matches(
        "*|removed|*|new=Evicted|*",
        "default|removed|block|old=removed|new=kept_Ready|-"
    ));
    assert!(matches(
        "*|removed|*|new=Evicted|victim_Parked,newcomer_Parked_gapped,*",
        "small|removed|admit|old=kept_Parked|new=Evicted|victim_Parked,newcomer_Parked_gapped,-"
    ));
    assert!(!matches(
        "*|removed|*|new=Evicted|victim_Parked,newcomer_Parked_gapped,*",
        "small|removed|admit|old=kept_Parked|new=Evicted|victim_Parked_gapped,newcomer_Parked_gapped,-"
    ));
    assert_eq!(classify("default|pending_nonce|same"), None);
    // Evicting a Ready transaction for a Parked newcomer, or refusing a full budget that held a
    // transaction ranked below the newcomer, is undocumented and stays unclassified.
    assert_eq!(
        classify("small|removed|admit|old=kept_Ready|new=Evicted|victim_Ready,newcomer_Parked,-"),
        None
    );
    assert_eq!(classify("small|admit|old=Accepted|new=PoolFull|-,room_below"), None);
    assert!(classify("small|admit|old=Accepted|new=PoolFull|gap,no_room_below").is_some());
    // A resend can replace a pooled transaction too.
    assert!(
        classify(
            "default|removed|resend|old=removed|new=kept_Ready:|same_slot,predicates,store_validity"
        )
        .is_some()
    );
    // The new pool holding what the old one refused at its account cap is a known difference only
    // under default limits (1,024 against 16); with small limits both caps are 4 and the new pool
    // also counts payer roles, so holding more would bypass its cap.
    assert!(classify("default|admit|old=AccountFull|new=Accepted|-").is_some());
    assert_eq!(classify("small|admit|old=AccountFull|new=Accepted|-"), None);
    assert_eq!(classify("small|admit|old=AccountFull|new=Accepted|gap"), None);
    // The old pool refusing a full store while the new one takes the newcomer without evicting
    // anything stays unclassified.
    assert_eq!(classify("small|admit|old=PoolFull|new=Accepted|gap"), None);
    assert!(classify("small|admit|old=PoolFull|new=Accepted|gap,new_evicted").is_some());
    // The new pool's cap spans lanes and stores, so it can refuse a re-added transaction too.
    assert!(classify("small|reorg_readd|old=Accepted|new=AccountFull|-").is_some());
}

impl Harness {
    /// The old pool's status of `hash`.
    fn old_status(&self, hash: TxHash) -> Option<St> {
        self.old.statuses().get(&hash).copied()
    }

    /// The new pool's status of `hash`.
    fn new_status(&self, hash: TxHash) -> Option<St> {
        self.new.statuses(&self.known).get(&hash).map(|(status, _)| *status)
    }

    /// Both statuses of `hash`.
    fn statuses(&self, hash: TxHash) -> (Option<St>, Option<St>) {
        (self.old_status(hash), self.new_status(hash))
    }

    /// The hash the harness signs for `spec`.
    fn hash(spec: &TxSpec) -> TxHash {
        spec.sign().hash
    }
}

const ACCEPTED: (Verdict, Verdict) = (Verdict::Accepted, Verdict::Accepted);
const READY: (Option<St>, Option<St>) = (Some(St::Ready), Some(St::Ready));
const PARKED: (Option<St>, Option<St>) = (Some(St::Parked), Some(St::Parked));

#[test]
fn agree_single_sends_of_every_type() {
    let mut harness = Harness::new(Limits::Default);
    let specs = [
        TxSpec::new(0, 0).kind(Kind::Legacy),
        TxSpec::new(1, 0).kind(Kind::Eip2930).gas(30_000),
        TxSpec::new(2, 0),
        TxSpec::new(4, 0).kind(Kind::Eip7702).gas(50_000),
    ];
    for spec in &specs {
        let spec = TxSpec { authority: 5, ..spec.clone() };
        assert_eq!(harness.send(spec.clone()), ACCEPTED);
        assert_eq!(harness.statuses(Harness::hash(&spec)), READY);
    }
    assert!(differences(&harness).is_empty());
}

#[test]
fn agree_nonce_gaps_out_of_order_arrival_and_gap_fill() {
    let mut harness = Harness::new(Limits::Default);
    harness.send(TxSpec::new(2, 2));
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(2, 2))), PARKED);
    harness.send(TxSpec::new(2, 0));
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(2, 2))), PARKED);
    harness.send(TxSpec::new(2, 1));
    for nonce in 0..3 {
        assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(2, nonce))), READY);
    }
    harness.block(BlockSpec::including(3));
    assert!(differences(&harness).is_empty());
}

#[test]
fn agree_funds_alone_cumulative_and_drained_by_value() {
    let mut harness = Harness::new(Limits::Default);
    // No balance at all.
    let unfunded = harness.send(TxSpec::new(5, 0));
    assert_eq!(unfunded, (Verdict::InsufficientFunds, Verdict::InsufficientFunds));
    // One transfer's worth: the second nonce waits for funds.
    assert_eq!(harness.send(TxSpec::new(3, 0)), ACCEPTED);
    assert_eq!(harness.send(TxSpec::new(3, 1)), ACCEPTED);
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(3, 1))), PARKED);
    // More than the balance alone.
    let alone = harness.send(TxSpec::new(3, 2).fees(2_000, 10));
    assert_eq!(alone, (Verdict::InsufficientFunds, Verdict::InsufficientFunds));
    // A value transfer leaves too little for the next nonce.
    assert_eq!(harness.send(TxSpec::new(0, 0).value(50_000_000)), ACCEPTED);
    assert_eq!(harness.send(TxSpec::new(0, 1)), ACCEPTED);
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(0, 1))), PARKED);
    // A credit funds it; a debit takes the funds away again.
    harness.block(BlockSpec::empty().external(0, External::Credit(1)));
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(0, 1))), READY);
    harness.block(BlockSpec::empty().external(0, External::Debit(2)));
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(0, 1))), PARKED);
    assert!(differences(&harness).is_empty());
}

#[test]
fn agree_base_fee_rising_above_and_falling_below_fee_caps() {
    let mut harness = Harness::new(Limits::Default);
    let tx = TxSpec::new(2, 0).fees(120, 10);
    harness.send(tx.clone());
    harness.send(TxSpec::new(2, 1));
    assert_eq!(harness.statuses(Harness::hash(&tx)), READY);
    harness.block(BlockSpec::empty().base_fee(BaseFeeMove::Spike));
    assert_eq!(harness.statuses(Harness::hash(&tx)), PARKED);
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(2, 1))), PARKED);
    harness.block(BlockSpec::empty().base_fee(BaseFeeMove::Crash));
    assert_eq!(harness.statuses(Harness::hash(&tx)), READY);
    assert!(differences(&harness).is_empty());
}

#[test]
fn agree_blocks_that_include_bump_nonces_and_change_balances() {
    let mut harness = Harness::new(Limits::Default);
    for nonce in 0..3 {
        harness.send(TxSpec::new(2, nonce));
    }
    harness.send(TxSpec::new(4, 0));
    harness.send(TxSpec::new(4, 1));
    // Includes s2n0 and s4n0.
    harness.block(BlockSpec::including(2));
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(2, 0))), (None, None));
    // A transaction neither pool saw takes s2's nonce 1.
    harness.block(BlockSpec::empty().external(2, External::NonceBump));
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(2, 1))), (None, None));
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(2, 2))), READY);
    harness.block(BlockSpec::empty().external(4, External::Debit(1_000)));
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(4, 1))), PARKED);
    harness.block(BlockSpec::empty().external(4, External::Credit(10)));
    assert_eq!(harness.statuses(Harness::hash(&TxSpec::new(4, 1))), READY);
    assert!(differences(&harness).is_empty());
}

#[test]
fn agree_gas_limit_and_intrinsic_gas_refusals() {
    let mut harness = Harness::new(Limits::Default);
    for gas in [31_000_000, 17_000_000, 20_000] {
        let (old, new) = harness.send(TxSpec::new(4, 0).gas(gas));
        assert_eq!(old, new, "gas limit {gas}");
        assert_ne!(old, Verdict::Accepted, "gas limit {gas}");
    }
    assert!(differences(&harness).is_empty());
}

/// Both pools refuse an included tx's bytes `NonceTooLow` at admission. This pins the check and
/// the core pool only: what the mempool answers the client for such a resubmission is a separate
/// contract (`resubmitting_an_included_transaction_is_not_a_final_refusal` in the actor's failing
/// cases).
#[test]
fn agree_duplicate_of_included_tx_is_nonce_too_low() {
    let mut harness = Harness::new(Limits::Default);
    harness.send(TxSpec::new(2, 0));
    harness.block(BlockSpec::including(1));
    let again = harness.resend(Harness::hash(&TxSpec::new(2, 0)));
    assert_eq!(again, (Verdict::NonceTooLow, Verdict::NonceTooLow));
    assert!(differences(&harness).is_empty());
}

#[test]
fn agree_tiny_tips_under_default_minimums() {
    let mut harness = Harness::new(Limits::Default);
    for (sender, tip) in [(0, 0), (2, 1)] {
        let spec = TxSpec::new(sender, 0).fees(1_000, tip);
        assert_eq!(harness.send(spec.clone()), ACCEPTED);
        assert_eq!(harness.statuses(Harness::hash(&spec)), READY);
    }
    assert!(differences(&harness).is_empty());
}

#[test]
fn agree_exact_ten_percent_bump_and_just_under() {
    let mut harness = Harness::new(Limits::Default);
    harness.send(TxSpec::new(2, 0).fees(1_000, 100));
    assert_eq!(harness.send(TxSpec::new(2, 0).fees(1_100, 110)), ACCEPTED);
    let under = harness.send(TxSpec::new(2, 0).fees(1_209, 121));
    assert_eq!(under, (Verdict::ReplacementUnderpriced, Verdict::ReplacementUnderpriced));
    let tip_under = harness.send(TxSpec::new(2, 0).fees(2_000, 120));
    assert_eq!(tip_under, (Verdict::ReplacementUnderpriced, Verdict::ReplacementUnderpriced));
    assert!(differences(&harness).is_empty());
}

/// Scenario: the same signed bytes are submitted twice while pooled.
/// Old: reth refuses the second copy as already imported. New: `Held`, as the `base-mempool`
/// README (Answers) documents ("`Held` (in the pool, including the same bytes with matching
/// predicate conditions)").
#[test]
fn expected_duplicate_of_pooled_tx_is_held() {
    let mut harness = Harness::new(Limits::Default);
    harness.send(TxSpec::new(2, 0));
    let again = harness.resend(Harness::hash(&TxSpec::new(2, 0)));
    assert_eq!(again, (Verdict::AlreadyKnown, Verdict::Accepted));
}

/// Scenario: an EIP-1559 transaction tipping 100 is replaced by one with twice the fee cap and a
/// zero tip. Old: reth skips the tip bump when the new tip is zero
/// (`PriceBumpConfig::is_replacement_underpriced`) and replaces. New: refused, as
/// `base_mempool::Config::replacement_floor` raises both the max fee and a nonzero max priority
/// fee.
#[test]
fn expected_zero_tip_replacement_needs_tip_bump() {
    let mut harness = Harness::new(Limits::Default);
    harness.send(TxSpec::new(2, 0).fees(1_000, 100));
    let replacement = harness.send(TxSpec::new(2, 0).fees(2_000, 0));
    assert_eq!(replacement, (Verdict::Accepted, Verdict::ReplacementUnderpriced));
    assert!(differences(&harness).iter().any(|signature| signature.contains("zero_tip")));
}

/// Scenario: a legacy transaction priced 1,000 is replaced by an EIP-1559 one with fee cap 1,100
/// and tip 10. Old: reth reads no tip on the legacy transaction and replaces. New: refused: the
/// gas price is the max priority fee of a legacy or EIP-2930 transaction (`base-mempool-check`
/// `Check::check_gas`), and `base_mempool::Config::replacement_floor` raises it.
#[test]
fn expected_legacy_gas_price_counts_as_tip_for_replacement() {
    let mut harness = Harness::new(Limits::Default);
    harness.send(TxSpec::new(2, 0).kind(Kind::Legacy).fees(1_000, 1_000));
    let replacement = harness.send(TxSpec::new(2, 0).fees(1_100, 10));
    assert_eq!(replacement, (Verdict::Accepted, Verdict::ReplacementUnderpriced));
    // The other way round both replace.
    harness.send(TxSpec::new(4, 0).fees(1_000, 10));
    let back = harness.send(TxSpec::new(4, 0).kind(Kind::Legacy).fees(1_100, 1_100));
    assert_eq!(back, ACCEPTED);
}

/// Scenario: A (legacy, 300) outranks B (fee cap 1,000, tip 150) at base fee 100; the base fee
/// rises to 300 (A tips 0) and falls back to 100. Old: reth keeps the priority it gave A at 300,
/// since `TxPool::update_basefee` re-prioritizes only when the base fee rises, so B stays first.
/// New: A first again, as the `base-mempool` order module (`src/order.rs`) ranks by
/// `min(max_priority_fee_per_gas, max_fee_per_gas - base_fee_per_gas)` at the current base fee.
#[test]
fn expected_best_order_follows_base_fee_after_it_falls() {
    let mut harness = Harness::new(Limits::Default);
    let a = TxSpec::new(2, 0).kind(Kind::Legacy).fees(300, 300);
    let b = TxSpec::new(4, 0).fees(1_000, 150);
    harness.send(a.clone());
    harness.send(b.clone());
    let (a, b) = (Harness::hash(&a), Harness::hash(&b));
    assert_eq!(harness.old.best(), vec![a, b]);
    harness.block(BlockSpec::empty().base_fee(BaseFeeMove::Spike));
    harness.block(BlockSpec::empty().base_fee(BaseFeeMove::Crash));
    assert_eq!(harness.world.base_fee, START_BASE_FEE);
    assert_eq!(harness.new.best(), vec![a, b]);
    assert_eq!(harness.old.best(), vec![b, a]);
}

/// Scenario: a block consumes sender 2's nonce 0 with a transaction neither pool held, making
/// its pooled nonce 1 Ready; a one-block reorg undoes that block. Old: reth keeps nonce 1 pending
/// behind the reopened gap. New: Parked, as the `base-mempool` README (Lanes) makes "Ready a
/// prefix of a lane", and a rewind restores the block's before values (Chain).
#[test]
fn expected_reorg_lowering_a_nonce_parks_its_successors() {
    let mut harness = Harness::new(Limits::Default);
    let next = TxSpec::new(2, 1);
    harness.send(next.clone());
    harness.block(BlockSpec::empty().external(2, External::NonceBump));
    assert_eq!(harness.statuses(Harness::hash(&next)), READY);
    harness.reorg();
    assert_eq!(harness.statuses(Harness::hash(&next)), (Some(St::Ready), Some(St::Parked)));
}

/// Scenario: with small limits (6 transactions in a budget), six Ready transactions fill the
/// pool and a transaction behind a nonce gap arrives. Old: reth files it in its own queued
/// subpool, which has room. New: refused, as the `base-mempool` README (Order) has one fee order
/// per budget for Ready and Parked, `base_mempool::Standing` ranks "Ready above Parked", and
/// admission evicts only below the newcomer (`Pool::make_room` in `src/admit.rs`).
#[test]
fn expected_parked_arrival_cannot_evict_ready_in_a_full_budget() {
    let mut harness = Harness::new(Limits::Small);
    for nonce in 0..4 {
        harness.send(TxSpec::new(4, nonce));
    }
    harness.send(TxSpec::new(2, 0));
    harness.send(TxSpec::new(2, 1));
    let gapped = harness.send(TxSpec::new(0, 1));
    assert_eq!(gapped, (Verdict::Accepted, Verdict::PoolFull));
}

/// Scenario: with small limits, sender 1 (two transfers' worth) spends its whole balance on its
/// nonce 0, so its Base nonce 1 waits on funds; four zero-tip transactions of other senders fill
/// the rest of the budget, and sender 1 sends a zero-tip Base transaction on a nonce channel.
/// Old: the sidecar, a separate store, has room and takes it. New: refused. The newcomer arrives
/// last, so its account's balance does not cover it (`base-mempool` README, Funding) and it
/// would be Parked, and the only Parked transaction ranks equal to it, not "strictly below the
/// newcomer" (`Pool::make_room` in `src/admit.rs`). The random test's estimate of room must
/// count funding.
#[test]
fn expected_unfunded_arrival_cannot_evict_an_equal_parked_tx() {
    let mut harness = Harness::new(Limits::Small);
    let zero_tip = |spec: TxSpec, fee| spec.fees(fee, 0);
    harness.send(zero_tip(TxSpec::new(3, 0), 100));
    harness.send(zero_tip(TxSpec::new(0, 1), 100));
    harness.send(zero_tip(TxSpec::new(2, 0), 100));
    harness.send(zero_tip(TxSpec::new(1, 0), 2_000));
    let parked = zero_tip(TxSpec::base(1, BaseKey::Account, 1).gas(60_000), 100);
    harness.send(parked.clone());
    harness.send(zero_tip(TxSpec::new(0, 0), 100));
    assert_eq!(harness.statuses(Harness::hash(&parked)).1, Some(St::Parked));
    let channel = zero_tip(TxSpec::base(1, BaseKey::Channel(1), 0).gas(60_000), 100);
    assert_eq!(harness.send(channel), (Verdict::Accepted, Verdict::PoolFull));
    let unclassified: Vec<&str> = harness
        .diffs
        .iter()
        .map(|diff| diff.signature.as_str())
        .filter(|signature| classify(signature).is_none())
        .collect();
    assert!(unclassified.is_empty(), "{unclassified:?}");
}

/// Scenario: with small limits, five Ready transactions and one behind a gap fill the budget and
/// a Ready transaction arrives. Old: reth's pending subpool has room and keeps all seven. New:
/// the Parked transaction is evicted for the Ready one, as eviction reads the budget's order
/// "from the bottom ..., Parked first" (`base-mempool` README, Order).
#[test]
fn expected_ready_arrival_evicts_parked_in_a_full_budget() {
    let mut harness = Harness::new(Limits::Small);
    for nonce in 0..4 {
        harness.send(TxSpec::new(4, nonce));
    }
    harness.send(TxSpec::new(2, 0));
    let gapped = TxSpec::new(0, 1);
    harness.send(gapped.clone());
    assert_eq!(harness.send(TxSpec::new(1, 0)), ACCEPTED);
    assert_eq!(harness.statuses(Harness::hash(&gapped)), (Some(St::Parked), None));
}

/// Scenario: with small limits (4 per account), a sender pools nonces 1 to 4 behind a gap, then
/// sends nonce 0. Old: reth always admits the on-chain nonce past the account cap and keeps all
/// five. New: nonce 0 evicts the highest Parked nonce of its own lane, as the `base-mempool`
/// README (Order) allows: "At the account cap, the victim is a Parked transaction charging the
/// account, outside the newcomer's lane when possible".
#[test]
fn expected_gap_filler_at_account_cap_evicts_own_highest_parked() {
    let mut harness = Harness::new(Limits::Small);
    for nonce in 1..5 {
        harness.send(TxSpec::new(4, nonce));
    }
    assert_eq!(harness.send(TxSpec::new(4, 0)), ACCEPTED);
    let last = Harness::hash(&TxSpec::new(4, 4));
    assert_eq!(harness.old_status(last), Some(St::Ready));
    assert_eq!(harness.new_status(last), None);
}

/// Scenario: with default limits, one sender pools 17 consecutive nonces. Old: reth refuses the
/// 17th (`max_account_slots`, 16). New: holds it (`base_mempool::Config` default
/// `max_account_txs`, 1,024). A known difference from reth; the intended cap is undecided, so
/// this pins today's value and changes when the cap does.
#[test]
fn known_default_account_cap_is_1024_not_16() {
    let mut harness = Harness::new(Limits::Default);
    for nonce in 0..16 {
        assert_eq!(harness.send(TxSpec::new(4, nonce)), ACCEPTED);
    }
    assert_eq!(harness.send(TxSpec::new(4, 16)), (Verdict::AccountFull, Verdict::Accepted));
}

/// Scenario: with default limits, a sender pools 16 nonces (reth's slot limit) and replaces
/// nonce 5 with a 10% bump. Old: reth checks its account cap before replacement and refuses
/// ("txpool is full"). New: replaces, as `base_mempool::Pool::admit` decides the replacement
/// before the account limit, and a replacement leaves the account's count unchanged.
#[test]
fn expected_replacement_at_account_cap_is_accepted() {
    let mut harness = Harness::new(Limits::Default);
    for nonce in 0..16 {
        harness.send(TxSpec::new(4, nonce));
    }
    let replacement = harness.send(TxSpec::new(4, 5).fees(1_100, 11));
    assert_eq!(replacement, (Verdict::AccountFull, Verdict::Accepted));
}

/// Scenario: sender 0 pools nonce 0 tipping 0, sender 2 nonce 0 tipping 0, then sender 0 nonce 1
/// tipping 20. Old: reth yields sender 0's nonce 1 on its own tip once nonce 0 is out, ahead of
/// sender 2. New: nonce 1 ranks at its lane's prefix minimum (0) and the tie goes to the earlier
/// arrival, as the `base-mempool` order module (`src/order.rs`) states ("a transaction ranks at
/// the minimum over its lane prefix").
#[test]
fn expected_lane_ranks_by_its_prefix_minimum() {
    let mut harness = Harness::new(Limits::Default);
    let first = TxSpec::new(0, 0).fees(1_000, 0);
    let other = TxSpec::new(2, 0).fees(1_000, 0);
    let second = TxSpec::new(0, 1).fees(1_000, 20);
    for spec in [&first, &other, &second] {
        harness.send(spec.clone());
    }
    let (first, other, second) =
        (Harness::hash(&first), Harness::hash(&other), Harness::hash(&second));
    assert_eq!(harness.old.best(), vec![first, second, other]);
    assert_eq!(harness.new.best(), vec![first, other, second]);
}

/// The base transaction scenarios of phase 2 on which both pools agree: account nonce, nonce
/// channel with a gap, nonceless inside its window, sponsored, and their inclusion.
#[test]
fn agree_base_transactions_admission_and_inclusion() {
    let mut harness = Harness::new(Limits::Default);
    let specs = [
        TxSpec::base(4, BaseKey::Account, 0),
        TxSpec::base(4, BaseKey::Channel(1), 0),
        TxSpec::base(4, BaseKey::Channel(1), 1),
        TxSpec::base(4, BaseKey::Nonceless, 0),
        TxSpec::base(2, BaseKey::Channel(2), 0).payer(4),
    ];
    for spec in &specs {
        assert_eq!(harness.send(spec.clone()), ACCEPTED, "{spec:?}");
        assert_eq!(harness.statuses(Harness::hash(spec)), READY, "{spec:?}");
    }
    let gapped = TxSpec::base(4, BaseKey::Channel(1), 3);
    assert_eq!(harness.send(gapped.clone()), ACCEPTED);
    assert_eq!(harness.statuses(Harness::hash(&gapped)), PARKED);
    // The window ends too far ahead.
    let mut far = TxSpec::base(2, BaseKey::Nonceless, 0);
    far.valid_before_ms = (GENESIS_SECS + 40) * 1_000;
    assert_eq!(harness.send(far), (Verdict::NoncelessWindow, Verdict::NoncelessWindow));
    harness.block(BlockSpec::including(10));
    harness.block(BlockSpec::including(10));
    for spec in &specs {
        assert_eq!(harness.statuses(Harness::hash(spec)), (None, None), "{spec:?}");
    }
    let used = harness.send(TxSpec::base(4, BaseKey::Channel(1), 1).fees(2_000, 20));
    assert_eq!(used, (Verdict::NonceTooLow, Verdict::NonceTooLow));
    assert!(differences(&harness).is_empty());
}

/// Validity submissions on which both pools agree: a block-number bound in range is taken, a
/// passed or too distant one or none is refused, and a predicate submission replaces the regular
/// transaction on its nonce across stores.
#[test]
fn agree_validity_expiry_and_cross_store_replacement() {
    let mut harness = Harness::new(Limits::Default);
    let held = TxSpec::new(2, 0).predicates(vec![Pred::BlockAtMost(10)]);
    assert_eq!(harness.send(held.clone()), ACCEPTED);
    assert_eq!(harness.statuses(Harness::hash(&held)), READY);
    for predicates in [
        vec![Pred::BlockAtMost(0)],
        vec![Pred::BlockAtMost(1_000)],
        vec![Pred::BalanceAtLeast(4, 1)],
    ] {
        let refused = harness.send(TxSpec::new(4, 0).predicates(predicates));
        assert_eq!(refused, (Verdict::ValidityRefused, Verdict::ValidityRefused));
    }
    let regular = TxSpec::new(1, 0).fees(500, 5);
    harness.send(regular.clone());
    let with_predicates = TxSpec::new(1, 0).fees(600, 20).predicates(vec![Pred::BlockAtMost(5)]);
    assert_eq!(harness.send(with_predicates), ACCEPTED);
    assert_eq!(harness.statuses(Harness::hash(&regular)), (None, None));
    assert!(differences(&harness).is_empty());
}

/// Scenario: a validity transaction whose balance predicate does not hold at the head. Old: the
/// validity store files it pending and leaves its predicates to the build. New: Parked on the
/// condition (`base_mempool::Wait::Condition`, "A condition does not hold"); the `base-mempool`
/// README derives conditions from the predicates.
#[test]
fn expected_unmet_predicate_parks_validity_tx() {
    let mut harness = Harness::new(Limits::Default);
    let spec =
        TxSpec::new(2, 0).predicates(vec![Pred::BlockAtMost(10), Pred::BalanceAtLeast(2, 1_000)]);
    assert_eq!(harness.send(spec.clone()), ACCEPTED);
    assert_eq!(harness.statuses(Harness::hash(&spec)), (Some(St::Ready), Some(St::Parked)));
    harness.block(BlockSpec::empty().external(2, External::Credit(2_000)));
    assert_eq!(harness.statuses(Harness::hash(&spec)), READY);
}

/// Scenario: a validity transaction is replaced by the same with predicates and a fee cap 1 wei
/// higher. Old: `BasePooledTransaction::is_replacement_underpriced` takes any higher fee cap when
/// both carry predicates. New: refused, as `base_mempool::Config::replacement_floor` applies to
/// every replay slot (`PoolRefusal::ReplacementUnderpriced`).
#[test]
fn expected_validity_replacement_needs_the_bump() {
    let mut harness = Harness::new(Limits::Default);
    harness.send(TxSpec::new(0, 0).predicates(vec![Pred::BlockAtMost(10), Pred::NonceIs(0, 0)]));
    let replacement =
        harness.send(TxSpec::new(0, 0).fees(1_001, 10).predicates(vec![Pred::BlockAtMost(10)]));
    assert_eq!(replacement, (Verdict::Accepted, Verdict::ReplacementUnderpriced));
}

/// Scenario: nonce 0 carries predicates, nonce 1 does not. Old: nonce 0 lives in the validity
/// store and nonce 1 in reth's pool, which sees a gap and queues it. New: both Ready, as the
/// `base-mempool` README (Lanes) makes an account's nonce sequence one lane whatever the type
/// (PR #6763 description, Why: "a sender's lane can span three stores").
#[test]
fn expected_successor_of_a_validity_tx_is_ready() {
    let mut harness = Harness::new(Limits::Default);
    harness.send(TxSpec::new(1, 0).fees(500, 10).predicates(vec![Pred::BlockAtMost(5)]));
    let next = TxSpec::new(1, 1).fees(500, 10);
    harness.send(next.clone());
    assert_eq!(harness.statuses(Harness::hash(&next)), (Some(St::Parked), Some(St::Ready)));
}

/// Scenario: a regular transaction and an older validity transaction tie on tip. Old: reth's
/// `UnifiedTipPriority` breaks the tie by fewer predicates, so the regular one goes first. New:
/// the earlier arrival goes first: `base_mempool::Standing` orders equal ranks "older first".
#[test]
fn expected_tie_goes_to_earlier_arrival_not_fewer_predicates() {
    let mut harness = Harness::new(Limits::Default);
    let validity = TxSpec::new(2, 0).predicates(vec![Pred::BlockAtMost(10)]);
    let regular = TxSpec::new(1, 0);
    harness.send(validity.clone());
    harness.send(regular.clone());
    let (validity, regular) = (Harness::hash(&validity), Harness::hash(&regular));
    assert_eq!(harness.old.best(), vec![regular, validity]);
    assert_eq!(harness.new.best(), vec![validity, regular]);
}

/// Scenario: payer 1 (two transfers' worth) sponsors three Base transactions it can fund one at a
/// time but not together. Old: all three pending. New: only what the payer covers is Ready, the
/// rest Parked on funds, as the `base-mempool` README (Funding) sums, for each account, "the
/// charges of every pooled transaction ... (Ready or Parked, in any role)".
#[test]
fn expected_payer_funds_its_sponsored_txs_together() {
    let mut harness = Harness::new(Limits::Default);
    let sponsored: Vec<TxSpec> = [(2, 1), (2, 2), (4, 3)]
        .into_iter()
        .map(|(sender, key)| {
            TxSpec::base(sender, BaseKey::Channel(key), 0).gas(60_000).fees(500, 5).payer(1)
        })
        .collect();
    for spec in &sponsored {
        assert_eq!(harness.send(spec.clone()), ACCEPTED);
    }
    let statuses: Vec<_> =
        sponsored.iter().map(|spec| harness.statuses(Harness::hash(spec))).collect();
    assert_eq!(
        statuses,
        vec![READY, (Some(St::Ready), Some(St::Parked)), (Some(St::Ready), Some(St::Parked))]
    );
}

/// Scenario: a block lowers payer 1's balance below what each of its sponsored transactions
/// costs. Old: the state-diff listener evicts them. New: they stay Parked on funds and become
/// Ready when the balance returns, as the `base-mempool` README states for charges the balance
/// does not cover ("those the balance does not cover wait").
#[test]
fn expected_sponsored_txs_wait_when_the_payer_balance_drops() {
    let mut harness = Harness::new(Limits::Default);
    let spec = TxSpec::base(2, BaseKey::Channel(1), 0).gas(60_000).fees(500, 5).payer(1);
    harness.send(spec.clone());
    harness.block(BlockSpec::empty().external(1, External::Debit(1)));
    assert_eq!(harness.statuses(Harness::hash(&spec)), (None, Some(St::Parked)));
    harness.block(BlockSpec::empty().external(1, External::Credit(5)));
    assert_eq!(harness.statuses(Harness::hash(&spec)), (None, Some(St::Ready)));
}

/// Scenario: one payer sponsors 17 Base transactions. Old: the guard refuses the 17th
/// (`DEFAULT_PAYMENT_LIMIT`, 16). New: holds it, as `base_mempool::Config` default
/// `max_account_txs` (1,024) counts transactions charging an account "as sender or payer". A
/// known difference from the old guard; the intended cap is undecided, so this pins today's
/// value and changes when the cap does.
#[test]
fn known_payer_cap_is_1024_not_16() {
    let mut harness = Harness::new(Limits::Default);
    for key in 1..=16 {
        assert_eq!(harness.send(TxSpec::base(2, BaseKey::Channel(key), 0).payer(4)), ACCEPTED);
    }
    let last = harness.send(TxSpec::base(2, BaseKey::Channel(17), 0).payer(4));
    assert_eq!(last, (Verdict::AccountFull, Verdict::Accepted));
}

/// Scenario: a nonce-channel Base transaction whose fee cap the base fee passes. Old: the sidecar
/// keeps it pending, since its base fee only ranks eviction candidates (`sync_base_fee`) and the
/// build checks the fee cap. New: Parked below the base fee (`base_mempool::Wait::BelowBaseFee`,
/// "Its max fee is below the base fee").
#[test]
fn expected_sidecar_tx_below_base_fee_is_parked() {
    let mut harness = Harness::new(Limits::Default);
    let spec = TxSpec::base(4, BaseKey::Channel(1), 0).fees(150, 10);
    harness.send(spec.clone());
    assert_eq!(harness.statuses(Harness::hash(&spec)), READY);
    harness.block(BlockSpec::empty().base_fee(BaseFeeMove::Spike));
    assert_eq!(harness.statuses(Harness::hash(&spec)), (Some(St::Ready), Some(St::Parked)));
}

/// Scenario: a Base transaction is pooled, then a one-block reorg undoes an empty block. Old: the
/// state-diff listener flushes every guarded transaction on a reorg
/// (`maintain_state_diff_invalidation`), so it is gone. New: kept, as a rewind restores the
/// block's before values (`base-mempool` README, Chain).
#[test]
fn expected_reorg_keeps_base_transactions() {
    let mut harness = Harness::new(Limits::Default);
    harness.block(BlockSpec::empty());
    let spec = TxSpec::base(4, BaseKey::Channel(1), 0);
    harness.send(spec.clone());
    harness.reorg();
    assert_eq!(harness.statuses(Harness::hash(&spec)), (None, Some(St::Ready)));
}

/// Scenario: sender 3 (one transfer's worth at fee cap 1,000) pools a nonceless Base transaction
/// in the sidecar, then a Base transaction on its account nonce in reth's pool; together they
/// exceed its balance. Old: each store funds its own, both pending. New: the second waits for
/// funds, as the `base-mempool` README (Lanes) has "One account's lanes share its balance" (PR
/// #6763 description, Why: "each store prices a transaction alone").
#[test]
fn expected_funding_spans_old_stores() {
    let mut harness = Harness::new(Limits::Default);
    let nonceless = TxSpec::base(3, BaseKey::Nonceless, 0).fees(150, 150);
    let account = TxSpec::base(3, BaseKey::Account, 0).fees(300, 50).gas(60_000);
    harness.send(nonceless.clone());
    harness.send(account.clone());
    assert_eq!(harness.statuses(Harness::hash(&nonceless)), READY);
    assert_eq!(harness.statuses(Harness::hash(&account)), (Some(St::Ready), Some(St::Parked)));
}

/// Scenario: the same signed bytes are submitted again with other predicates. Old: refused as
/// already imported (by hash). New: refused because the pooled copy keeps its own predicates
/// (`base_mempool::PoolRefusal::OtherPredicates`, "The pooled copy keeps its own").
#[test]
fn expected_same_bytes_with_other_predicates_keep_the_pooled_copy() {
    let mut harness = Harness::new(Limits::Default);
    let first = TxSpec::new(2, 0).predicates(vec![Pred::BlockAtMost(10)]);
    harness.send(first);
    let other = harness.send(TxSpec::new(2, 0).predicates(vec![Pred::BlockAtMost(12)]));
    assert_eq!(other.0, Verdict::AlreadyKnown);
    assert_eq!(other.1, Verdict::Other("OtherPredicates".to_owned()));
}

/// Scenario: validity transactions: sender 1's nonce 1 arrives, then sender 2's nonce 0 at the
/// same tip, then sender 1's nonce 0 with a higher tip. Old: the validity store breaks the tie
/// between sender 1's nonce 1 and sender 2's nonce 0 by each one's own submission, so sender 1's
/// nonce 1 goes first. New: the tie goes by funding order, the latest arrival among a transaction
/// and its lane predecessors (`base_mempool::Terms::arrival`, "Newest arrival over the lane
/// prefix. Orders transactions of equal rank"), so sender 2's nonce 0 goes first. (Reth's
/// protocol pool agrees with the new pool here: it numbers a transaction again when it is
/// promoted.)
#[test]
fn expected_tie_follows_the_latest_arrival_in_the_lane() {
    let mut harness = Harness::new(Limits::Default);
    let window = vec![Pred::BlockAtMost(10)];
    let successor = TxSpec::new(1, 1).predicates(window.clone());
    let other = TxSpec::new(2, 0).predicates(window.clone());
    let filler = TxSpec::new(1, 0).fees(1_000, 50).predicates(window);
    for spec in [&successor, &other, &filler] {
        assert_eq!(harness.send(spec.clone()), ACCEPTED);
    }
    let [successor, other, filler] = [&successor, &other, &filler].map(Harness::hash);
    assert_eq!(harness.old.best(), vec![filler, successor, other]);
    assert_eq!(harness.new.best(), vec![filler, other, successor]);
}

/// Scenario: sender 1 (two transfers' worth) pools a Base transaction behind a nonce gap; a block
/// then lowers its balance below that transaction's cost. Old: the state-diff listener drops it
/// (`MempoolGuard::on_balance_changed`, cost above the new balance). New: it stays Parked, as the
/// `base-mempool` README says a transaction behind a gap "takes a place under the cap but none of
/// the balance until the gap is filled", and charges the balance does not cover wait.
#[test]
fn expected_gapped_tx_survives_a_balance_drop() {
    let mut harness = Harness::new(Limits::Default);
    let spec = TxSpec::base(1, BaseKey::Account, 1).gas(60_000).fees(500, 5);
    assert_eq!(harness.send(spec.clone()), ACCEPTED);
    harness.block(BlockSpec::empty().external(1, External::Debit(1)));
    assert_eq!(harness.statuses(Harness::hash(&spec)), (None, Some(St::Parked)));
}
