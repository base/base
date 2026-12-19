//! Moving the dormancy index's tip along the canonical chain with the state each step changed.

use alloy_eips::BlockNumHash;
use alloy_primitives::{
    Address, B256, U256,
    map::{AddressMap, U256Map},
};
use revm::database::{BundleAccount, BundleState};

/// The value-carrying change one account made between two states: the fields validity predicates
/// read before and after, and the storage slots that differ.
///
/// The predicate index wakes a dormant transaction only when its blocking predicate can flip
/// between `old` and `new`, so the values must be the ones at the two states being compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountWrite {
    /// The changed account.
    pub address: Address,
    /// Protocol nonce before the change; zero for an absent account.
    pub old_nonce: u64,
    /// Protocol nonce after the change; zero for an absent account.
    pub new_nonce: u64,
    /// Balance before the change; zero for an absent account.
    pub old_balance: U256,
    /// Balance after the change; zero for an absent account.
    pub new_balance: U256,
    /// Whether any storage slot may have changed without being listed, as when the account was
    /// destroyed.
    pub storage_destroyed: bool,
    /// Changed slots as `(slot, old, new)`.
    pub slots: Vec<(U256, U256, U256)>,
}

/// Moves the validity pool's dormancy tip from block `from` to block `to`, with every account
/// change between the two states.
///
/// Built from canonical-chain notifications. Dormant transactions failed their blocking predicate
/// on `from`; after waking each one whose predicate `writes` can flip, the rest still fail on
/// `to`, because nothing they read changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DormancyAdvance {
    /// Hash of the state the dormant transactions were evaluated on.
    pub from: B256,
    /// The block the tip moves to.
    pub to: BlockNumHash,
    /// Every account whose predicate-visible state differs between `from` and `to`.
    pub writes: Vec<AccountWrite>,
}

impl DormancyAdvance {
    /// The advance across a committed chain segment: from the segment's parent to its tip, with
    /// the net changes of its execution outcome.
    pub fn committed(from: B256, to: BlockNumHash, bundle: &BundleState) -> Self {
        let writes = bundle
            .state
            .iter()
            .filter_map(|(address, account)| {
                let (nonce, balance) = Self::fields(account.original_info.as_ref());
                let mut write = Self::empty_write(*address, nonce, balance);
                Self::apply_new(&mut write, account);
                write.slots.extend(
                    account.storage.iter().filter(|(_, slot)| slot.is_changed()).map(
                        |(slot, value)| {
                            (*slot, value.previous_or_original_value, value.present_value)
                        },
                    ),
                );
                Self::is_change(&write).then_some(write)
            })
            .collect();
        Self { from, to, writes }
    }

    /// The advance across a reorg: from the reverted segment's tip `from` to the new tip `to`.
    ///
    /// Both segments' outcomes are relative to their common fork point, so an account's value on
    /// `from` is the reverted segment's present value, or the fork value when only the new
    /// segment touched it, and symmetrically for `to`. A revert without new blocks passes an
    /// empty `new` bundle.
    pub fn reorged(from: B256, to: BlockNumHash, old: &BundleState, new: &BundleState) -> Self {
        let mut merged: AddressMap<AccountWrite> = AddressMap::default();
        // Start from the fork values on both sides, then overwrite each side with the state of
        // the segment that holds it.
        for (address, account) in old.state.iter().chain(new.state.iter()) {
            merged.entry(*address).or_insert_with(|| {
                let (nonce, balance) = Self::fields(account.original_info.as_ref());
                let mut write = Self::empty_write(*address, nonce, balance);
                write.new_nonce = nonce;
                write.new_balance = balance;
                write
            });
        }
        let mut old_slots: AddressMap<U256Map<(U256, U256)>> = AddressMap::default();
        for (address, account) in &old.state {
            let write = merged.get_mut(address).expect("every address was inserted above");
            let (nonce, balance) = Self::present(account);
            write.old_nonce = nonce;
            write.old_balance = balance;
            write.storage_destroyed |= account.was_destroyed();
            let slots = old_slots.entry(*address).or_default();
            for (slot, value) in account.storage.iter().filter(|(_, slot)| slot.is_changed()) {
                // (fork value, value on `from`)
                slots.insert(*slot, (value.previous_or_original_value, value.present_value));
            }
        }
        for (address, account) in &new.state {
            let write = merged.get_mut(address).expect("every address was inserted above");
            Self::apply_new(write, account);
            let slots = old_slots.entry(*address).or_default();
            for (slot, value) in account.storage.iter().filter(|(_, slot)| slot.is_changed()) {
                let on_from =
                    slots.remove(slot).map_or(value.previous_or_original_value, |(_, on)| on);
                write.slots.push((*slot, on_from, value.present_value));
            }
        }
        for (address, slots) in old_slots {
            let write = merged.get_mut(&address).expect("every address was inserted above");
            // Touched only by the reverted segment: back to the fork value on `to`.
            write
                .slots
                .extend(slots.into_iter().map(|(slot, (fork, on_from))| (slot, on_from, fork)));
        }
        let writes = merged.into_values().filter(Self::is_change).collect();
        Self { from, to, writes }
    }

