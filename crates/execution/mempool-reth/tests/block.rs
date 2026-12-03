//! Converting the blocks reth executed: the head from the L1 info transaction, the values a
//! bundle changed, the lanes and one-time ids of Base transactions.

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    Address, B256, Bytes, U256,
    map::{AddressMap, Entry},
};
use base_common_base_tx::NonceManagerSlots;
use base_common_consensus::{BaseTxEnvelope, L1BlockInfoEcotone, TxBaseConstants};
use base_common_genesis::{BaseFeature, BaseUpgrade};
use base_common_l1_fees::L1FeeParams;
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::parse_l1_info;
use base_mempool::{AccountState, Change, CodeHash, LaneId, StorageSlot};
use base_mempool_check::{Head, test_utils::MemoryState};
use base_mempool_reth::{
    RethBlock,
    test_utils::{BundleEntry, TestBlocks},
};
use proptest::prelude::*;
use revm::{
    Database, DatabaseCommit,
    database::{BundleState, InMemoryDB, State, states::bundle_state::BundleRetention},
    state::{Account, AccountInfo, EvmStorageSlot, TransactionId},
};

const GAS_LIMIT: u64 = 30_000_000;

/// The calldata of the L1 info transaction a block of `upgrade` carries, with fee fields from
/// `seed`, and the fee parameters it leaves in the L1 block predeploy's storage: the fields
/// its format does not carry stay zero.
fn l1_info(upgrade: BaseUpgrade, seed: u64) -> (Bytes, L1FeeParams) {
    let jovian = TestBlocks::l1_info(seed);
    let isthmus = jovian.base;
    let fees = L1FeeParams {
        l1_base_fee: U256::from(7 + seed),
        l1_base_fee_scalar: U256::from(17 + seed % 1_000),
        l1_blob_base_fee: Some(U256::from(11 + seed)),
        l1_blob_base_fee_scalar: Some(U256::from(13 + seed % 1_000)),
        ..L1FeeParams::default()
    };
    if upgrade.is_feature_enabled(BaseFeature::DaFootprint) {
        let fees = L1FeeParams {
            operator_fee_scalar: Some(U256::from(19 + seed % 1_000)),
            operator_fee_constant: Some(U256::from(23 + seed)),
            da_footprint_gas_scalar: Some(U256::from(29 + seed % 100)),
            ..fees
        };
        (jovian.encode_calldata(), fees)
    } else if upgrade.is_feature_enabled(BaseFeature::OperatorFee) {
        let fees = L1FeeParams {
            operator_fee_scalar: Some(U256::from(19 + seed % 1_000)),
            operator_fee_constant: Some(U256::from(23 + seed)),
            ..fees
        };
        (isthmus.encode_calldata(), fees)
    } else {
        let ecotone = L1BlockInfoEcotone::new(
            100 + seed,
            1_700_000_000 + seed,
            7 + seed,
            B256::repeat_byte(0x11),
            seed % 5,
            Address::repeat_byte(0x22),
            11 + seed as u128,
            13 + seed as u32 % 1_000,
            17 + seed as u32 % 1_000,
            false,
            U256::ZERO,
        );
        (ecotone.encode_calldata(), fees)
    }
}

/// The head a node builds from a block's L1 info transaction is the head read from the state
/// that transaction left, for every fee format and on many values.
#[test]
fn the_head_from_l1_info_is_the_head_read_from_state() {
    let upgrades = [
        BaseUpgrade::Ecotone,
        BaseUpgrade::Fjord,
        BaseUpgrade::Granite,
        BaseUpgrade::Holocene,
        BaseUpgrade::Isthmus,
        BaseUpgrade::Jovian,
        BaseUpgrade::Denim,
    ];
    let id = BlockNumHash { number: 9, hash: B256::repeat_byte(9) };
    for upgrade in upgrades {
        for seed in 1..50 {
            let (calldata, fees) = l1_info(upgrade, seed);
            let mut state = MemoryState::default();
            state.set_l1_fees(&fees);
            let read = Head::read(&state, id, 1_000, GAS_LIMIT, upgrade).unwrap();
            let info = parse_l1_info(&calldata).unwrap();
            let built = Head::from_l1_info(id, 1_000, GAS_LIMIT, upgrade, &info).unwrap();
            assert_eq!(built, read, "{upgrade:?} {seed}");
        }
    }
}

