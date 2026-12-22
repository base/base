//! Canonical-state-driven exact-match mempool invalidation feeder.
//!
//! Reth's stock pool maintenance forwards account nonce and balance updates but
//! drops committed storage diffs. This task feeds complete canonical account
//! deltas into the Base transaction invalidation index.

use alloy_consensus::{BlockHeader, constants::KECCAK_EMPTY, transaction::TxHashRef};
use alloy_eips::BlockNumHash;
use alloy_primitives::{B256, TxHash, U256};
use futures::StreamExt;
use reth_primitives_traits::BlockBody;
use reth_provider::CanonStateNotification;
use revm::database::BundleState;
use tokio_stream::wrappers::{BroadcastStream, errors::BroadcastStreamRecvError};
use tracing::{debug, warn};

use crate::{AccountStateDiff, DormancyAdvance};

/// Commits deeper than this are fed exact mined validity hashes so a deep
/// canonical update cannot become a blind spot for the readmission guard.
const DEEP_COMMIT_BLOCKS: usize = 64;

/// Why every guarded transaction and the validity pool were flushed in one
/// shot. Both paths are fail-safe (the guard cannot prove any admission
/// current), but they differ wildly in frequency, so they carry distinct
/// metric labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidationCause {
    /// A canonical chain reorg. The committed segment omits state changes caused
    /// solely by rolling back the reverted segment, so targeted invalidation is
    /// not possible. Should effectively never happen on Base — a reorg signals
    /// something has gone seriously wrong upstream, so this label is a strong
    /// alerting signal.
    Reorg,
    /// A gap in the canonical-state feed (the broadcast stream lagged and
    /// dropped notifications). Uncommon, but more likely than a [`Self::Reorg`],
    /// and likewise a signal worth alerting on.
    FeedGap,
}

impl InvalidationCause {
    /// Low-cardinality static metric label.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Reorg => "reorg",
            Self::FeedGap => "feed_gap",
        }
    }
}

/// Applies canonical state diffs to a pool's Base transaction invalidation guard.
pub trait StateDiffInvalidation: Clone + Send + Sync + 'static {
    /// Invalidates guarded transactions affected by an executed state diff.
    fn invalidate_from_state_diff(&self, diffs: &[AccountStateDiff], committed_block: u64)
    -> usize;

    /// Invalidates every guarded transaction and the validity pool, attributing
    /// the flush to `cause`.
    fn invalidate_all_tracked(&self, cause: InvalidationCause) -> usize;

    /// Moves the validity pool's dormancy index along the canonical chain.
    fn advance_dormancy(&self, advance: &DormancyAdvance);

    /// Whether a deep commit has any validity hash or guard entry to reconcile.
    fn deep_feed_active(&self) -> bool {
        false
    }

    /// Records the transaction hashes of one block in a deep canonical commit.
    fn record_deep_commit_mined<'a>(
        &self,
        _block_number: u64,
        _block_hash: B256,
        _tx_hashes: impl Iterator<Item = &'a TxHash>,
    ) {
    }

    /// Advances the guard tip after a deep canonical commit.
    fn note_deep_commit_tip(&self, _block_number: u64, _block_hash: B256) {}
}

/// Feeds each canonical block's account and storage diff into the pool.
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
                let removed = pool.invalidate_all_tracked(InvalidationCause::FeedGap);
                warn!(
                    missed = missed,
                    removed = removed,
                    "canonical state stream lagged; invalidated all guarded and validity transactions"
                );
                continue;
            }
            None => break,
        };

        // Moving the tip waits for a seal and takes the validity pool's write lock, so it runs off
        // the runtime's workers; notifications still apply one at a time, in order.
        let (advancing, advance) = (pool.clone(), dormancy_advance(&notification));
        if let Err(error) =
            tokio::task::spawn_blocking(move || advancing.advance_dormancy(&advance)).await
        {
            warn!(error = %error, "dormancy advance task failed");
        }

        if matches!(&notification, CanonStateNotification::Reorg { .. }) {
            // The committed segment omits state changes caused solely by rolling
            // back the reverted segment. Correct targeted handling would need
            // both key sets, so conservatively flush this exceptional path.
            let removed = pool.invalidate_all_tracked(InvalidationCause::Reorg);
            warn!(
                removed = removed,
                "canonical chain reorged; invalidated all guarded and validity transactions"
            );
            continue;
        }

        let committed = notification.committed();
        let committed_tip = committed.tip();
        let committed_block = committed_tip.header().number();
        if committed.len() > DEEP_COMMIT_BLOCKS && pool.deep_feed_active() {
            for (&number, block) in committed.blocks() {
                let tx_hashes =
                    block.body().transactions_iter().map(|transaction| transaction.tx_hash());
                pool.record_deep_commit_mined(number, block.hash(), tx_hashes);
            }
            pool.note_deep_commit_tip(committed_block, committed_tip.hash());
        }
        let diffs = AccountStateDiff::collect(&committed.execution_outcome().bundle);
        if diffs.is_empty() {
            continue;
        }
        let removed = pool.invalidate_from_state_diff(&diffs, committed_block);
        if removed > 0 {
            debug!(
                removed = removed,
                accounts = diffs.len(),
                "invalidated Base transactions from canonical state diff"
            );
        }
    }
}

