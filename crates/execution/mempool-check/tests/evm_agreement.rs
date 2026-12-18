//! Property tests: the check against the real Base EVM, on random transactions over random
//! states.
//!
//! A case builds one state, which backs both the check's [`State`] and a revm database, and a
//! head whose L1 info is read from that database as execution reads it, so the check prices L1
//! and operator fees on the values execution reads. The transactions are signed legacy ones (with
//! and without a chain id), EIP-2930, EIP-1559 and EIP-7702 ones, with random authorizations,
//! valid or not, and Base transactions on the account nonce, on nonce channels or
//! nonceless, with or without a payer, a coinbase tip, a delegation and a protocol window.
//! Senders may hold plain contract code or an EIP-7702 delegation. Most cases are made valid, then
//! moved just past one rule, so that they reach the EVM or the rule's edge. The EVM side is the
//! block executor the builder uses ([`BaseBlockExecutor`]) on the block after the head, with its
//! pre-execution changes applied.
//!
//! Since subsecond blocks, head and block times carry a millisecond part, and the block may share
//! the head's second; before, they are whole seconds. Execution reads a Base transaction's window
//! against the block's seconds and the millisecond part the `BaseTime` predeploy holds, which the
//! block's metadata deposit writes before any pool transaction: the test runs no deposit, so the
//! block's state holds that part already. Other transactions read no time.
//!
//! Soundness: when the check accepts a transaction and it is Ready in that block, the EVM never
//! refuses it. Ready means:
//!
//! - its nonce is the next of its sequence: the account nonce, the nonce channel word, or for a
//!   nonceless transaction an unused one-time id,
//! - its max fee is at least the block's base fee,
//! - the block's millisecond time is inside its window (inclusive for a nonce-bearing
//!   transaction, exclusive at `valid_before` for a nonceless one),
//! - its predicates hold in the block.
//!
//! The rest of what the EVM checks the check already decided on the head's own state and limits:
//! the funds of every charged account (gas at the max fee, the L1 and operator fees, the value
//! and the coinbase tip), the gas against the block and transaction caps, and the DA footprint.
//! The executor may still return a result that reverts or halts, a Base transaction whose calls
//! revert included, and it skips an invalid EIP-7702 authorization instead of refusing the
//! transaction. Any error is a disagreement.
//!
//! The funds rule is checked at its edge too: with every charged account holding exactly what the
//! check charges it, the check accepts and the EVM includes, and one wei less the check refuses for
//! lack of funds. For an Ethereum transaction the EVM then refuses as well: the costs agree to the
//! wei. For a Base transaction the check's cost is an upper bound: the EVM prepays gas at the
//! effective gas price, not the max fee, and a coinbase tip the sender cannot pay only reverts the
//! first phase.
//!
//! Where the check's policy leaves headroom under the EVM's rule, the cases cross both edges: a
//! nonceless transaction's window may end up to 20 seconds after the head for the check, and up
//! to 30 seconds after the block for the nonce manager.
//!
//! Balances stay below `2^128` wei, which no account can hold. Above it they part on overflow:
//! revm rejects a transaction whose gas limit times max fee does not fit in a `u128`, or
//! whose gas cost plus value does not fit in a `U256` (`OverflowPaymentInTransaction`), while the
//! check saturates its cost, so an account holding `U256::MAX` would pass it. Below `2^128` the
//! check refuses such a transaction for lack of funds.
//!
//! With a fixed policy and upgrade, rules on the bytes or on facts that persist on canonical
//! extensions keep a transaction out: later blocks and times, a block gas limit that grows,
//! nonces and nonce channels that only grow, arbitrary balances and other storage, delegations
//! set or cleared, plain contract code kept. A one-time id held by the nonce manager is
//! refused until the transaction's own window ends, after which the pool refuses it as expired. A
//! refusal [`Check::shape`] gives is the one [`Check::check`] gives on any state. And where the EVM
//! has a rule of its own (the chain id, a used nonce, the intrinsic gas, the init code size, the
//! per-transaction gas cap, a sender with code, an empty authorization list, a delegation over
//! code), it refuses the same transaction in the next block for that rule, or for one it checks
//! first, in a block that would refuse it for nothing else (room for its gas, no base fee, funds
//! to pay).

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicUsize, Ordering},
};

use alloy_consensus::{
    SignableTransaction, Signed, TxEip1559, TxEip2930, TxEip7702, TxLegacy, transaction::Recovered,
};
use alloy_eips::{
    BlockNumHash,
    eip2718::{Encodable2718, WithEncoded},
    eip2930::{AccessList, AccessListItem},
    eip7702::Authorization,
};
use alloy_evm::{
    EvmEnv, EvmFactory,
    block::{BlockExecutionError, BlockExecutor, BlockValidationError},
};
use alloy_hardforks::ForkCondition;
use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, TxKind, U256, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_base_tx::NonceManagerSlots;
use base_common_chains::ChainUpgrades;
use base_common_consensus::{
    AccountChange, BasePooledTransaction, BaseTxEnvelope, Call, Delegation, Predeploys, TxBase,
    TxBaseConstants, TxBaseSigned,
};
use base_common_evm::{
    AlloyReceiptBuilder, BaseBlockExecutionCtx, BaseBlockExecutor, BaseEvmFactory, BaseFeature,
    BaseSpecId, BaseTime, BaseTransactionError, BaseUpgrade, L1BlockInfo,
};
use base_mempool::{AccountState, CodeHash, Conditional, Op, ReplaySlot, StorageSlot};
use base_mempool_check::{
    Check, CheckConfig, CheckError, CheckRefusal, Head, State, StateError, Submission,
    SubmittedPredicate, Validity, ValidityError,
};
use proptest::{
    prelude::*,
    test_runner::{RngSeed, TestRunner},
};
use revm::{
    context::{BlockEnv, CfgEnv, result::InvalidTransaction},
    database::{CacheDB, EmptyDB, State as Database},
    state::{AccountInfo, Bytecode},
};

const CHAIN_ID: u64 = 8453;
/// The signing keys: senders, payers and authorities.
const SIGNERS: usize = 3;
const RECIPIENT: Address = Address::repeat_byte(0x99);
/// Code that is neither empty nor a delegation.
const PLAIN_CODE: [u8; 5] = [0x60, 0x00, 0x60, 0x00, 0xf3];
const UPGRADES: [BaseUpgrade; 7] = [
    BaseUpgrade::Isthmus,
    BaseUpgrade::Jovian,
    BaseUpgrade::Azul,
    BaseUpgrade::Beryl,
    BaseUpgrade::Cobalt,
    BaseUpgrade::Denim,
    BaseUpgrade::Everest,
];

fn signer(index: usize) -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::repeat_byte(0x11 * (index as u8 + 1))).unwrap()
}

fn address(index: usize) -> Address {
    signer(index).address()
}

fn delegation(target: Address) -> Bytes {
    [&TxBaseConstants::DELEGATION_INDICATOR_PREFIX[..], target.as_slice()].concat().into()
}

/// The proptest configuration: `default` cases, or `PROPTEST_CASES`.
fn config(default: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES").ok().and_then(|cases| cases.parse().ok());
    ProptestConfig { cases: cases.unwrap_or(default), ..ProptestConfig::default() }
}

#[derive(Debug, Clone, Default)]
struct Account {
    balance: U256,
    nonce: u64,
    code: Bytes,
}

