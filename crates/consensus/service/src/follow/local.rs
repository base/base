use std::{fmt::Debug, sync::Arc};

use alloy_eips::{BlockNumHash, BlockNumberOrTag};
use alloy_primitives::B256;
use alloy_provider::{Provider, RootProvider};
use async_trait::async_trait;
use base_common_genesis::RollupConfig;
use base_common_network::Base;
use base_protocol::L2BlockInfo;
use serde::Deserialize;

use crate::follow::error::FollowError;

#[derive(Debug, Deserialize)]
struct ProofsSyncStatus {
    latest: Option<u64>,
    #[serde(rename = "latestHash")]
    latest_hash: Option<B256>,
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub(super) trait FollowLocalClient: Debug + Send + Sync {
    async fn block_info(&self, tag: BlockNumberOrTag) -> Result<Option<L2BlockInfo>, FollowError>;

    async fn l1_block_hash(&self, number: u64) -> Result<Option<B256>, FollowError>;

    async fn proofs_latest(&self) -> Result<Option<u64>, FollowError>;

    async fn proofs_tip(&self) -> Result<Option<BlockNumHash>, FollowError>;
}

#[derive(Clone, Debug)]
pub(super) struct LocalL2Client {
    provider: RootProvider<Base>,
    l1_provider: RootProvider,
    rollup_config: Arc<RollupConfig>,
}

impl LocalL2Client {
    pub(super) const fn new(
        provider: RootProvider<Base>,
        l1_provider: RootProvider,
        rollup_config: Arc<RollupConfig>,
    ) -> Self {
        Self { provider, l1_provider, rollup_config }
    }
}

#[async_trait]
impl FollowLocalClient for LocalL2Client {
    async fn block_info(&self, tag: BlockNumberOrTag) -> Result<Option<L2BlockInfo>, FollowError> {
        let block = self
            .provider
            .get_block_by_number(tag)
            .full()
            .await
            .map_err(|source| FollowError::LocalBlockFetch { tag, source })?;
        let Some(block) = block else {
            return Ok(None);
        };
        L2BlockInfo::from_block_and_genesis(
            &block
                .map_header(|header| header.into_inner())
                .into_consensus()
                .map_transactions(|tx| tx.inner.inner.into_inner()),
            &self.rollup_config.genesis,
        )
        .map(Some)
        .map_err(FollowError::from)
    }

    async fn l1_block_hash(&self, number: u64) -> Result<Option<B256>, FollowError> {
        self.l1_provider
            .get_header_by_number(number.into())
            .await
            .map(|header| header.map(|header| header.hash))
            .map_err(|source| FollowError::LocalL1BlockFetch { number, source })
    }

    async fn proofs_latest(&self) -> Result<Option<u64>, FollowError> {
        self.provider
            .raw_request::<_, ProofsSyncStatus>("debug_proofsSyncStatus".into(), ())
            .await
            .map(|status| status.latest)
            .map_err(FollowError::ProofsStatus)
    }

    async fn proofs_tip(&self) -> Result<Option<BlockNumHash>, FollowError> {
        self.provider
            .raw_request::<_, ProofsSyncStatus>("debug_proofsSyncStatus".into(), ())
            .await
            .map(|status| {
                status
                    .latest
                    .zip(status.latest_hash)
                    .map(|(number, hash)| BlockNumHash { number, hash })
            })
            .map_err(FollowError::ProofsStatus)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_proof_status_has_no_verified_tip_hash() {
        let status: ProofsSyncStatus =
            serde_json::from_str(r#"{"earliest":1,"latest":12}"#).expect("legacy proof status");
        assert_eq!(status.latest, Some(12));
        assert_eq!(status.latest_hash, None);
    }
}
