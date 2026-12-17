//! Feeds canonical balance, nonce and code changes to the validity pool.

use alloy_consensus::constants::KECCAK_EMPTY;
use alloy_primitives::U256;
use evm2::block::bundle_state::BundleState;
use futures::StreamExt;
use reth_provider::CanonStateNotification;
use tokio_stream::wrappers::{BroadcastStream, errors::BroadcastStreamRecvError};
use tracing::{debug, warn};

use crate::AccountStateDiff;

/// Applies canonical state changes to the validity pool.
pub trait StateDiffInvalidation: Clone + Send + Sync + 'static {
    /// Invalidates validity transactions affected by an executed state diff.
    fn invalidate_from_state_diff(&self, diffs: &[AccountStateDiff]) -> usize;

    /// Distrust in-flight balance checks after a reorg or feed gap.
    fn forget_balances(&self);
}

/// Feeds each canonical block's account diff into the pool.
pub async fn maintain_state_diff_invalidation<P, N>(
    pool: P,
    mut events: BroadcastStream<CanonStateNotification<N>>,
) where
    P: StateDiffInvalidation,
    N: reth_node_api::NodePrimitives,
{
    loop {
        let notification = match events.next().await {
            Some(Ok(notification)) => notification,
            Some(Err(BroadcastStreamRecvError::Lagged(missed))) => {
                pool.forget_balances();
                warn!(missed, "canonical state stream lagged; discarded cached balances");
                continue;
            }
            None => break,
        };

        if matches!(&notification, CanonStateNotification::Reorg { .. }) {
            pool.forget_balances();
            warn!("canonical chain reorged; discarded cached balances");
            continue;
        }

        let committed = notification.committed();
        let diffs = AccountStateDiff::collect(&committed.execution_outcome().bundle);
        if diffs.is_empty() {
            continue;
        }
        let removed = pool.invalidate_from_state_diff(&diffs);
        if removed > 0 {
            debug!(
                removed = removed,
                accounts = diffs.len(),
                "invalidated validity transactions from canonical state diff"
            );
        }
    }
}

impl AccountStateDiff {
    /// Collects accounts that changed a watched canonical state surface.
    #[must_use]
    pub fn collect(bundle: &BundleState) -> Vec<Self> {
        let mut diffs = Vec::new();
        for (address, account) in &bundle.state {
            let new_balance = account.info.as_ref().map(|info| info.balance);
            let old_balance = account.original_info.as_ref().map(|info| info.balance);
            let balance = (new_balance != old_balance).then(|| new_balance.unwrap_or(U256::ZERO));

            let new_nonce = account.info.as_ref().map(|info| info.nonce);
            let old_nonce = account.original_info.as_ref().map(|info| info.nonce);
            let nonce = (new_nonce != old_nonce).then(|| new_nonce.unwrap_or_default());

            // A missing account has no code, so creating or destroying an
            // account without code is not a code change.
            let new_code_hash = account.info.as_ref().map_or(KECCAK_EMPTY, |info| info.code_hash);
            let old_code_hash =
                account.original_info.as_ref().map_or(KECCAK_EMPTY, |info| info.code_hash);
            let code_changed = new_code_hash != old_code_hash;

            if balance.is_some() || nonce.is_some() || code_changed {
                diffs.push(Self { address: *address, balance, nonce, code_changed });
            }
        }
        diffs
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, B256};
    use evm2::{AccountInfo, block::bundle_state::BundleAccount};

    use super::*;

    fn info(balance: u64, nonce: u64) -> AccountInfo {
        AccountInfo { balance: U256::from(balance), nonce, ..Default::default() }
    }

    fn account(original: Option<AccountInfo>, present: Option<AccountInfo>) -> BundleAccount {
        BundleAccount {
            info: present,
            original_info: original,
            storage: Default::default(),
            status: evm2::block::bundle_state::AccountStatus::Changed,
        }
    }

    fn bundle(entries: Vec<(Address, BundleAccount)>) -> BundleState {
        let mut state = alloy_primitives::map::AddressMap::default();
        for (address, account) in entries {
            state.insert(address, account);
        }
        BundleState { state, ..Default::default() }
    }

    #[test]
    fn collects_balance_nonce_and_code() {
        let address = Address::repeat_byte(1);
        let mut original = info(100, 1);
        original.code_hash = B256::repeat_byte(2);
        let mut present = info(50, 2);
        present.code_hash = B256::repeat_byte(3);
        let bundle = bundle(vec![(address, account(Some(original), Some(present)))]);

        let diffs = AccountStateDiff::collect(&bundle);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].balance, Some(U256::from(50)));
        assert_eq!(diffs[0].nonce, Some(2));
        assert!(diffs[0].code_changed);
    }

    #[test]
    fn creating_account_without_code_is_not_a_code_change() {
        let address = Address::repeat_byte(1);
        let bundle = bundle(vec![(address, account(None, Some(info(1, 0))))]);
        let diffs = AccountStateDiff::collect(&bundle);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].balance, Some(U256::from(1)));
        assert!(!diffs[0].code_changed);
    }

    #[test]
    fn creating_account_with_code_is_a_code_change() {
        let address = Address::repeat_byte(1);
        let mut present = info(0, 0);
        present.code_hash = B256::repeat_byte(2);
        let bundle = bundle(vec![(address, account(None, Some(present)))]);
        let diffs = AccountStateDiff::collect(&bundle);
        assert!(diffs[0].code_changed);
    }

    #[test]
    fn destroying_account_with_code_is_a_code_change() {
        let address = Address::repeat_byte(1);
        let mut original = info(0, 1);
        original.code_hash = B256::repeat_byte(2);
        let bundle = bundle(vec![(address, account(Some(original), None))]);
        let diffs = AccountStateDiff::collect(&bundle);
        assert!(diffs[0].code_changed);
    }

    #[test]
    fn self_destruct_sets_balance_to_zero() {
        let address = Address::repeat_byte(1);
        let bundle = bundle(vec![(address, account(Some(info(100, 0)), None))]);
        let diffs = AccountStateDiff::collect(&bundle);
        assert_eq!(diffs[0].balance, Some(U256::ZERO));
    }
}