/// The state at the head, which both the check and the EVM read.
#[derive(Debug, Clone, Default)]
struct World {
    accounts: BTreeMap<Address, Account>,
    storage: BTreeMap<(Address, U256), U256>,
}

impl World {
    fn account_mut(&mut self, address: Address) -> &mut Account {
        self.accounts.entry(address).or_default()
    }

    fn slot(&self, address: Address, slot: U256) -> U256 {
        self.storage.get(&(address, slot)).copied().unwrap_or_default()
    }

    fn database(&self) -> Database<CacheDB<EmptyDB>> {
        let mut cache = CacheDB::<EmptyDB>::default();
        for (address, account) in &self.accounts {
            let mut info = AccountInfo {
                balance: account.balance,
                nonce: account.nonce,
                ..Default::default()
            };
            if !account.code.is_empty() {
                info.code_hash = keccak256(&account.code);
                info.code = Some(Bytecode::new_raw(account.code.clone()));
            }
            cache.insert_account_info(*address, info);
        }
        for ((address, slot), value) in &self.storage {
            // revm reads no storage of an account it does not know.
            assert!(self.accounts.contains_key(address), "storage of an unknown account");
            cache.insert_account_storage(*address, *slot, *value).unwrap();
        }
        Database::builder().with_database(cache).build()
    }
}

impl State for World {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        let account = self.accounts.get(&address).cloned().unwrap_or_default();
        let code_hash =
            if account.code.is_empty() { KECCAK256_EMPTY } else { keccak256(&account.code) };
        Ok(AccountState {
            balance: account.balance,
            nonce: account.nonce,
            code_hash: CodeHash::new(code_hash),
        })
    }

    fn code(&self, address: Address) -> Result<Bytes, StateError> {
        Ok(self.accounts.get(&address).map(|account| account.code.clone()).unwrap_or_default())
    }

    fn storage(&self, slot: StorageSlot) -> Result<U256, StateError> {
        Ok(self.slot(slot.address, slot.slot))
    }
}

/// The L1 fee parameters the L1 info predeploy holds.
#[derive(Debug, Clone)]
struct L1Spec {
    l1_base_fee_per_gas: u64,
    l1_base_fee_per_blob_gas: u64,
    l1_base_fee_scalar: u32,
    l1_blob_base_fee_scalar: u32,
    operator_scalar: u32,
    operator_constant: u64,
    da_scalar: u16,
}

impl L1Spec {
    fn write(&self, world: &mut World) {
        let info = Predeploys::L1_BLOCK_INFO;
        let mut scalars = [0u8; 32];
        let base = L1BlockInfo::BASE_FEE_SCALAR_OFFSET;
        let blob = L1BlockInfo::BLOB_BASE_FEE_SCALAR_OFFSET;
        scalars[base..base + 4].copy_from_slice(&self.l1_base_fee_scalar.to_be_bytes());
        scalars[blob..blob + 4].copy_from_slice(&self.l1_blob_base_fee_scalar.to_be_bytes());
        let mut operator = [0u8; 32];
        let da = L1BlockInfo::DA_FOOTPRINT_GAS_SCALAR_OFFSET;
        let scalar = L1BlockInfo::OPERATOR_FEE_SCALAR_OFFSET;
        let constant = L1BlockInfo::OPERATOR_FEE_CONSTANT_OFFSET;
        operator[da..da + 2].copy_from_slice(&self.da_scalar.to_be_bytes());
        operator[scalar..scalar + 4].copy_from_slice(&self.operator_scalar.to_be_bytes());
        operator[constant..constant + 8].copy_from_slice(&self.operator_constant.to_be_bytes());
        for (slot, value) in [
            (L1BlockInfo::L1_BASE_FEE_SLOT, U256::from(self.l1_base_fee_per_gas)),
            (L1BlockInfo::ECOTONE_L1_BLOB_BASE_FEE_SLOT, U256::from(self.l1_base_fee_per_blob_gas)),
            (L1BlockInfo::ECOTONE_L1_FEE_SCALARS_SLOT, U256::from_be_bytes(scalars)),
            (L1BlockInfo::OPERATOR_FEE_SCALARS_SLOT, U256::from_be_bytes(operator)),
        ] {
            world.storage.insert((info, slot), value);
        }
    }
}

fn l1_spec() -> impl Strategy<Value = L1Spec> {
    (
        prop_oneof![Just(0u64), 1u64..100, 1_000_000_000u64..100_000_000_000],
        prop_oneof![Just(0u64), 1u64..1_000],
        // A nonzero base fee scalar: empty Ecotone scalars select the Bedrock formula, which no
        // Base chain uses and the check refuses to price.
        1u32..2_000_000,
        prop_oneof![Just(0u32), 1u32..2_000_000],
        prop_oneof![Just(0u32), 1u32..2_000_000],
        prop_oneof![Just(0u64), 1u64..1_000_000],
        prop_oneof![Just(0u16), 1u16..1_000],
    )
        .prop_map(
            |(
                l1_base_fee_per_gas,
                l1_base_fee_per_blob_gas,
                l1_base_fee_scalar,
                l1_blob_base_fee_scalar,
                operator_scalar,
                operator_constant,
                da_scalar,
            )| L1Spec {
                l1_base_fee_per_gas,
                l1_base_fee_per_blob_gas,
                l1_base_fee_scalar,
                l1_blob_base_fee_scalar,
                operator_scalar,
                operator_constant,
                da_scalar,
            },
        )
}

/// One signer's account: its balance, its nonce, its code (none, a delegation, plain code), and
/// the words of its nonce channels 1 and 2.
#[derive(Debug, Clone)]
struct AccountSpec {
    balance: U256,
    nonce: u64,
    code: u8,
    channels: [U256; 2],
}

/// A balance, below `2^128` wei: no account holds that much, and revm rejects a
/// transaction whose gas limit times max fee does not fit in a `u128`, or whose gas cost plus
/// value does not fit in a `U256` (`OverflowPaymentInTransaction`), where the check, which
/// saturates, would accept it from an account holding `U256::MAX`.
fn balance() -> impl Strategy<Value = U256> {
    prop_oneof![
        Just(U256::ZERO),
        (0u64..1_000_000_000).prop_map(U256::from),
        (0u128..10u128.pow(24)).prop_map(U256::from),
        Just(U256::from(10u128.pow(30))),
        Just(U256::from(u128::MAX)),
    ]
}

fn account_spec() -> impl Strategy<Value = AccountSpec> {
    let channel = prop_oneof![(0u64..3).prop_map(U256::from), Just(U256::MAX)];
    (
        balance(),
        prop_oneof![8 => 0u64..3, 1 => Just(u64::MAX - 1), 1 => Just(u64::MAX)],
        prop_oneof![6 => Just(0u8), 2 => Just(1u8), 2 => Just(2u8)],
        [channel.clone(), channel],
    )
        .prop_map(|(balance, nonce, code, channels)| AccountSpec {
            balance,
            nonce,
            code,
            channels,
        })
}

/// The head: its number, its time in seconds and the millisecond part of its time, its gas limit
/// and its upgrade, and the block after it: seconds later, the millisecond part of its time and
/// its base fee. The millisecond parts count only with subsecond blocks, and then the block may
/// share the head's second (see [`HeadSpec::settle`]).
#[derive(Debug, Clone)]
struct HeadSpec {
    number: u64,
    timestamp: u64,
    head_millis: u64,
    gas_limit: u64,
    upgrade: BaseUpgrade,
    dt: u64,
    block_millis: u64,
    base_fee_per_gas: u64,
}

