use alloy_primitives::B256;
use base_proof::{
    INTERMEDIATE_BLOCK_INTERVAL_KEY, L1_CONFIG_KEY, L1_HEAD_KEY, L1_HEAD_NUMBER_KEY,
    L2_CHAIN_ID_KEY, L2_CLAIM_BLOCK_NUMBER_KEY, L2_CLAIM_KEY, L2_OUTPUT_ROOT_KEY,
    L2_ROLLUP_CONFIG_KEY, L2_SCHEDULE_BLOCK_NUMBER_KEY, PROPOSER_KEY,
};
use base_proof_preimage::{PreimageKey, PreimageKeyType};

use crate::{HostConfig, KeyValueStore, MemoryKeyValueStore, Result};

/// Serves immutable local boot parameters and caches fetched preimages separately.
#[derive(Debug)]
pub struct BootKeyValueStore {
    cfg: HostConfig,
    cache: MemoryKeyValueStore,
}

impl BootKeyValueStore {
    /// Creates a new [`BootKeyValueStore`].
    pub fn new(cfg: HostConfig) -> Self {
        Self { cfg, cache: MemoryKeyValueStore::new() }
    }
}

impl KeyValueStore for BootKeyValueStore {
    fn get(&self, key: B256) -> Option<Vec<u8>> {
        if PreimageKeyType::try_from(key[0]).ok()? != PreimageKeyType::Local {
            return self.cache.get(key);
        }
        let preimage_key = PreimageKey::try_from(*key).ok()?;
        match preimage_key.key_value() {
            L1_HEAD_KEY => Some(self.cfg.request.l1_head.to_vec()),
            L2_OUTPUT_ROOT_KEY => Some(self.cfg.request.agreed_l2_output_root.to_vec()),
            L2_CLAIM_KEY => Some(self.cfg.request.claimed_l2_output_root.to_vec()),
            L2_CLAIM_BLOCK_NUMBER_KEY => {
                Some(self.cfg.request.claimed_l2_block_number.to_be_bytes().to_vec())
            }
            L2_CHAIN_ID_KEY => Some(self.cfg.prover.l2_chain_id.to_be_bytes().to_vec()),
            L2_ROLLUP_CONFIG_KEY => serde_json::to_vec(&self.cfg.prover.rollup_config).ok(),
            L1_CONFIG_KEY => serde_json::to_vec(&self.cfg.prover.l1_config).ok(),
            PROPOSER_KEY => Some(self.cfg.request.proposer.to_vec()),
            INTERMEDIATE_BLOCK_INTERVAL_KEY => {
                Some(self.cfg.request.intermediate_block_interval.get().to_be_bytes().to_vec())
            }
            L1_HEAD_NUMBER_KEY => Some(self.cfg.request.l1_head_number.to_be_bytes().to_vec()),
            L2_SCHEDULE_BLOCK_NUMBER_KEY => {
                // SAFETY: `0` is unset; boot resolves it to the claim before validating genesis.
                Some(self.cfg.request.schedule_l2_block_number.unwrap_or(0).to_be_bytes().to_vec())
            }
            _ => None,
        }
    }

    fn set(&mut self, key: B256, value: Vec<u8>) -> Result<()> {
        self.cache.set(key, value)
    }
}