fn state_of(balance: u64, nonce: u64) -> AccountState {
    AccountState { balance: U256::from(balance), nonce, code_hash: CodeHash::default() }
}

/// `address`, with `before` and `after` as `(balance, nonce)` and `slots` as
/// `(slot, before, after)`.
fn entry(
    address: Address,
    before: (u64, u64),
    after: (u64, u64),
    slots: &[(u64, u64, u64)],
) -> BundleEntry {
    BundleEntry {
        address,
        before: Some(TestBlocks::info(before.0, before.1)),
        after: Some(TestBlocks::info(after.0, after.1)),
        slots: slots
            .iter()
            .map(|&(slot, old, new)| (U256::from(slot), U256::from(old), U256::from(new)))
            .collect(),
    }
}

/// A block whose first transaction is the L1 info deposit, followed by `txs`.
fn block_with(
    txs: Vec<(Address, BaseTxEnvelope)>,
) -> reth_primitives_traits::RecoveredBlock<base_common_consensus::BaseBlock> {
    let deposit = TestBlocks::l1_info_tx(TestBlocks::l1_info(1).encode_calldata());
    let mut all = vec![(Address::ZERO, deposit)];
    all.extend(txs);
    TestBlocks::block(5, B256::repeat_byte(4), 1_000, all)
}

/// The changes are the accounts and slots whose value moved, a created account included; the
/// lanes of Base transactions give the sequences their nonce slots moved, and nonce-free ones
/// the one-time ids they consumed.
#[test]
fn a_bundle_gives_the_values_it_changed() {
    let spec = BaseChainSpec::devnet();
    let alice = Address::repeat_byte(0xa1);
    let (contract, created, idle) =
        (Address::repeat_byte(0xc0), Address::repeat_byte(0xf0), Address::repeat_byte(0x1d));
    let (moved, unmoved) = (U256::from(5), U256::from(7));
    let lane_slot = NonceManagerSlots::nonce_slot(alice, moved).unwrap();
    let code_hash = B256::repeat_byte(0xcc);
    let nonce_manager = BundleEntry {
        slots: vec![(lane_slot, U256::from(3), U256::from(4))],
        ..entry(NonceManagerSlots::ADDRESS, (0, 1), (0, 1), &[])
    };
    let bundle = TestBlocks::bundle([
        entry(alice, (100, 3), (60, 4), &[]),
        entry(idle, (7, 1), (7, 1), &[(1, 9, 9)]),
        BundleEntry {
            before: None,
            after: Some(AccountInfo { code_hash, ..TestBlocks::info(0, 1) }),
            ..entry(created, (0, 0), (0, 0), &[])
        },
        entry(contract, (0, 1), (0, 1), &[(1, 2, 3), (2, 4, 4)]),
        nonce_manager,
    ]);
    let nonce_free = TestBlocks::base_tx(TxBaseConstants::NONCE_KEY_MAX, 0);
    let block = block_with(vec![
        (alice, TestBlocks::transfer(3)),
        (alice, TestBlocks::base_tx(moved, 3)),
        (alice, TestBlocks::base_tx(moved, 4)),
        (alice, TestBlocks::base_tx(unmoved, 0)),
        (alice, nonce_free.clone()),
    ]);

    let converted = RethBlock::convert(&block, &bundle, &spec).unwrap();
    let changes = &converted.block().changes;
    let mut accounts = changes.accounts.clone();
    accounts.sort_by_key(|(address, _)| *address);
    let created_state = AccountState { code_hash: CodeHash::new(code_hash), ..state_of(0, 1) };
    assert_eq!(
        accounts,
        vec![
            (alice, Change { before: state_of(100, 3), after: state_of(60, 4) }),
            (created, Change { before: AccountState::default(), after: created_state }),
        ]
    );
    let mut storage = changes.storage.clone();
    storage.sort_by_key(|(slot, _)| (slot.address, slot.slot));
    let mut expected = vec![
        (
            StorageSlot { address: contract, slot: U256::from(1) },
            Change { before: U256::from(2), after: U256::from(3) },
        ),
        (
            StorageSlot { address: NonceManagerSlots::ADDRESS, slot: lane_slot },
            Change { before: U256::from(3), after: U256::from(4) },
        ),
    ];
    expected.sort_by_key(|(slot, _)| (slot.address, slot.slot));
    assert_eq!(storage, expected);
    assert_eq!(
        changes.sequences,
        vec![(LaneId { sender: alice, key: moved }, Change { before: 3, after: 4 })]
    );
    let BaseTxEnvelope::Base(signed) = &nonce_free else { unreachable!() };
    assert_eq!(converted.block().onces, vec![signed.tx().replay_id(alice)]);
    let hashes: Vec<B256> = block.body().transactions.iter().map(BaseTxEnvelope::tx_hash).collect();
    assert_eq!(converted.block().txs, hashes);
    assert_eq!(converted.block().id, block.num_hash());
    assert_eq!(converted.env().number, 6);
    assert_eq!(converted.env().prices, converted.head().prices());
}