fn head_spec() -> impl Strategy<Value = HeadSpec> {
    (
        1u64..1_000_000,
        1_700_000_000u64..1_800_000_000,
        prop_oneof![Just(30_000_000u64), Just(1_000_000u64), Just(200_000_000u64)],
        prop::sample::select(UPGRADES.to_vec()),
        0u64..=3,
        prop_oneof![Just(0u64), Just(1u64), Just(7u64), Just(1_000_000_000u64)],
        (millis(), millis()),
    )
        .prop_map(
            |(
                number,
                timestamp,
                gas_limit,
                upgrade,
                dt,
                base_fee_per_gas,
                (head_millis, block_millis),
            )| {
                HeadSpec {
                    number,
                    timestamp,
                    head_millis,
                    gas_limit,
                    upgrade,
                    dt,
                    block_millis,
                    base_fee_per_gas,
                }
            },
        )
}

/// The millisecond part of a block's time: mostly a whole second, as before subsecond blocks.
fn millis() -> impl Strategy<Value = u64> {
    prop_oneof![2 => Just(0u64), 1 => Just(999u64), 2 => 0u64..1_000]
}

impl HeadSpec {
    /// Whether block times carry a millisecond part: before subsecond blocks they are whole
    /// seconds.
    const fn subsecond(&self) -> bool {
        self.upgrade.is_feature_enabled(BaseFeature::SubsecondBlocks)
    }

    const fn head_ms(&self) -> u64 {
        self.timestamp * 1_000 + if self.subsecond() { self.head_millis } else { 0 }
    }

    /// The block's time as execution reads it: its timestamp in seconds, and the millisecond part
    /// the `BaseTime` predeploy holds (see [`build`]).
    const fn block_ms(&self) -> u64 {
        (self.timestamp + self.dt) * 1_000 + if self.subsecond() { self.block_millis } else { 0 }
    }

    /// The block strictly after the head, once the upgrade is final: in the head's second only
    /// with subsecond blocks, at a later millisecond part, and a second later otherwise.
    const fn settle(mut self) -> Self {
        if self.dt == 0 && !(self.subsecond() && self.head_millis < self.block_millis) {
            if self.subsecond() && self.head_millis < 999 {
                self.block_millis =
                    self.head_millis + 1 + self.block_millis % (999 - self.head_millis);
            } else {
                self.dt = 1;
            }
        }
        self
    }

    fn head(&self, world: &World) -> Head {
        // As execution reads them, from the L1 info predeploy.
        let info = L1BlockInfo::try_fetch(
            &mut world.database(),
            U256::from(self.number),
            BaseSpecId::new(self.upgrade),
        )
        .unwrap();
        let id = BlockNumHash { number: self.number, hash: B256::with_last_byte(1) };
        Head::from_l1_info(id, self.head_ms(), self.gas_limit, self.upgrade, &info).unwrap()
    }
}

/// A transaction: its kind, its fields as choices the build resolves against the state, and
/// its predicates.
#[derive(Debug, Clone)]
struct TxSpec {
    /// Legacy, EIP-2930, EIP-1559, EIP-7702 or Base.
    kind: u8,
    sender: usize,
    /// Account nonce, one below, one above, or `u64::MAX`.
    nonce: u8,
    gas: u64,
    max_fee_per_gas: u8,
    max_priority_fee_per_gas: u8,
    /// The chain id: ours, none (legacy only), or another.
    chain: u8,
    create: bool,
    input: u8,
    value: U256,
    access_list: bool,
    /// Authorizations: signer (or a key outside the state), chain id choice, nonce offset,
    /// whether the signature is corrupted.
    authorizations: Vec<(usize, u8, u8, bool)>,
    corrupt: bool,
    base: BaseSpec,
    predicates: Vec<(u8, u8)>,
}

/// The fields of a Base transaction.
#[derive(Debug, Clone)]
struct BaseSpec {
    /// Key 0, channel 1, channel 2, or nonceless.
    key: u8,
    payer: Option<usize>,
    payer_corrupt: bool,
    /// Nothing, a coinbase tip, or a call with value.
    phase0: u8,
    coinbase_tip: U256,
    second_phase: bool,
    delegate: bool,
    valid_after: u8,
    valid_before: u8,
    /// Whether the nonce manager holds its one-time id.
    seen: bool,
}

fn base_spec() -> impl Strategy<Value = BaseSpec> {
    (
        0u8..4,
        prop::option::of(0..SIGNERS),
        prop::bool::weighted(0.1),
        0u8..3,
        prop_oneof![Just(U256::from(1)), Just(U256::from(10u64.pow(15))), Just(U256::MAX)],
        any::<bool>(),
        prop::bool::weighted(0.2),
        0u8..5,
        0u8..9,
        prop::bool::weighted(0.2),
    )
        .prop_map(
            |(
                key,
                payer,
                payer_corrupt,
                phase0,
                coinbase_tip,
                second_phase,
                delegate,
                valid_after,
                valid_before,
                seen,
            )| BaseSpec {
                key,
                payer,
                payer_corrupt,
                phase0,
                coinbase_tip,
                second_phase,
                delegate,
                valid_after,
                valid_before,
                seen,
            },
        )
}

fn tx_spec() -> impl Strategy<Value = TxSpec> {
    let gas = prop_oneof![
        Just(0u64),
        Just(20_999u64),
        Just(21_000u64),
        Just(25_000u64),
        Just(53_000u64),
        Just(100_000u64),
        Just(1_000_000u64),
        Just(3_000_000u64),
        Just(16_777_216u64),
        Just(16_777_217u64),
        Just(40_000_000u64),
    ];
    let value = prop_oneof![
        Just(U256::ZERO),
        Just(U256::from(1)),
        Just(U256::from(10u64.pow(18))),
        Just(U256::MAX),
    ];
    (
        (
            prop_oneof![4 => 0u8..4, 2 => Just(4u8)],
            0..SIGNERS,
            prop_oneof![6 => Just(0u8), 3 => 1u8..4],
            gas,
        ),
        (0u8..7, 0u8..4, prop_oneof![8 => Just(0u8), 1 => Just(1u8), 1 => Just(2u8)]),
        (prop::bool::weighted(0.25), 0u8..6, value, prop::bool::weighted(0.2)),
        prop::collection::vec((0..SIGNERS + 1, 0u8..3, 0u8..3, prop::bool::weighted(0.2)), 0..=2),
        prop::bool::weighted(0.05),
        base_spec(),
        prop::collection::vec((0u8..3, 0u8..4), 0..=2),
    )
        .prop_map(
            |(
                (kind, sender, nonce, gas),
                (max_fee_per_gas, max_priority_fee_per_gas, chain),
                (create, input, value, access_list),
                authorizations,
                corrupt,
                base,
                predicates,
            )| TxSpec {
                kind,
                sender,
                nonce,
                gas,
                max_fee_per_gas,
                max_priority_fee_per_gas,
                chain,
                create,
                input,
                value,
                access_list,
                authorizations,
                corrupt,
                base,
                predicates,
            },
        )
}

/// A whole case: the state, the head and block, and the transaction.
#[derive(Debug, Clone)]
struct Case {
    accounts: [AccountSpec; SIGNERS],
    l1: L1Spec,
    head: HeadSpec,
    tx: TxSpec,
}

