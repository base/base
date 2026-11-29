//! A case: the chain configuration, every L1 block (including reorged-out branches), the L2
//! genesis, and the ops the harness sends the consensus clients.

use alloy_consensus::Header;
use alloy_genesis::ChainConfig;
use alloy_primitives::B256;
use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;
use serde::{Deserialize, Serialize};

use crate::L1BlockData;

/// One op of a case.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
pub enum Step {
    /// Move the L1 head (and `safe`, which follows it) to this block and tell the CL.
    L1Head {
        /// The new head.
        hash: B256,
    },
    /// Move the L1 head (and `safe`) to this block without telling the CL, as when the RPC
    /// switches branch before the L1 watcher reports it.
    L1Silent {
        /// The new head.
        hash: B256,
    },
    /// Serve `to`'s branch right after the CL's `reads`th by-number read that returns `block`,
    /// without telling it: the switch falls between a block's header read and its blob fetch.
    L1SwitchOnRead {
        /// The block whose by-number reads are counted.
        block: B256,
        /// The read that fires the switch, from 1.
        reads: u32,
        /// The head of the branch served after it.
        to: B256,
        /// Milliseconds the server holds the firing read's answer, serving other requests from
        /// the old branch, before it switches and answers.
        #[serde(default)]
        hold_ms: u64,
    },
    /// Move the L1 finalized label to this block and tell the CL.
    L1Finalized {
        /// The new finalized block.
        hash: B256,
    },
    /// Gossip an unsafe payload to the CL.
    Unsafe {
        /// The payload.
        envelope: Box<BaseExecutionPayloadEnvelope>,
    },
    /// Restart the CL; the EL keeps its chain.
    Restart,
}

/// A real L2 block the mock EL adopts when a CL builds it (mainnet replay).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownL2Block {
    /// The header.
    pub header: Header,
    /// EIP-2718 encoded transactions.
    pub txs: Vec<alloy_primitives::Bytes>,
}

/// A case.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Scenario {
    /// What generated the case.
    pub name: String,
    /// The rollup config.
    pub rollup_config: RollupConfig,
    /// The L1 chain config (blob schedule).
    pub l1_chain_config: ChainConfig,
    /// The beacon chain's genesis time.
    pub beacon_genesis: u64,
    /// Every L1 block.
    pub l1_blocks: Vec<L1BlockData>,
    /// The EL's chain at start, oldest first. For generated cases this is the L2 genesis alone.
    pub l2_chain: Vec<KnownL2Block>,
    /// EL safe label at start (defaults to the last block of `l2_chain`).
    #[serde(default)]
    pub l2_safe: Option<B256>,
    /// EL finalized label at start (defaults to the last block of `l2_chain`).
    #[serde(default)]
    pub l2_finalized: Option<B256>,
    /// Real blocks the EL adopts (mainnet replay).
    #[serde(default)]
    pub known_l2: Vec<KnownL2Block>,
    /// Number of the L2 block the generator's sequencer reached (for reporting).
    #[serde(default)]
    pub sequenced_to: u64,
    /// The ops.
    pub steps: Vec<Step>,
}