/// Genesis carries no L1 info transaction: it converts, with rollup fees at zero.
#[test]
fn genesis_converts_with_zero_rollup_fees() {
    let genesis = TestBlocks::block(0, B256::ZERO, 0, Vec::new());
    let converted =
        RethBlock::convert(&genesis, &BundleState::default(), &BaseChainSpec::devnet()).unwrap();
    let prices = converted.head().prices();
    assert!(prices.l1.num.is_zero() && prices.operator.num.is_zero());
    assert!(prices.operator_constant.is_zero());
    assert_eq!(converted.env().number, 1);
}

/// Accounts with a balance and a nonce, and contracts with slots; values are small, so writes
/// often put a value back.
const EOAS: u8 = 3;
const CONTRACTS: u8 = 2;
const SLOTS: u64 = 4;

#[derive(Debug, Clone, Copy)]
enum Write {
    Balance(u8, u64),
    Nonce(u8, u64),
    Slot(u8, u64, u64),
}

const fn eoa(index: u8) -> Address {
    Address::repeat_byte(1 + index)
}

const fn contract(index: u8) -> Address {
    Address::repeat_byte(0x10 + index)
}

fn write() -> impl Strategy<Value = Write> {
    prop_oneof![
        (0..EOAS, 0..3u64).prop_map(|(account, value)| Write::Balance(account, value)),
        (0..EOAS, 0..3u64).prop_map(|(account, value)| Write::Nonce(account, value)),
        (0..CONTRACTS, 0..SLOTS, 0..3u64).prop_map(|(c, slot, value)| Write::Slot(c, slot, value)),
    ]
}

/// What the pool tracks of the accounts and slots of the test, keyed by address and slot.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Model {
    accounts: Vec<AccountState>,
    slots: Vec<U256>,
}

impl Model {
    fn account(&mut self, address: Address) -> &mut AccountState {
        let index =
            (0..EOAS).map(eoa).chain((0..CONTRACTS).map(contract)).position(|a| a == address);
        &mut self.accounts[index.expect("an account of the test")]
    }

    fn slot(&mut self, slot: StorageSlot) -> &mut U256 {
        let c = (0..CONTRACTS).position(|c| contract(c) == slot.address).expect("a contract");
        &mut self.slots[c * SLOTS as usize + slot.slot.to::<usize>()]
    }

    fn apply(&mut self, write: Write) {
        match write {
            Write::Balance(a, value) => self.account(eoa(a)).balance = U256::from(value),
            Write::Nonce(a, value) => self.account(eoa(a)).nonce = value,
            Write::Slot(c, slot, value) => {
                *self.slot(StorageSlot { address: contract(c), slot: U256::from(slot) }) =
                    U256::from(value);
            }
        }
    }
}