fn case() -> BoxedStrategy<Case> {
    (
        [account_spec(), account_spec(), account_spec()],
        l1_spec(),
        head_spec(),
        tx_spec(),
        prop::bool::weighted(0.7),
        0u8..18,
    )
        .prop_map(|(accounts, l1, head, tx, valid, perturb)| {
            let case = Case { accounts, l1, head, tx };
            let mut case = if valid { case.valid(perturb) } else { case };
            case.head = case.head.settle();
            case
        })
        .boxed()
}

impl Case {
    /// The case with every choice a check or the readiness rule would refuse turned into one
    /// both accept, then at most one choice moved to just past a rule (`perturb`), so that most
    /// such cases reach the EVM or the rule's edge. The values stay random: the max fee and max priority fee,
    /// the gas above what the input needs, the window inside the block's time, the sender's
    /// code, the large balances, the authorizations.
    fn valid(mut self, perturb: u8) -> Self {
        let tx = &mut self.tx;
        for account in [Some(tx.sender), tx.base.payer].into_iter().flatten() {
            let account = &mut self.accounts[account];
            account.nonce %= 3;
            account.balance = U256::from(10u128.pow(24)) << (account.nonce as usize * 8);
        }
        tx.nonce = 0;
        tx.chain = if tx.kind == 0 { tx.chain % 2 } else { 0 };
        tx.corrupt = false;
        tx.base.payer_corrupt = false;
        tx.max_fee_per_gas = 2 + tx.max_fee_per_gas % 4;
        tx.max_priority_fee_per_gas %= 3;
        tx.gas = tx.gas.clamp(100_000, 16_000_000).max(if tx.input >= 2 { 3_000_000 } else { 0 });
        if tx.kind == 3 && tx.authorizations.is_empty() {
            tx.authorizations.push((tx.sender, 0, 0, false));
        }
        if !tx.predicates.is_empty() {
            tx.predicates.push((0, 3));
        }
        if tx.kind == 4 {
            self.head.upgrade = BaseUpgrade::Everest;
            let base = &mut tx.base;
            base.valid_after %= 3;
            base.valid_before = if base.key == 3 {
                [1, 2, 4, 7][usize::from(base.valid_before) % 4]
            } else {
                [0, 1, 2, 7][usize::from(base.valid_before) % 4]
            };
            base.delegate &= base.key == 0;
        }
        match perturb {
            0 => tx.chain = 2,
            1 => tx.nonce = 1,
            2 => tx.nonce = 2,
            3 => {
                tx.gas = [20_999, 21_000, 25_000, 53_000][usize::from(tx.input) % 4];
                tx.input %= 2;
            }
            4 => {
                self.accounts[tx.sender].code = 2;
                if tx.kind == 4 {
                    tx.base.key = 0;
                    tx.base.delegate = true;
                }
            }
            5 => tx.max_priority_fee_per_gas = 3,
            6 => tx.corrupt = true,
            7 => tx.max_fee_per_gas = 1,
            // Just before the window opens, with its end well after the block.
            8 => {
                tx.base.valid_after = 3;
                tx.base.valid_before = 7;
            }
            9 => {
                for authorization in &mut tx.authorizations {
                    authorization.1 = 2;
                    authorization.3 = true;
                }
            }
            10 => tx.base.payer_corrupt = true,
            11 => tx.authorizations.clear(),
            12 => {
                tx.gas = 16_777_217;
                self.head.gas_limit = 200_000_000;
            }
            13 => {
                self.l1.da_scalar = u16::MAX;
                self.head.upgrade = self.head.upgrade.max(BaseUpgrade::Jovian);
                tx.input = 5;
            }
            14 => {
                tx.base.key = 3;
                tx.base.valid_before = 8;
            }
            // Just after the window closed, with its start at least a second before the block.
            15 => {
                tx.base.valid_after %= 2;
                tx.base.valid_before = 3;
            }
            _ => {}
        }
        self
    }
}

/// A transaction built from a case, with the state it runs on.
#[derive(Debug, Clone)]
struct Built {
    world: World,
    submission: Submission,
    tx: BasePooledTransaction,
}

fn channel_slot(sender: Address, key: u8) -> Option<StorageSlot> {
    NonceManagerSlots::nonce_slot(sender, U256::from(key))
        .map(|slot| StorageSlot { address: NonceManagerSlots::ADDRESS, slot })
}

fn sign_ethereum<T: SignableTransaction<alloy_primitives::Signature>>(
    tx: T,
    sender: usize,
    corrupt: bool,
) -> Signed<T> {
    let mut signature = signer(sender).sign_hash_sync(&tx.signature_hash()).unwrap();
    // A zero `r` recovers no signer, where a flipped bit would most often recover another one.
    if corrupt {
        signature = alloy_primitives::Signature::new(U256::ZERO, signature.s(), signature.v());
    }
    tx.into_signed(signature)
}

/// A raw `r || s || v` secp256k1 signature over `hash`, as Base transactions carry it.
fn k1(index: usize, hash: B256, corrupt: bool) -> Vec<u8> {
    let mut bytes = signer(index).sign_hash_sync(&hash).unwrap().as_bytes().to_vec();
    if corrupt {
        bytes[5] ^= 1;
    }
    bytes
}

/// The state of `accounts` and `l1`, with the system accounts.
fn world(accounts: &[AccountSpec; SIGNERS], l1: &L1Spec) -> World {
    let mut world = World::default();
    // The system accounts whose storage the check and the EVM read hold code, as on chain.
    for system in [Predeploys::L1_BLOCK_INFO, NonceManagerSlots::ADDRESS, Predeploys::BASE_TIME] {
        let account = world.account_mut(system);
        account.nonce = 1;
        account.code = Bytes::from_static(&[0x00]);
    }
    // The `BaseTime` predeploy, installed since subsecond blocks, with a millisecond part of zero
    // until the block's own is written (see `build`).
    let implementation = U256::from_be_slice(BaseTime::IMPLEMENTATION_ADDRESS.as_slice());
    world.storage.insert((Predeploys::BASE_TIME, BaseTime::IMPLEMENTATION_SLOT), implementation);
    for (index, spec) in accounts.iter().enumerate() {
        let sender = address(index);
        let account = world.account_mut(sender);
        account.balance = spec.balance;
        account.nonce = spec.nonce;
        account.code = match spec.code {
            0 => Bytes::new(),
            1 => delegation(RECIPIENT),
            _ => Bytes::from_static(&PLAIN_CODE),
        };
        for (key, word) in [1u8, 2].into_iter().zip(spec.channels) {
            let slot = channel_slot(sender, key).unwrap();
            world.storage.insert((slot.address, slot.slot), word);
        }
    }
    l1.write(&mut world);
    world
}

