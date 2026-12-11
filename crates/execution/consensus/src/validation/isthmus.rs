//! Block verification w.r.t. consensus rules new in Isthmus upgrade.

use alloy_consensus::{BlockHeader, EMPTY_ROOT_HASH};
use alloy_primitives::B256;
use base_common_consensus::Predeploys;
use reth_storage_api::{StorageRootProvider, errors::ProviderResult};
use reth_trie_common::HashedStorage;
use revm::database::BundleState;

use crate::BaseConsensusError;

/// Verifies that `withdrawals_root` (i.e. `l2tol1-msg-passer` storage root since Isthmus) field is
/// set in block header.
pub fn ensure_withdrawals_storage_root_is_some<H: BlockHeader>(
    header: H,
) -> Result<(), BaseConsensusError> {
    header.withdrawals_root().ok_or(BaseConsensusError::L2WithdrawalsRootMissing)?;

    Ok(())
}

/// Computes the storage root of predeploy `L2ToL1MessagePasser.sol`.
///
/// Uses state updates from block execution. See also [`withdrawals_root_prehashed`].
///
/// A destroy on the predeploy wipes its storage, so it contributes no slots: an empty update set
/// then means an empty trie rather than the account's existing storage.
pub fn withdrawals_root<DB: StorageRootProvider>(
    state_updates: &BundleState,
    state: DB,
) -> ProviderResult<B256> {
    // if l2 withdrawals transactions were executed there will be storage updates for
    // `L2ToL1MessagePasser.sol` predeploy
    let Some(account) = state_updates.state().get(&Predeploys::L2_TO_L1_MESSAGE_PASSER) else {
        return withdrawals_root_prehashed(HashedStorage::default(), state);
    };

    if !account.was_destroyed() {
        return withdrawals_root_prehashed(
            HashedStorage::from_plain_storage(
                account.storage.iter().map(|(slot, value)| (slot, &value.present_value)),
            ),
            state,
        );
    }

    // After a destroy only the slots re-inserted since it survive. A destroyed account cannot
    // read pre-existing storage, so a present value equal to the pre-destroy value is a
    // re-insertion, not a surviving original.
    let wiped_storage = HashedStorage::from_plain_storage(
        account
            .storage
            .iter()
            .filter(|(_, slot)| slot.is_changed())
            .map(|(slot, value)| (slot, &value.present_value)),
    );

    if wiped_storage.is_empty() {
        // No slot was re-inserted, so the storage trie is empty regardless of what the state
        // provider still reports for the account at this point.
        return Ok(EMPTY_ROOT_HASH);
    }

    withdrawals_root_prehashed(wiped_storage, state)
}

/// Computes the storage root of predeploy `L2ToL1MessagePasser.sol`.
///
/// Uses pre-hashed storage updates of `L2ToL1MessagePasser.sol` predeploy, resulting from
/// execution of L2 withdrawals transactions. If none, takes empty [`HashedStorage::default`].
pub fn withdrawals_root_prehashed<DB: StorageRootProvider>(
    hashed_storage_updates: HashedStorage,
    state: DB,
) -> ProviderResult<B256> {
    state.storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, hashed_storage_updates)
}

