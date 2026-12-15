//! `AnchorStateRegistry` contract bindings.
//!
//! Provides the anchor state (latest finalized output root) used as the starting
//! point when no pending dispute games exist.

use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{Address, B256, Bytes};
use alloy_provider::{Provider, RootProvider};
use alloy_sol_types::{SolCall, sol};
use async_trait::async_trait;

use crate::ContractError;

sol! {
    /// `AnchorStateRegistry` contract interface.
    #[sol(rpc)]
    interface IAnchorStateRegistry {
        /// Returns the current anchor root and its L2 sequence number.
        function getAnchorRoot() external view returns (bytes32 root, uint256 l2SequenceNumber);

        /// Returns the current anchor game.
        function anchorGame() external view returns (address);

        /// Returns whether a game is finalized.
        function isGameFinalized(address game) external view returns (bool);

        /// Returns whether a game is blacklisted.
        function isGameBlacklisted(address game) external view returns (bool);

        /// Returns whether a game is retired.
        function isGameRetired(address game) external view returns (bool);

        /// Returns whether a game is registered and eligible for use.
        function isGameProper(address game) external view returns (bool);

        /// Returns the delay after game resolution before finality.
        function disputeGameFinalityDelaySeconds() external view returns (uint256);

        /// Returns whether a game is respected.
        function isGameRespected(address game) external view returns (bool);

        /// Returns whether the system is paused.
        function paused() external view returns (bool);

        /// Updates the anchor game to the given dispute game.
        ///
        /// Permissionless — anyone can call. The contract validates that the
        /// game is proper, respected, finalized, resolved as `DEFENDER_WINS`,
        /// and newer than the current anchor.
        function setAnchorState(address game) external;
    }
}

/// Encodes the calldata for `IAnchorStateRegistry.setAnchorState(game)`.
///
/// The transaction should be sent to the `AnchorStateRegistry` contract
/// address, passing the dispute game proxy address as the argument.
pub fn encode_set_anchor_state_calldata(game: Address) -> Bytes {
    let call = IAnchorStateRegistry::setAnchorStateCall { game };
    Bytes::from(call.abi_encode())
}

/// Anchor root returned by `AnchorStateRegistry.getAnchorRoot()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorRoot {
    /// The output root hash.
    pub root: B256,
    /// The L2 block number (sequence number).
    pub l2_block_number: u64,
}

/// Consistent snapshot of the anchor root and anchor game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorSnapshot {
    /// Current anchor root in the registry.
    pub anchor_root: AnchorRoot,
    /// Current anchor game, or `Address::ZERO` at the starting anchor.
    pub anchor_game: Address,
}

/// Snapshot of `AnchorStateRegistry` state read in a single batch when
/// preparing a `setAnchorState()` call. Callers must already know the game
/// is finalized; this batch only covers the eligibility flags and the
/// current anchor root.
#[derive(Debug, Clone, Copy)]
pub struct AnchorPreflight {
    /// Whether the game is blacklisted (permanent failure).
    pub blacklisted: bool,
    /// Whether the game is retired (permanent failure).
    pub retired: bool,
    /// Whether the game currently matches the registry's respected game type.
    pub respected: bool,
    /// Whether the registry is currently paused (transient failure).
    pub paused: bool,
    /// The current anchor root in the registry.
    pub anchor_root: AnchorRoot,
}

impl AnchorPreflight {
    /// Returns `true` if the game can never become a valid anchor and the
    /// caller should stop retrying `setAnchorState()` for it.
    pub const fn permanently_ineligible(&self) -> bool {
        self.blacklisted || self.retired
    }
}

/// Async trait for reading anchor state.
#[async_trait]
pub trait AnchorStateRegistryClient: Send + Sync {
    /// Returns the current anchor root and anchor game from one L1 snapshot.
    async fn anchor_snapshot(&self) -> Result<AnchorSnapshot, ContractError>;
}

/// Concrete implementation backed by Alloy's sol-generated contract bindings.
#[derive(Debug)]
pub struct AnchorStateRegistryContractClient {
    provider: RootProvider,
    contract: IAnchorStateRegistry::IAnchorStateRegistryInstance<RootProvider>,
}

impl AnchorStateRegistryContractClient {
    /// Creates a new client for the given contract address and L1 provider.
    pub fn new(address: Address, provider: RootProvider) -> Self {
        let contract =
            IAnchorStateRegistry::IAnchorStateRegistryInstance::new(address, provider.clone());
        Self { provider, contract }
    }
}