fn build(case: &Case) -> Built {
    let mut world = world(&case.accounts, &case.l1);
    let spec = &case.tx;
    let head = &case.head;
    // Since subsecond blocks, the block's metadata deposit writes the millisecond part of its
    // time to `BaseTime` before any pool transaction, and execution reads a Base transaction's
    // window against it. The test runs no deposit, so the state holds it already.
    if head.subsecond() {
        world.storage.insert(
            (Predeploys::BASE_TIME, BaseTime::TIMESTAMP_MILLIS_PART_SLOT),
            U256::from(head.block_millis),
        );
    }
    let sender = address(spec.sender);
    let account_nonce = world.accounts[&sender].nonce;
    let nonce_of = |next: u64| match spec.nonce {
        0 => next,
        1 => next.saturating_sub(1),
        2 => next.saturating_add(1),
        _ => u64::MAX,
    };
    let max_fee_per_gas = match spec.max_fee_per_gas {
        0 => 0,
        1 => u128::from(head.base_fee_per_gas.saturating_sub(1)),
        2 => u128::from(head.base_fee_per_gas),
        3 => u128::from(head.base_fee_per_gas) + 1,
        4 => 1_000_000_000,
        5 => 1_000_000_000_000,
        _ => u128::MAX,
    };
    let max_priority_fee_per_gas = match spec.max_priority_fee_per_gas {
        0 => 0,
        1 => max_fee_per_gas.min(1),
        2 => max_fee_per_gas,
        _ => max_fee_per_gas.saturating_add(1),
    };
    let chain_id = match spec.chain {
        0 => Some(CHAIN_ID),
        1 => None,
        _ => Some(CHAIN_ID + 1),
    };
    let input: Bytes = match spec.input {
        0 => Bytes::new(),
        1 => Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
        2 => (0..1_000u32).map(|i| (i % 3) as u8).collect(),
        3 => vec![0x5b; 49_152].into(),
        4 => vec![0x5b; 49_153].into(),
        // Incompressible: its estimated compressed size is about its length.
        _ => (0..64u8).flat_map(|i| keccak256([i]).0).collect(),
    };
    let to = if spec.create { TxKind::Create } else { TxKind::Call(RECIPIENT) };
    let access_list = if spec.access_list {
        AccessList(vec![AccessListItem { address: RECIPIENT, storage_keys: vec![B256::ZERO] }])
    } else {
        AccessList::default()
    };

    let tx = match spec.kind {
        0 => BasePooledTransaction::Legacy(sign_ethereum(
            TxLegacy {
                chain_id,
                nonce: nonce_of(account_nonce),
                gas_price: max_fee_per_gas,
                gas_limit: spec.gas,
                to,
                value: spec.value,
                input,
            },
            spec.sender,
            spec.corrupt,
        )),
        1 => BasePooledTransaction::Eip2930(sign_ethereum(
            TxEip2930 {
                chain_id: chain_id.unwrap_or(CHAIN_ID),
                nonce: nonce_of(account_nonce),
                gas_price: max_fee_per_gas,
                gas_limit: spec.gas,
                to,
                value: spec.value,
                access_list,
                input,
            },
            spec.sender,
            spec.corrupt,
        )),
        2 => BasePooledTransaction::Eip1559(sign_ethereum(
            TxEip1559 {
                chain_id: chain_id.unwrap_or(CHAIN_ID),
                nonce: nonce_of(account_nonce),
                gas_limit: spec.gas,
                max_fee_per_gas,
                max_priority_fee_per_gas,
                to,
                value: spec.value,
                access_list,
                input,
            },
            spec.sender,
            spec.corrupt,
        )),
        3 => {
            let authorization_list = spec
                .authorizations
                .iter()
                .map(|&(authority, chain, offset, corrupt)| {
                    let authority_nonce = if authority < SIGNERS {
                        world.accounts[&address(authority)].nonce
                    } else {
                        0
                    };
                    let authorization = Authorization {
                        chain_id: match chain {
                            0 => U256::from(CHAIN_ID),
                            1 => U256::ZERO,
                            _ => U256::from(CHAIN_ID + 1),
                        },
                        address: RECIPIENT,
                        nonce: authority_nonce.wrapping_add(u64::from(offset)),
                    };
                    let key = if authority < SIGNERS {
                        signer(authority)
                    } else {
                        PrivateKeySigner::from_bytes(&B256::repeat_byte(0x77)).unwrap()
                    };
                    let mut signature =
                        key.sign_hash_sync(&authorization.signature_hash()).unwrap();
                    if corrupt {
                        signature = alloy_primitives::Signature::new(
                            signature.r(),
                            signature.s() ^ U256::from(1),
                            signature.v(),
                        );
                    }
                    authorization.into_signed(signature)
                })
                .collect();
            BasePooledTransaction::Eip7702(sign_ethereum(
                TxEip7702 {
                    chain_id: chain_id.unwrap_or(CHAIN_ID),
                    nonce: nonce_of(account_nonce),
                    gas_limit: spec.gas,
                    max_fee_per_gas,
                    max_priority_fee_per_gas,
                    to: RECIPIENT,
                    value: spec.value,
                    access_list,
                    authorization_list,
                    input,
                },
                spec.sender,
                spec.corrupt,
            ))
        }
        _ => {
            let base = &spec.base;
            let (nonce_key, next) = match base.key {
                0 => (U256::ZERO, account_nonce),
                3 => (TxBaseConstants::NONCE_KEY_MAX, 0),
                key => {
                    let slot = channel_slot(sender, key).unwrap();
                    (U256::from(key), world.slot(slot.address, slot.slot).saturating_to())
                }
            };
            let nonce_sequence = if base.key == 3 { 0 } else { nonce_of(next) };
            let block_ms = head.block_ms();
            let valid_after = match base.valid_after {
                0 => 0,
                1 => block_ms - 1_000,
                2 => block_ms,
                3 => block_ms + 1,
                _ => head.timestamp + head.dt,
            };
            let valid_before = match base.valid_before {
                0 => 0,
                1 => block_ms,
                2 => block_ms + 1,
                3 => block_ms - 1,
                4 => head.head_ms() + TxBaseConstants::NONCE_FREE_MAX_EXPIRY_WINDOW,
                5 => head.head_ms() + TxBaseConstants::NONCE_FREE_MAX_EXPIRY_WINDOW + 1,
                6 => head.timestamp + head.dt + 1,
                7 => block_ms + 5_000,
                // Past the nonce manager's own window, 30 seconds from the block, which the
                // check's 20 seconds from the head leave headroom under.
                _ => block_ms + 30_001,
            };
            let mut phases = Vec::new();
            match base.phase0 {
                0 => {}
                1 => phases.push(vec![Call {
                    to: Predeploys::SEQUENCER_FEE_VAULT,
                    value: base.coinbase_tip,
                    data: Bytes::new(),
                }]),
                _ => phases.push(vec![Call {
                    to: RECIPIENT,
                    value: spec.value,
                    data: input.clone(),
                }]),
            }
            if base.second_phase {
                phases.push(vec![Call { to: RECIPIENT, value: U256::ZERO, data: input }]);
            }
            let payer = base.payer.map(address);
            let tx = TxBase {
                chain_id: chain_id.unwrap_or(CHAIN_ID),
                sender: None,
                nonce_key,
                nonce_sequence,
                valid_after,
                valid_before,
                max_priority_fee_per_gas,
                max_fee_per_gas,
                gas_limit: spec.gas,
                account_changes: if base.delegate {
                    vec![AccountChange::Delegation(Delegation { target: RECIPIENT })]
                } else {
                    Vec::new()
                },
                calls: phases,
                metadata: Bytes::new(),
                payer,
            };
            let sender_auth = k1(spec.sender, tx.sender_signature_hash(), spec.corrupt);
            let payer_auth = base.payer.map_or_else(Vec::new, |index| {
                let signature = k1(index, tx.payer_signature_hash(sender), base.payer_corrupt);
                [TxBaseConstants::K1_AUTHENTICATOR.as_slice(), &signature].concat()
            });
            if base.key == 3 && base.seen {
                // The nonce manager records a one-time id with the window's end, which the id
                // commits to.
                let id = tx.replay_id(sender);
                let slot = NonceManagerSlots::expiring_nonce_seen_slot(id);
                world
                    .storage
                    .insert((NonceManagerSlots::ADDRESS, slot), U256::from(tx.valid_before_ms()));
            }
            BasePooledTransaction::Base(TxBaseSigned::new(
                tx,
                sender_auth.into(),
                payer_auth.into(),
            ))
        }
    };

    let predicates = spec
        .predicates
        .iter()
        .map(|&(subject, choice)| match subject {
            0 => SubmittedPredicate::BlockNumber {
                op: Op::Le,
                value: U256::from(head.number + 1 + u64::from(choice)),
            },
            1 => SubmittedPredicate::Balance {
                address: sender,
                op: Op::Ge,
                value: U256::from(u64::from(choice) * 1_000_000),
            },
            _ => SubmittedPredicate::Storage {
                address: Predeploys::L1_BLOCK_INFO,
                slot: L1BlockInfo::L1_BASE_FEE_SLOT,
                mask: U256::MAX,
                op: Op::Ne,
                value: U256::from(choice),
            },
        })
        .collect();
    let raw: Bytes = tx.encoded_2718().into();
    let submission =
        Submission { raw, sender: None, validity: Validity { predicates, signature: None } };
    Built { world, submission, tx }
}