/// Verifies block header field `withdrawals_root` against storage root of
/// `L2ToL1MessagePasser.sol` predeploy post block execution.
///
/// Takes pre-hashed storage updates of `L2ToL1MessagePasser.sol` predeploy, resulting from
/// execution of block, if any. Otherwise takes empty [`HashedStorage::default`].
///
/// See <https://specs.base.org/upgrades/isthmus/exec-engine#l2tol1messagepasser-storage-root-in-header>.
pub fn verify_withdrawals_root_prehashed<DB, H>(
    hashed_storage_updates: HashedStorage,
    state: DB,
    header: H,
) -> Result<(), BaseConsensusError>
where
    DB: StorageRootProvider,
    H: BlockHeader,
{
    let header_storage_root =
        header.withdrawals_root().ok_or(BaseConsensusError::L2WithdrawalsRootMissing)?;

    let storage_root = withdrawals_root_prehashed(hashed_storage_updates, state)
        .map_err(BaseConsensusError::L2WithdrawalsRootCalculationFail)?;

    if header_storage_root != storage_root {
        return Err(BaseConsensusError::L2WithdrawalsRootMismatch {
            header: header_storage_root,
            exec_res: storage_root,
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::str::FromStr;

    use alloy_chains::Chain;
    use alloy_consensus::Header;
    use alloy_primitives::{B256, U256, keccak256};
    use base_execution_chainspec::BaseChainSpecBuilder;
    use base_node_core::BaseNode;
    use reth_db_common::init::init_genesis;
    use reth_provider::{
        StateWriter, providers::BlockchainProvider,
        test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_storage_api::StateProviderFactory;
    use reth_trie::{HashedStorage, test_utils::storage_root_prehashed};
    use reth_trie_common::HashedPostState;
    use revm::{
        database::{AccountStatus, BundleAccount},
        state::AccountInfo,
    };

    use super::*;

    #[test]
    fn l2tol1_message_passer_no_withdrawals() {
        let hashed_address = keccak256(Predeploys::L2_TO_L1_MESSAGE_PASSER);

        // create account storage
        let init_storage = HashedStorage::from_iter(
            [
                "50000000000000000000000000000004253371b55351a08cb3267d4d265530b6",
                "512428ed685fff57294d1a9cbb147b18ae5db9cf6ae4b312fa1946ba0561882e",
                "51e6784c736ef8548f856909870b38e49ef7a4e3e77e5e945e0d5e6fcaa3037f",
            ]
            .into_iter()
            .map(|str| (B256::from_str(str).unwrap(), U256::from(1))),
        );
        let mut state = HashedPostState::default();
        state.storages.insert(hashed_address, init_storage.clone());

        // init test db
        // note: must be empty (default) chain spec to ensure storage is empty after init genesis,
        // otherwise can't use `storage_root_prehashed` to determine storage root later
        let provider_factory = create_test_provider_factory_with_node_types::<BaseNode>(Arc::new(
            BaseChainSpecBuilder::default().chain(Chain::dev()).genesis(Default::default()).build(),
        ));
        let _ = init_genesis(&provider_factory).unwrap();

        // write account storage to database
        let provider_rw = provider_factory.provider_rw().unwrap();
        provider_rw.write_hashed_state(&state.clone().into_sorted()).unwrap();
        provider_rw.commit().unwrap();

        // create block header with withdrawals root set to storage root of l2tol1-msg-passer
        let header = Header {
            withdrawals_root: Some(storage_root_prehashed(init_storage.storage)),
            ..Default::default()
        };

        // create state provider factory
        let state_provider_factory = BlockchainProvider::new(provider_factory).unwrap();

        // validate block against existing state by passing empty pre-hashed storage updates
        verify_withdrawals_root_prehashed(
            HashedStorage::default(),
            state_provider_factory.latest().expect("load state"),
            &header,
        )
        .unwrap();
    }

    /// A predeploy destroy leaves no slots behind: the root must come from the update set alone and
    /// must not fall back to the account's pre-existing storage in the state provider.
    #[test]
    fn destroyed_message_passer_reports_empty_storage_root() {
        let empty_state = create_test_provider_factory_with_node_types::<BaseNode>(Arc::new(
            BaseChainSpecBuilder::default().chain(Chain::dev()).genesis(Default::default()).build(),
        ));
        let _ = init_genesis(&empty_state).unwrap();
        let empty_provider = BlockchainProvider::new(empty_state).unwrap();

        // A destroy carries no surviving slots: the account is marked destroyed and its storage
        // map is empty.
        let mut destroyed = BundleState::default();
        destroyed.state.insert(
            Predeploys::L2_TO_L1_MESSAGE_PASSER,
            BundleAccount::new(
                Some(AccountInfo::default()),
                None,
                Default::default(),
                AccountStatus::Destroyed,
            ),
        );

        assert_eq!(destroyed.state().len(), 1, "the predeploy must be present in the update set");
        assert_eq!(
            withdrawals_root(&destroyed, empty_provider.latest().expect("load state")).unwrap(),
            EMPTY_ROOT_HASH
        );

        // The same update set over a provider holding real storage must still report the empty
        // trie, which is the case the pre-wipe code got wrong.
        let hashed_address = keccak256(Predeploys::L2_TO_L1_MESSAGE_PASSER);
        let occupied = HashedStorage::from_iter(
            ["50b5dc1e1a2a4f8e1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f7081"]
                .into_iter()
                .map(|str| (B256::from_str(str).unwrap(), U256::from(1))),
        );
        let mut state = HashedPostState::default();
        state.storages.insert(hashed_address, occupied);

        let provider_factory = create_test_provider_factory_with_node_types::<BaseNode>(Arc::new(
            BaseChainSpecBuilder::default().chain(Chain::dev()).genesis(Default::default()).build(),
        ));
        let _ = init_genesis(&provider_factory).unwrap();
        let provider_rw = provider_factory.provider_rw().unwrap();
        provider_rw.write_hashed_state(&state.into_sorted()).unwrap();
        provider_rw.commit().unwrap();
        let occupied_provider = BlockchainProvider::new(provider_factory).unwrap();

        assert_eq!(
            withdrawals_root(&destroyed, occupied_provider.latest().expect("load state")).unwrap(),
            EMPTY_ROOT_HASH
        );
    }
}
