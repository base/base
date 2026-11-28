//! The seam between the consensus layer and tiger's execution layer.

use serde_json::Value;

/// An error answer from the execution layer, as JSON-RPC carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError {
    /// The JSON-RPC error code, such as -38002 for an invalid forkchoice state.
    pub code: i64,
    /// The error message.
    pub message: String,
}

/// The execution layer the consensus layer drives in-process.
///
/// `call` answers exactly what the EL's JSON-RPC answers for the same method and params, without
/// HTTP or JWT: `engine_*` methods as on the auth port, and the `eth_*` reads the consensus node
/// makes there (`eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_getProof`, `eth_chainId`,
/// `eth_blockNumber`). The result is the JSON-RPC `result` value.
///
/// base-tiger implements this for its `Node`, so this crate never depends on the node package.
pub trait Engine: Send + Sync {
    /// Calls `method` with `params` (a JSON array) and returns its result.
    fn call(&self, method: &str, params: &Value) -> Result<Value, EngineError>;
}
