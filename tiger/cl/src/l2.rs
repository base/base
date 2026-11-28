//! L2 block reads from the in-process execution layer, shaped as base-consensus's engine client
//! sees them (`eth_getBlockBy*` with full transactions on the auth port).

use alloy_primitives::B256;
use base_common_genesis::RollupConfig;
use base_common_rpc_types::Transaction;
use base_protocol::{FromBlockError, L2BlockInfo};
use serde_json::{Value, json};

use crate::{Engine, EngineError};

/// An L2 block as the RPC returns it, with full transactions.
pub type RpcBlock = alloy_rpc_types_eth::Block<Transaction>;

/// Which L2 block to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L2BlockId {
    /// The EL's latest block.
    Latest,
    /// The EL's safe label.
    Safe,
    /// The EL's finalized label.
    Finalized,
    /// The canonical block at this number.
    Number(u64),
    /// The block with this hash, canonical or not.
    Hash(B256),
}

/// Why an L2 read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L2Error {
    /// The EL answered with an error.
    Engine(EngineError),
    /// The EL's answer did not decode as a block.
    Decode(String),
}

impl std::fmt::Display for L2Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Engine(error) => write!(f, "engine error {}: {}", error.code, error.message),
            Self::Decode(error) => write!(f, "malformed block: {error}"),
        }
    }
}

impl L2BlockId {
    /// The `eth_getBlockBy*` call for this block, with full transactions.
    pub fn call(self) -> (&'static str, Value) {
        match self {
            Self::Latest => ("eth_getBlockByNumber", json!(["latest", true])),
            Self::Safe => ("eth_getBlockByNumber", json!(["safe", true])),
            Self::Finalized => ("eth_getBlockByNumber", json!(["finalized", true])),
            Self::Number(number) => ("eth_getBlockByNumber", json!([format!("{number:#x}"), true])),
            Self::Hash(hash) => ("eth_getBlockByHash", json!([hash, true])),
        }
    }
}

/// Reads a block with full transactions; `None` when the EL does not have it.
pub fn block(engine: &dyn Engine, id: L2BlockId) -> Result<Option<RpcBlock>, L2Error> {
    let (method, params) = id.call();
    let value = engine.call(method, &params).map_err(L2Error::Engine)?;
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value).map(Some).map_err(|error| L2Error::Decode(error.to_string()))
}

/// The block's [`L2BlockInfo`], from its L1 info deposit (or the genesis).
pub fn block_info(rollup: &RollupConfig, block: &RpcBlock) -> Result<L2BlockInfo, FromBlockError> {
    let block = block
        .clone()
        .into_consensus()
        .map_transactions(|tx| tx.inner.inner.into_inner());
    L2BlockInfo::from_block_and_genesis(&block, &rollup.genesis)
}