/// Whether a predicate holds in the block after the head.
fn predicate_holds(predicate: &SubmittedPredicate, world: &World, number: u64) -> bool {
    let compare = |left: U256, op: Op, right: U256| match op {
        Op::Lt => left < right,
        Op::Le => left <= right,
        Op::Eq => left == right,
        Op::Ne => left != right,
        Op::Gt => left > right,
        Op::Ge => left >= right,
    };
    match *predicate {
        SubmittedPredicate::BlockNumber { op, value } => compare(U256::from(number), op, value),
        SubmittedPredicate::Balance { address, op, value } => {
            compare(world.account(address).unwrap().balance, op, value)
        }
        SubmittedPredicate::Storage { address, slot, mask, op, value } => {
            compare(world.slot(address, slot) & mask, op, value)
        }
        _ => unreachable!("the cases carry no other predicate"),
    }
}

/// What the EVM did with a transaction in the block after the head: included it with a result
/// that succeeded, reverted or halted, or rejected it with an error.
type Executed = Result<String, EvmRejection>;

/// An EVM rejection: its error, and the rule it is for when [`EvmRule`] names it.
#[derive(Debug)]
struct EvmRejection {
    rule: Option<EvmRule>,
    error: String,
}

/// An EVM rule corresponding to a persistent refusal by the check, or a rule that Base execution
/// evaluates first (the protocol window, one-time id, nonce channel or account nonce).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvmRule {
    ChainId,
    NonceTooLow,
    IntrinsicGas,
    InitCode,
    TxGasCap,
    SenderHasCode,
    EmptyAuthorizationList,
    DelegationOverCode,
    Window,
    Replayed,
    NonceUnreadable,
    NonceAhead,
}

impl EvmRule {
    /// The order revm validates an Ethereum transaction in: the environment (chain id, the
    /// per-transaction gas cap, the init code size, an empty authorization list), the intrinsic
    /// gas, then the state (the sender's code, then its nonce).
    const ETHEREUM_ORDER: [Self; 7] = [
        Self::ChainId,
        Self::TxGasCap,
        Self::InitCode,
        Self::EmptyAuthorizationList,
        Self::IntrinsicGas,
        Self::SenderHasCode,
        Self::NonceTooLow,
    ];

    /// The order Base execution validates a Base transaction in: the chain id, the window, the
    /// nonce (the nonce manager's read, then the sequence or the one-time id), the delegation,
    /// the intrinsic gas, then the per-transaction gas cap.
    const BASE_ORDER: [Self; 9] = [
        Self::ChainId,
        Self::Window,
        Self::NonceUnreadable,
        Self::NonceTooLow,
        Self::NonceAhead,
        Self::Replayed,
        Self::DelegationOverCode,
        Self::IntrinsicGas,
        Self::TxGasCap,
    ];

    /// The EVM rule a persistent refusal of the check is for, if the EVM has one.
    const fn of_check(error: &CheckRefusal) -> Option<Self> {
        Some(match error {
            CheckRefusal::ChainId => Self::ChainId,
            CheckRefusal::NonceTooLow { .. } => Self::NonceTooLow,
            CheckRefusal::IntrinsicGasTooLow => Self::IntrinsicGas,
            CheckRefusal::InitCodeTooLarge => Self::InitCode,
            CheckRefusal::GasAboveTxCap { .. } => Self::TxGasCap,
            CheckRefusal::SenderHasCode => Self::SenderHasCode,
            CheckRefusal::EmptyAuthorizationList => Self::EmptyAuthorizationList,
            CheckRefusal::DelegationOverCode => Self::DelegationOverCode,
            _ => return None,
        })
    }

    /// Whether the EVM rejection `self` agrees with the check's `expected` rule: the same
    /// rule, or one the EVM validates first, so that it never reaches `expected`.
    fn agrees_with(self, expected: Self, base: bool) -> bool {
        let order: &[Self] = if base { &Self::BASE_ORDER } else { &Self::ETHEREUM_ORDER };
        let rank = |rule| order.iter().position(|r| *r == rule);
        self == expected || matches!((rank(self), rank(expected)), (Some(a), Some(b)) if a < b)
    }

    /// The rule an executor validation error is for, if [`EvmRule`] names it.
    fn of(error: &BlockValidationError) -> Option<Self> {
        let BlockValidationError::InvalidTx { error, .. } = error else { return None };
        if let Some(invalid) = error.as_invalid_tx_err() {
            return match invalid {
                InvalidTransaction::InvalidChainId => Some(Self::ChainId),
                InvalidTransaction::NonceTooLow { .. } => Some(Self::NonceTooLow),
                InvalidTransaction::CallGasCostMoreThanGasLimit { .. }
                | InvalidTransaction::GasFloorMoreThanGasLimit { .. } => Some(Self::IntrinsicGas),
                InvalidTransaction::CreateInitCodeSizeLimit => Some(Self::InitCode),
                InvalidTransaction::TxGasLimitGreaterThanCap { .. } => Some(Self::TxGasCap),
                InvalidTransaction::RejectCallerWithCode => Some(Self::SenderHasCode),
                InvalidTransaction::EmptyAuthorizationList => Some(Self::EmptyAuthorizationList),
                _ => None,
            };
        }
        let error = (&**error as &dyn core::any::Any).downcast_ref::<BaseTransactionError>()?;
        let BaseTransactionError::TxBase(reason) = error else { return None };
        let reason = reason.as_str();
        if reason == "chain id mismatch" {
            Some(Self::ChainId)
        } else if reason.starts_with("nonce sequence") && reason.contains("is below") {
            Some(Self::NonceTooLow)
        } else if reason.starts_with("nonce sequence") && reason.contains("is ahead") {
            Some(Self::NonceAhead)
        } else if reason.contains("below intrinsic gas") || reason.contains("calldata floor") {
            Some(Self::IntrinsicGas)
        } else if reason.contains("per-transaction cap") {
            Some(Self::TxGasCap)
        } else if reason.starts_with("delegation cannot replace non-delegation code") {
            Some(Self::DelegationOverCode)
        } else if reason == "transaction is not yet valid"
            || reason == "transaction validity window has expired"
        {
            Some(Self::Window)
        } else if reason == "nonce-free replay hash already recorded" {
            Some(Self::Replayed)
        } else if reason.starts_with("nonce-manager read failed") {
            Some(Self::NonceUnreadable)
        } else {
            None
        }
    }
}