/// The dormancy tip move `notification` makes: along a committed segment, or from a reverted
/// segment's tip to the new canonical tip.
fn dormancy_advance<N: reth_node_api::NodePrimitives>(
    notification: &CanonStateNotification<N>,
) -> DormancyAdvance {
    match notification {
        CanonStateNotification::Commit { new } => DormancyAdvance::committed(
            new.first().parent_hash(),
            new.tip().num_hash(),
            &new.execution_outcome().bundle,
        ),
        CanonStateNotification::Reorg { old, new } => {
            let to = if new.is_empty() {
                let fork = old.fork_block();
                BlockNumHash::new(fork.number, fork.hash)
            } else {
                new.tip().num_hash()
            };
            let empty = BundleState::default();
            let new_bundle = if new.is_empty() { &empty } else { &new.execution_outcome().bundle };
            DormancyAdvance::reorged(
                old.tip().hash(),
                to,
                &old.execution_outcome().bundle,
                new_bundle,
            )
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

            let changed_slots = account
                .storage
                .iter()
                .filter(|(_, slot)| slot.is_changed())
                .map(|(key, slot)| (B256::from(*key), slot.present_value))
                .collect::<Vec<_>>();

            if balance.is_some() || nonce.is_some() || code_changed || !changed_slots.is_empty() {
                diffs.push(Self { address: *address, balance, nonce, code_changed, changed_slots });
            }
        }
        diffs
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::Address;
    use revm::{
        database::{BundleAccount, states::StorageSlot},
        primitives::HashMap,
        state::AccountInfo,
    };

    use super::*;

    fn info(balance: u64, nonce: u64) -> AccountInfo {
        AccountInfo { balance: U256::from(balance), nonce, ..Default::default() }
    }

    fn account(
        original: Option<AccountInfo>,
        present: Option<AccountInfo>,
        slots: Vec<(U256, StorageSlot)>,
    ) -> BundleAccount {
        let mut account = BundleAccount {
            info: present,
            original_info: original,
            storage: Default::default(),
            status: revm::database::AccountStatus::Changed,
        };
        for (key, slot) in slots {
            account.storage.insert(key, slot);
        }
        account
    }

    fn bundle(entries: Vec<(Address, BundleAccount)>) -> BundleState {
        let mut state = HashMap::default();
        for (address, account) in entries {
            state.insert(address, account);
        }
        BundleState { state, ..Default::default() }
    }

    #[test]
    fn collects_balance_nonce_code_and_changed_slots() {
        let address = Address::repeat_byte(1);
        let mut original = info(100, 1);
        original.code_hash = B256::repeat_byte(2);
        let mut present = info(50, 2);
        present.code_hash = B256::repeat_byte(3);
        let changed =
            StorageSlot { previous_or_original_value: U256::ZERO, present_value: U256::from(1) };
        let unchanged =
            StorageSlot { previous_or_original_value: U256::from(2), present_value: U256::from(2) };
        let bundle = bundle(vec![(
            address,
            account(
                Some(original),
                Some(present),
                vec![(U256::from(4), changed), (U256::from(5), unchanged)],
            ),
        )]);

        let diffs = AccountStateDiff::collect(&bundle);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].balance, Some(U256::from(50)));
        assert_eq!(diffs[0].nonce, Some(2));
        assert!(diffs[0].code_changed);
        assert_eq!(diffs[0].changed_slots, vec![(B256::from(U256::from(4)), U256::from(1))]);
    }

    #[test]
    fn creating_account_without_code_is_not_a_code_change() {
        let address = Address::repeat_byte(1);
        let bundle = bundle(vec![(address, account(None, Some(info(1, 0)), vec![]))]);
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
        let bundle = bundle(vec![(address, account(None, Some(present), vec![]))]);
        let diffs = AccountStateDiff::collect(&bundle);
        assert!(diffs[0].code_changed);
    }

    #[test]
    fn destroying_account_with_code_is_a_code_change() {
        let address = Address::repeat_byte(1);
        let mut original = info(0, 1);
        original.code_hash = B256::repeat_byte(2);
        let bundle = bundle(vec![(address, account(Some(original), None, vec![]))]);
        let diffs = AccountStateDiff::collect(&bundle);
        assert!(diffs[0].code_changed);
    }

    #[test]
    fn self_destruct_sets_balance_to_zero() {
        let address = Address::repeat_byte(1);
        let bundle = bundle(vec![(address, account(Some(info(100, 0)), None, vec![]))]);
        let diffs = AccountStateDiff::collect(&bundle);
        assert_eq!(diffs[0].balance, Some(U256::ZERO));
    }
}
