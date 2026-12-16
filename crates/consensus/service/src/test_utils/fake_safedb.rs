//! In-memory `SafeDB` fakes for deterministic startup and progression assertions.
//!
//! The fake stores L1→safe-L2 mappings in shared in-memory state and supports pre-population to
//! model restart scenarios.

use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

use alloy_eips::BlockNumHash;
use async_trait::async_trait;
use base_consensus_safedb::{SafeDBError, SafeDBReader, SafeHeadListener, SafeHeadResponse};
use base_protocol::{BlockInfo, L2BlockInfo};
use tokio::sync::Mutex;

#[derive(Clone, Debug, Default)]
struct FakeSafeDBState {
    entries: BTreeMap<u64, SafeHeadResponse>,
}

impl FakeSafeDBState {
    fn record(&mut self, head: &L2BlockInfo, l1_block: BlockNumHash) {
        let key = l1_block.number;
        if key == head.l1_origin.number
            && let Some((_, next)) = self.entries.range((Excluded(key), Unbounded)).next()
            && next.safe_head.number <= head.block_info.number
        {
            return;
        }
        self.entries.insert(key, SafeHeadResponse { l1_block, safe_head: head.block_info.id() });
    }
}

/// Shared handle for querying and pre-populating fake `SafeDB` state.
#[derive(Clone, Debug)]
pub struct FakeSafeDBHandle {
    state: Arc<Mutex<FakeSafeDBState>>,
}

impl FakeSafeDBHandle {
    /// Returns the latest stored safe head, if any.
    pub async fn latest(&self) -> Option<SafeHeadResponse> {
        self.state.lock().await.entries.values().next_back().copied()
    }

    /// Inserts pre-populated responses.
    pub async fn prepopulate(&self, entries: impl IntoIterator<Item = SafeHeadResponse>) {
        self.state.lock().await.entries.extend(entries.into_iter().map(|e| (e.l1_block.number, e)));
    }
}

/// In-memory fake implementing both `SafeHeadListener` and `SafeDBReader`.
#[derive(Clone, Debug)]
pub struct FakeSafeDB {
    state: Arc<Mutex<FakeSafeDBState>>,
}

impl Default for FakeSafeDB {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeSafeDB {
    /// Creates an empty fake `SafeDB`.
    pub fn new() -> Self {
        Self { state: Arc::new(Mutex::new(FakeSafeDBState::default())) }
    }

    /// Creates a fake `SafeDB` with pre-populated entries.
    pub async fn with_entries(entries: impl IntoIterator<Item = SafeHeadResponse>) -> Self {
        let db = Self::new();
        db.handle().prepopulate(entries).await;
        db
    }

    /// Returns a state handle.
    pub fn handle(&self) -> FakeSafeDBHandle {
        FakeSafeDBHandle { state: Arc::clone(&self.state) }
    }
}

#[async_trait]
impl SafeHeadListener for FakeSafeDB {
    async fn safe_head_updated(
        &self,
        safe_head: L2BlockInfo,
        l1_block: BlockInfo,
    ) -> Result<(), SafeDBError> {
        self.state.lock().await.record(&safe_head, l1_block.id());
        Ok(())
    }

    async fn safe_head_reset(&self, reset_safe_head: L2BlockInfo) -> Result<(), SafeDBError> {
        let mut state = self.state.lock().await;
        let reset_l1 = reset_safe_head.l1_origin.number;
        // Like SafeDB, only re-anchor when there is a tail to truncate.
        let Some((&first, _)) = state
            .entries
            .range(reset_l1..)
            .find(|(_, entry)| entry.safe_head.number >= reset_safe_head.block_info.number)
        else {
            return Ok(());
        };
        drop(state.entries.split_off(&first));
        state.record(&reset_safe_head, reset_safe_head.l1_origin);
        Ok(())
    }
}

#[async_trait]
impl SafeDBReader for FakeSafeDB {
    async fn safe_head_at_l1(&self, l1_block_num: u64) -> Result<SafeHeadResponse, SafeDBError> {
        let state = self.state.lock().await;
        state
            .entries
            .range(..=l1_block_num)
            .next_back()
            .map(|(_, entry)| *entry)
            .ok_or(SafeDBError::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reset_and_origin_update_preserve_inclusion_order() {
        let origin = BlockInfo { number: 100, ..Default::default() };
        let mut head = L2BlockInfo { l1_origin: origin.id(), ..Default::default() };
        let db = FakeSafeDB::new();
        for (l1, l2) in [(120, 50), (110, 42)] {
            head.block_info.number = l2;
            db.safe_head_updated(head, BlockInfo { number: l1, ..Default::default() })
                .await
                .unwrap();
        }
        assert_eq!(db.handle().latest().await.unwrap().safe_head.number, 50);
        db.safe_head_updated(head, origin).await.unwrap();
        head.block_info.number = 43;
        db.safe_head_reset(head).await.unwrap();
        db.safe_head_updated(head, origin).await.unwrap();
        assert!(matches!(db.safe_head_at_l1(100).await, Err(SafeDBError::NotFound)));
        let latest = db.safe_head_at_l1(120).await.unwrap();
        assert_eq!((latest.l1_block.number, latest.safe_head.number), (110, 42));
    }
}