    const fn empty_write(address: Address, nonce: u64, balance: U256) -> AccountWrite {
        AccountWrite {
            address,
            old_nonce: nonce,
            new_nonce: nonce,
            old_balance: balance,
            new_balance: balance,
            storage_destroyed: false,
            slots: Vec::new(),
        }
    }

    fn fields(info: Option<&revm::state::AccountInfo>) -> (u64, U256) {
        info.map_or((0, U256::ZERO), |info| (info.nonce, info.balance))
    }

    fn present(account: &BundleAccount) -> (u64, U256) {
        Self::fields(account.info.as_ref())
    }

    fn apply_new(write: &mut AccountWrite, account: &BundleAccount) {
        let (nonce, balance) = Self::present(account);
        write.new_nonce = nonce;
        write.new_balance = balance;
        write.storage_destroyed |= account.was_destroyed();
    }

    fn is_change(write: &AccountWrite) -> bool {
        write.old_nonce != write.new_nonce
            || write.old_balance != write.new_balance
            || write.storage_destroyed
            || write.slots.iter().any(|(_, old, new)| old != new)
    }
}

#[cfg(test)]
mod tests {
    use revm::{
        database::{AccountStatus, states::StorageSlot},
        state::AccountInfo,
    };

    use super::*;

    const A: Address = Address::repeat_byte(0xa);
    const B: Address = Address::repeat_byte(0xb);

    fn account(
        original: Option<u64>,
        present: Option<u64>,
        slots: &[(u64, u64, u64)],
    ) -> BundleAccount {
        let info =
            |balance: u64| AccountInfo { balance: U256::from(balance), ..Default::default() };
        BundleAccount {
            info: present.map(info),
            original_info: original.map(info),
            storage: slots
                .iter()
                .map(|(slot, old, new)| {
                    (
                        U256::from(*slot),
                        StorageSlot::new_changed(U256::from(*old), U256::from(*new)),
                    )
                })
                .collect(),
            status: AccountStatus::Changed,
        }
    }

    fn bundle(accounts: Vec<(Address, BundleAccount)>) -> BundleState {
        BundleState { state: accounts.into_iter().collect(), ..Default::default() }
    }

    fn by_address(advance: &DormancyAdvance, address: Address) -> &AccountWrite {
        advance.writes.iter().find(|write| write.address == address).expect("write present")
    }

    #[test]
    fn a_commit_compares_the_segment_parent_with_its_tip() {
        let to = BlockNumHash::new(5, B256::repeat_byte(5));
        let advance = DormancyAdvance::committed(
            B256::repeat_byte(4),
            to,
            &bundle(vec![
                (A, account(Some(1), Some(9), &[(7, 0, 3)])),
                (B, account(Some(2), Some(2), &[])),
            ]),
        );
        assert_eq!(advance.from, B256::repeat_byte(4));
        assert_eq!(advance.to, to);
        let write = by_address(&advance, A);
        assert_eq!((write.old_balance, write.new_balance), (U256::from(1), U256::from(9)));
        assert_eq!(write.slots, vec![(U256::from(7), U256::ZERO, U256::from(3))]);
        assert!(advance.writes.iter().all(|write| write.address != B), "unchanged account");
    }

    #[test]
    fn a_reorg_compares_the_old_tip_with_the_new_tip() {
        // Fork values: A balance 1, slot 7 = 0, slot 8 = 4; B balance 2.
        // Old segment: A balance 5, slot 7 = 3, slot 8 = 6. New segment: A slot 7 = 9, B = 8.
        let old = bundle(vec![(A, account(Some(1), Some(5), &[(7, 0, 3), (8, 4, 6)]))]);
        let new = bundle(vec![
            (A, account(Some(1), Some(1), &[(7, 0, 9)])),
            (B, account(Some(2), Some(8), &[])),
        ]);
        let advance = DormancyAdvance::reorged(
            B256::repeat_byte(9),
            BlockNumHash::new(3, B256::repeat_byte(3)),
            &old,
            &new,
        );
        let a = by_address(&advance, A);
        assert_eq!((a.old_balance, a.new_balance), (U256::from(5), U256::from(1)));
        let mut slots = a.slots.clone();
        slots.sort();
        assert_eq!(
            slots,
            vec![
                (U256::from(7), U256::from(3), U256::from(9)),
                (U256::from(8), U256::from(6), U256::from(4))
            ]
        );
        let b = by_address(&advance, B);
        assert_eq!((b.old_balance, b.new_balance), (U256::from(2), U256::from(8)));
    }

    #[test]
    fn a_revert_returns_to_the_fork_values() {
        let old = bundle(vec![(A, account(Some(1), Some(5), &[(7, 0, 3)]))]);
        let advance = DormancyAdvance::reorged(
            B256::repeat_byte(9),
            BlockNumHash::new(2, B256::repeat_byte(2)),
            &old,
            &BundleState::default(),
        );
        let a = by_address(&advance, A);
        assert_eq!((a.old_balance, a.new_balance), (U256::from(5), U256::from(1)));
        assert_eq!(a.slots, vec![(U256::from(7), U256::from(3), U256::ZERO)]);
    }
}