#[async_trait]
impl AnchorStateRegistryClient for AnchorStateRegistryContractClient {
    async fn anchor_snapshot(&self) -> Result<AnchorSnapshot, ContractError> {
        let block = self
            .provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await
            .map_err(|e| ContractError::provider("get latest block for anchor snapshot failed", e))?
            .ok_or_else(|| ContractError::validation("latest block missing for anchor snapshot"))?;
        let block_number = block.header.number;
        let block_hash = block.header.hash;
        // Pin both reads to one block hash so a reorg between them cannot mix
        // state from two branches; requiring canonical makes a read fail if
        // the block has been reorged out instead of reading an abandoned branch.
        let block_id = BlockId::hash_canonical(block_hash);

        let (anchor, anchor_game) = futures::try_join!(
            async {
                contract_call!(
                    self.contract.getAnchorRoot().block(block_id).call(),
                    "getAnchorRoot failed"
                )
            },
            async {
                contract_call!(
                    self.contract.anchorGame().block(block_id).call(),
                    "anchorGame failed"
                )
            },
        )?;

        let l2_block_number: u64 = anchor
            .l2SequenceNumber
            .try_into()
            .map_err(|_| ContractError::validation("anchor l2SequenceNumber overflows u64"))?;

        tracing::debug!(
            block_number,
            block_hash = %block_hash,
            root = ?anchor.root,
            l2_block_number,
            anchor_game = %anchor_game,
            "Read anchor snapshot from AnchorStateRegistry"
        );

        Ok(AnchorSnapshot {
            anchor_root: AnchorRoot { root: anchor.root, l2_block_number },
            anchor_game,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use alloy_primitives::{U256, address, b256, hex};
    use httpmock::{HttpMockRequest, HttpMockResponse, Method::POST, MockServer};
    use serde_json::{Value, json};

    use super::*;

    const LATEST_BLOCK_NUMBER: u64 = 0x10;
    const LATEST_BLOCK_HASH: B256 =
        b256!("0x1111111111111111111111111111111111111111111111111111111111111111");
    const ANCHOR_ROOT: B256 =
        b256!("0x2222222222222222222222222222222222222222222222222222222222222222");
    const ANCHOR_L2_BLOCK_NUMBER: u64 = 42;
    const ANCHOR_GAME: Address = address!("0x3333333333333333333333333333333333333333");
    const REGISTRY: Address = address!("0x4444444444444444444444444444444444444444");

    fn latest_block_json() -> Value {
        json!({
            "hash": LATEST_BLOCK_HASH,
            "parentHash": "0x5555555555555555555555555555555555555555555555555555555555555555",
            "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
            "miner": "0x0000000000000000000000000000000000000000",
            "stateRoot": "0x6666666666666666666666666666666666666666666666666666666666666666",
            "transactionsRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
            "receiptsRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
            "logsBloom": format!("0x{}", "00".repeat(256)),
            "difficulty": "0x0",
            "number": format!("0x{LATEST_BLOCK_NUMBER:x}"),
            "gasLimit": "0x1c9c380",
            "gasUsed": "0x0",
            "timestamp": "0x1",
            "extraData": "0x",
            "mixHash": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "nonce": "0x0000000000000000",
            "baseFeePerGas": "0x1",
            "transactions": [],
            "uncles": []
        })
    }

    fn json_rpc_response(req: &HttpMockRequest, result: Value) -> HttpMockResponse {
        let id = serde_json::from_slice::<Value>(&req.body_vec())
            .ok()
            .and_then(|body| body.get("id").cloned())
            .unwrap_or(Value::Null);
        HttpMockResponse::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string())
            .build()
    }

    /// Answers an `eth_call` to the registry based on the selector in its calldata.
    fn eth_call_result(body: &Value) -> Value {
        let tx = &body["params"][0];
        let calldata = tx.get("input").or_else(|| tx.get("data")).and_then(Value::as_str).unwrap();
        let get_anchor_root =
            hex::encode_prefixed(IAnchorStateRegistry::getAnchorRootCall::SELECTOR);
        let anchor_game = hex::encode_prefixed(IAnchorStateRegistry::anchorGameCall::SELECTOR);
        let output = if calldata.starts_with(&get_anchor_root) {
            IAnchorStateRegistry::getAnchorRootCall::abi_encode_returns(
                &IAnchorStateRegistry::getAnchorRootReturn {
                    root: ANCHOR_ROOT,
                    l2SequenceNumber: U256::from(ANCHOR_L2_BLOCK_NUMBER),
                },
            )
        } else if calldata.starts_with(&anchor_game) {
            IAnchorStateRegistry::anchorGameCall::abi_encode_returns(&ANCHOR_GAME)
        } else {
            panic!("unexpected eth_call calldata: {calldata}");
        };
        Value::String(hex::encode_prefixed(output))
    }

    #[tokio::test]
    async fn anchor_snapshot_pins_both_reads_to_latest_block_hash() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(POST).json_body_includes(r#"{"method":"eth_getBlockByNumber"}"#);
                then.respond_with(|req| json_rpc_response(req, latest_block_json()));
            })
            .await;
        server
            .mock_async(|when, then| {
                when.method(POST).json_body_includes(r#"{"method":"eth_blockNumber"}"#);
                then.respond_with(|req| {
                    json_rpc_response(req, json!(format!("0x{LATEST_BLOCK_NUMBER:x}")))
                });
            })
            .await;
        let eth_calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&eth_calls);
        server
            .mock_async(move |when, then| {
                when.method(POST).json_body_includes(r#"{"method":"eth_call"}"#);
                then.respond_with(move |req| {
                    let body: Value = serde_json::from_slice(&req.body_vec()).unwrap();
                    let result = eth_call_result(&body);
                    recorded.lock().unwrap().push(body);
                    json_rpc_response(req, result)
                });
            })
            .await;

        let provider = RootProvider::new_http(server.url("/").parse().unwrap());
        let client = AnchorStateRegistryContractClient::new(REGISTRY, provider);
        let snapshot = client.anchor_snapshot().await.unwrap();

        assert_eq!(
            snapshot,
            AnchorSnapshot {
                anchor_root: AnchorRoot {
                    root: ANCHOR_ROOT,
                    l2_block_number: ANCHOR_L2_BLOCK_NUMBER,
                },
                anchor_game: ANCHOR_GAME,
            }
        );
        let eth_calls = eth_calls.lock().unwrap();
        assert_eq!(eth_calls.len(), 2);
        let expected_block = json!({ "blockHash": LATEST_BLOCK_HASH, "requireCanonical": true });
        for call in eth_calls.iter() {
            assert_eq!(call["params"][1], expected_block, "eth_call not pinned to block hash");
        }
    }
}