fn spec_of(upgrade: BaseUpgrade) -> ChainUpgrades {
    let last = BaseUpgrade::EXECUTION_VARIANTS.iter().position(|u| *u == upgrade).unwrap();
    ChainUpgrades::new(
        BaseUpgrade::EXECUTION_VARIANTS[..=last]
            .iter()
            .map(|upgrade| (*upgrade, ForkCondition::Timestamp(0))),
    )
}

/// Runs `tx` on the block after the head with the builder's block executor.
fn execute(world: &World, head: &HeadSpec, tx: &BasePooledTransaction, raw: &Bytes) -> Executed {
    let sender = match tx {
        BasePooledTransaction::Base(_) => Address::ZERO,
        BasePooledTransaction::Legacy(signed) => signed.recover_signer().unwrap_or_default(),
        BasePooledTransaction::Eip2930(signed) => signed.recover_signer().unwrap_or_default(),
        BasePooledTransaction::Eip1559(signed) => signed.recover_signer().unwrap_or_default(),
        BasePooledTransaction::Eip7702(signed) => signed.recover_signer().unwrap_or_default(),
    };
    let spec = spec_of(head.upgrade);
    let mut db = world.database();
    let cfg = CfgEnv::new_with_spec(BaseSpecId::new(head.upgrade)).with_chain_id(CHAIN_ID);
    let block = BlockEnv {
        number: U256::from(head.number + 1),
        beneficiary: Address::repeat_byte(0xbe),
        timestamp: U256::from(head.timestamp + head.dt),
        gas_limit: head.gas_limit,
        basefee: head.base_fee_per_gas,
        prevrandao: Some(B256::ZERO),
        ..Default::default()
    };
    let evm = BaseEvmFactory::default().create_evm(&mut db, EvmEnv::new(cfg, block));
    let ctx = BaseBlockExecutionCtx {
        parent_hash: B256::with_last_byte(1),
        parent_beacon_block_root: Some(B256::ZERO),
        extra_data: Bytes::new(),
    };
    let mut executor = BaseBlockExecutor::new(evm, ctx, &spec, AlloyReceiptBuilder::default());
    executor.apply_pre_execution_changes().expect("pre-execution changes apply");
    let envelope: BaseTxEnvelope = tx.clone().into();
    let recovered = Recovered::new_unchecked(envelope, sender);
    match executor.execute_transaction_without_commit(WithEncoded::new(raw.clone(), recovered)) {
        Ok(result) => Ok(format!("{:?}", result.inner.result.result)),
        Err(BlockExecutionError::Validation(error)) => {
            Err(EvmRejection { rule: EvmRule::of(&error), error: format!("{error:?}") })
        }
        // A database or internal fault is no verdict on the transaction: counted as a refusal,
        // it would pass for agreement with a refusal of the check.
        Err(error) => panic!("unexpected non-validation executor error: {error:?}"),
    }
}

/// Whether a checked transaction is Ready in the block after the head.
fn ready(
    built: &Built,
    head: &HeadSpec,
    checked: &base_mempool::Checked<base_mempool_check::PooledTx>,
) -> bool {
    let facts = checked.facts();
    let pooled = checked.tx();
    let world = &built.world;
    let nonce_ok = match facts.replay_slot() {
        ReplaySlot::Nonce(nonce) => nonce == world.account(facts.sender()).unwrap().nonce,
        ReplaySlot::Channel(slot, nonce) => {
            nonce == world.slot(slot.address, slot.slot).saturating_to::<u64>()
        }
        // The check refuses an id the nonce manager holds at the head, and the block comes later.
        ReplaySlot::OneTimeId(_) => true,
    };
    let window = pooled.window();
    let block_ms = head.block_ms();
    nonce_ok
        && facts.fees().max_fee_per_gas >= u128::from(head.base_fee_per_gas)
        && window.first_ms <= block_ms
        && block_ms <= window.last_ms
        && built
            .submission
            .validity
            .predicates
            .iter()
            .all(|predicate| predicate_holds(predicate, world, head.number + 1))
}

/// A block gas limit no case's transaction or DA footprint comes near.
const ROOMY_GAS_LIMIT: u64 = 1 << 36;

/// Which refusals persist for the canonical extensions generated below, at a fixed upgrade
/// and policy. A one-time id needs a separate expiry check.
/// The check itself reports only what broke at the head, not a prediction about later heads.
const fn persists(reason: &CheckRefusal) -> bool {
    !matches!(
        reason,
        CheckRefusal::TypeNotActive
            | CheckRefusal::GasAboveBlockLimit { .. }
            | CheckRefusal::DaFootprint { .. }
            | CheckRefusal::NoncelessWindowTooFar
            | CheckRefusal::Validity(ValidityError::ExpiryTooFar { .. })
            | CheckRefusal::InsufficientFunds { .. }
    )
}

/// A canonical extension of the chain: blocks later, a block gas limit that may grow, nonces and
/// nonce channels that only grow, new balances, delegations set or cleared, and new L1 fees.
#[derive(Debug, Clone)]
struct Extension {
    blocks: u64,
    /// The extension's block gas limit, if above the head's.
    gas_limit: u64,
    nonces: [u64; SIGNERS],
    balances: [U256; SIGNERS],
    delegations: [Option<bool>; SIGNERS],
    channels: [[u64; 2]; SIGNERS],
    l1: L1Spec,
    /// Another state altogether.
    other: ([AccountSpec; SIGNERS], L1Spec),
}

fn extension() -> impl Strategy<Value = Extension> {
    (
        1u64..50,
        prop_oneof![Just(0u64), Just(30_000_000u64), Just(200_000_000u64)],
        [0u64..3, 0u64..3, 0u64..3],
        [balance(), balance(), balance()],
        [
            prop::option::of(any::<bool>()),
            prop::option::of(any::<bool>()),
            prop::option::of(any::<bool>()),
        ],
        [[0u64..3, 0u64..3], [0u64..3, 0u64..3], [0u64..3, 0u64..3]],
        l1_spec(),
        ([account_spec(), account_spec(), account_spec()], l1_spec()),
    )
        .prop_map(|(blocks, gas_limit, nonces, balances, delegations, channels, l1, other)| {
            Extension { blocks, gas_limit, nonces, balances, delegations, channels, l1, other }
        })
}