/// Executes `txs` on the parent `model` through revm's state, as a block does, and returns the
/// block's bundle.
fn execute(model: &Model, txs: &[Vec<Write>]) -> BundleState {
    let mut db = InMemoryDB::default();
    for a in 0..EOAS {
        let account = model.accounts[a as usize];
        db.insert_account_info(
            eoa(a),
            AccountInfo {
                balance: account.balance,
                nonce: account.nonce,
                ..AccountInfo::default()
            },
        );
    }
    for c in 0..CONTRACTS {
        db.insert_account_info(contract(c), TestBlocks::info(0, 1));
        for slot in 0..SLOTS {
            let value = model.slots[c as usize * SLOTS as usize + slot as usize];
            db.insert_account_storage(contract(c), U256::from(slot), value).unwrap();
        }
    }
    let mut state = State::builder().with_database(db).with_bundle_update().build();
    for tx in txs {
        let mut touched = AddressMap::<Account>::default();
        for &write in tx {
            let address = match write {
                Write::Balance(a, _) | Write::Nonce(a, _) => eoa(a),
                Write::Slot(c, _, _) => contract(c),
            };
            if let Entry::Vacant(vacant) = touched.entry(address) {
                let mut account = Account::default();
                account.info = state.basic(address).unwrap().unwrap_or_default();
                account.mark_touch();
                vacant.insert(account);
            }
            match write {
                Write::Balance(_, value) => {
                    touched.get_mut(&address).unwrap().info.balance = U256::from(value)
                }
                Write::Nonce(_, value) => touched.get_mut(&address).unwrap().info.nonce = value,
                Write::Slot(_, slot, value) => {
                    let slot = U256::from(slot);
                    let original = state.storage(address, slot).unwrap();
                    let account = touched.get_mut(&address).unwrap();
                    account
                        .storage
                        .entry(slot)
                        .or_insert_with(|| EvmStorageSlot::new(original, TransactionId::ZERO))
                        .present_value = U256::from(value);
                }
            }
        }
        state.commit(touched);
    }
    state.merge_transitions(BundleRetention::Reverts);
    state.take_bundle()
}

proptest! {
    /// The parent's values, with each change's value before checked and its value after
    /// applied, are the child's values: the changes miss nothing and list nothing unchanged,
    /// writes a later transaction of the block puts back included.
    #[test]
    fn the_parent_plus_the_changes_is_the_child(
        balances in prop::collection::vec(0..3u64, EOAS as usize),
        nonces in prop::collection::vec(0..3u64, EOAS as usize),
        values in prop::collection::vec(0..3u64, (CONTRACTS as u64 * SLOTS) as usize),
        txs in prop::collection::vec(prop::collection::vec(write(), 1..5), 1..5),
    ) {
        let mut accounts: Vec<AccountState> =
            balances.iter().zip(&nonces).map(|(&b, &n)| state_of(b, n)).collect();
        accounts.extend((0..CONTRACTS).map(|_| state_of(0, 1)));
        let parent = Model { accounts, slots: values.into_iter().map(U256::from).collect() };
        let mut child = parent.clone();
        txs.iter().flatten().for_each(|&write| child.apply(write));

        let bundle = execute(&parent, &txs);
        let converted = RethBlock::convert(&block_with(Vec::new()), &bundle, &BaseChainSpec::devnet()).unwrap();
        let changes = &converted.block().changes;
        let mut applied = parent;
        for (address, change) in &changes.accounts {
            prop_assert_ne!(change.before, change.after);
            let account = applied.account(*address);
            prop_assert_eq!(*account, change.before);
            *account = change.after;
        }
        for (slot, change) in &changes.storage {
            prop_assert_ne!(change.before, change.after);
            let value = applied.slot(*slot);
            prop_assert_eq!(*value, change.before);
            *value = change.after;
        }
        prop_assert_eq!(applied, child);
    }
}