impl Extension {
    fn apply(&self, world: &World, head: &HeadSpec) -> (World, HeadSpec) {
        let mut world = world.clone();
        for index in 0..SIGNERS {
            let sender = address(index);
            let account = world.account_mut(sender);
            account.nonce = account.nonce.saturating_add(self.nonces[index]);
            account.balance = self.balances[index];
            // Plain code stays: no account that held code before Cancun is destroyed after it. A
            // delegation can be set, moved or cleared.
            if account.code.as_ref() != PLAIN_CODE {
                match self.delegations[index] {
                    Some(true) => account.code = delegation(Address::repeat_byte(0x42)),
                    Some(false) => account.code = Bytes::new(),
                    None => {}
                }
            }
            for (key, delta) in [1u8, 2].into_iter().zip(self.channels[index]) {
                let slot = channel_slot(sender, key).unwrap();
                let word = world.storage.entry((slot.address, slot.slot)).or_default();
                *word = word.saturating_add(U256::from(delta));
            }
        }
        self.l1.write(&mut world);
        let mut later = head.clone();
        later.number += self.blocks;
        later.timestamp += self.blocks * 2;
        later.gas_limit = later.gas_limit.max(self.gas_limit);
        (world, later)
    }
}

/// Soundness on fixed cases reaches the EVM with every kind of transaction, so that a change to
/// the strategies that makes the check refuse a kind, or never leaves it Ready, cannot leave the
/// soundness property without cases of that kind. The cases are the same on every run, so this
/// never flakes.
#[test]
fn soundness_reaches_the_evm_with_every_kind() {
    let reached: [AtomicUsize; 5] = Default::default();
    let mut runner = TestRunner::new(ProptestConfig {
        cases: 256,
        rng_seed: RngSeed::Fixed(6763),
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    if let Err(error) = runner.run(&case(), |case| soundness(&case, &reached)) {
        panic!("{error}");
    }
    for (kind, count) in reached.iter().enumerate() {
        assert!(count.load(Ordering::Relaxed) > 0, "no transaction of kind {kind} reached the EVM");
    }
}

/// Soundness on one case: a transaction the check accepts and that is Ready in the next block is
/// never rejected by the EVM. Counts the case in `reached`, by kind, when it reaches the EVM.
fn soundness(case: &Case, reached: &[AtomicUsize; 5]) -> Result<(), TestCaseError> {
    let built = build(case);
    let head = case.head.head(&built.world);
    let check = Check::new(CheckConfig::new(CHAIN_ID));
    let Ok(checked) = check.check(&head, &built.world, built.submission.clone()) else {
        return Ok(());
    };
    if !ready(&built, &case.head, &checked) {
        return Ok(());
    }
    reached[usize::from(case.tx.kind)].fetch_add(1, Ordering::Relaxed);
    let executed = execute(&built.world, &case.head, &built.tx, &built.submission.raw);
    prop_assert!(
        executed.is_ok(),
        "the check accepted a Ready transaction the EVM rejected: {executed:?}"
    );

    // The funds rule at its edge: each charged account holds exactly what the check charges
    // it, then one wei less.
    let facts = checked.facts();
    let prices = head.prices();
    let mut tight = built.world.clone();
    for (index, charge) in facts.charges().iter().enumerate() {
        tight.account_mut(charge.account).balance = facts.cost(index, &prices);
    }
    let again = check.check(&head, &tight, built.submission.clone());
    prop_assert!(again.is_ok(), "refused at the exact cost: {:?}", again.err());
    let executed = execute(&tight, &case.head, &built.tx, &built.submission.raw);
    prop_assert!(executed.is_ok(), "the EVM rejected at the exact cost: {executed:?}");
    for (index, charge) in facts.charges().iter().enumerate() {
        let cost = facts.cost(index, &prices);
        if cost.is_zero() {
            continue;
        }
        let mut short = tight.clone();
        short.account_mut(charge.account).balance = cost - U256::from(1);
        let again = check.check(&head, &short, built.submission.clone());
        prop_assert!(
            matches!(
                &again,
                Err(CheckError::Refused(CheckRefusal::InsufficientFunds { account, balance, cost: want }))
                    if *account == charge.account && *want == cost && *balance == cost - U256::from(1)
            ),
            "accepted one wei short: {:?}",
            again.map(|_| ())
        );
        // An Ethereum transaction's cost is the EVM's to the wei. A Base transaction's is an
        // upper bound: the EVM prepays gas at the effective gas price, not the max fee, and a
        // coinbase tip the sender cannot pay only reverts the first phase.
        if !matches!(built.tx, BasePooledTransaction::Base(_)) {
            let executed = execute(&short, &case.head, &built.tx, &built.submission.raw);
            prop_assert!(executed.is_err(), "the EVM included one wei short: {executed:?}");
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(config(256))]

    /// Soundness: a transaction the check accepts and that is Ready in the next block is never
    /// rejected by the EVM.
    #[test]
    fn checked_and_ready_transactions_execute(case in case()) {
        soundness(&case, &Default::default())?;
    }

    /// Persistent rules keep the transaction out on canonical extensions, a refusal from the
    /// stateless rules is independent of state, and corresponding EVM rejections agree.
    #[test]
    fn persistent_rules_keep_transactions_out(case in case(), extension in extension()) {
        let built = build(&case);
        let head = case.head.head(&built.world);
        let check = Check::new(CheckConfig::new(CHAIN_ID));
        let shaped = check.shape(&built.submission);
        let result = check.check(&head, &built.world, built.submission.clone());
        if let Err(error) = &shaped {
            prop_assert!(
                matches!(&result, Err(CheckError::Refused(reason)) if reason == error),
                "shape refused {error:?}, check gave {result:?}"
            );
            // On any other state, at the same head.
            let other = world(&extension.other.0, &extension.other.1);
            let again = check.check(&head, &other, built.submission.clone());
            prop_assert!(
                matches!(&again, Err(CheckError::Refused(reason)) if reason == error),
                "shape refused {error:?}, check on another state gave {again:?}"
            );
        }
        let error = match result {
            Err(CheckError::State(error)) => return Err(TestCaseError::fail(format!("state read failed: {error}"))),
            Err(CheckError::Refused(error)) if persists(&error) => error,
            _ => return Ok(()),
        };

        let (world, later) = extension.apply(&built.world, &case.head);
        let later_head = later.head(&world);
        let again = check.check(&later_head, &world, built.submission.clone());
        let expired = matches!(&built.tx, BasePooledTransaction::Base(signed)
            if signed.tx().is_expired_at(later.head_ms()));
        // An earlier persistent rule (e.g. an expired predicate) may now decide it.
        match &again {
            Err(CheckError::Refused(reason)) if persists(reason) => {}
            Ok(_) | Err(CheckError::Refused(_)) if error == CheckRefusal::Replayed && expired => {}
            _ => prop_assert!(false, "{:?} became {:?} on an extension", error, again),
        }

        if let Some(expected) = EvmRule::of_check(&error) {
            // In a block that refuses nothing else: no block gas or DA limit in reach, no base
            // fee, and senders and payers that can pay, so the EVM rejects it for a rule of the
            // transaction alone.
            let mut roomy = case.head;
            roomy.gas_limit = ROOMY_GAS_LIMIT;
            roomy.base_fee_per_gas = 0;
            let mut funded = built.world.clone();
            for index in 0..SIGNERS {
                funded.account_mut(address(index)).balance = U256::from(1u128 << 100);
            }
            let executed = execute(&funded, &roomy, &built.tx, &built.submission.raw);
            let base = matches!(built.tx, BasePooledTransaction::Base(_));
            prop_assert!(
                matches!(&executed, Err(EvmRejection { rule: Some(rule), .. })
                    if rule.agrees_with(expected, base)),
                "the check refused {:?} for good, the EVM {}",
                error,
                match &executed {
                    Ok(result) => format!("included it: {result}"),
                    Err(rejection) => format!("rejected it: {}", rejection.error),
                }
            );
        }
    }
}
