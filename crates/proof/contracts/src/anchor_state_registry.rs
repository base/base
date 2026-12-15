//! `AnchorStateRegistry` contract bindings.
//!
//! Provides the anchor state (latest finalized output root) used as the starting
//! point when no pending dispute games exist.

use alloy_eips::BlockId;
use alloy_primitives::{Address, B256, Bytes};
use alloy_provider::{Provider, RootProvider};
use alloy_sol_types::{SolCall, sol};
use async_trait::async_trait;

use crate::ContractError;

/// Error context for a failed anchor snapshot read through Multicall3.
const ANCHOR_SNAPSHOT_MULTICALL_FAILED: &str = "anchor snapshot multicall failed";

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
        // Both reads run inside one Multicall3 `eth_call`, so a single node
        // evaluates them against one state. Every sub-call must succeed or
        // Multicall3 reverts the whole batch.
        let (anchor, anchor_game) = self
            .provider
            .multicall()
            .add(self.contract.getAnchorRoot())
            .add(self.contract.anchorGame())
            .block(BlockId::latest())
            .aggregate3()
            .await
            .map_err(|error| ContractError::call(ANCHOR_SNAPSHOT_MULTICALL_FAILED, error.into()))?;
        let anchor = anchor.map_err(|failure| {
            ContractError::validation(format!(
                "{ANCHOR_SNAPSHOT_MULTICALL_FAILED}: getAnchorRoot: {failure}"
            ))
        })?;
        let anchor_game = anchor_game.map_err(|failure| {
            ContractError::validation(format!(
                "{ANCHOR_SNAPSHOT_MULTICALL_FAILED}: anchorGame: {failure}"
            ))
        })?;

        let l2_block_number: u64 = anchor
            .l2SequenceNumber
            .try_into()
            .map_err(|_| ContractError::validation("anchor l2SequenceNumber overflows u64"))?;

        tracing::debug!(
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
    use alloy_provider::{
        MULTICALL3_ADDRESS,
        bindings::IMulticall3::{self, Result as Call3Result},
    };
    use httpmock::{HttpMockRequest, HttpMockResponse, Method::POST, Mock, MockServer};
    use serde_json::{Value, json};

    use super::*;

    const ANCHOR_ROOT: B256 =
        b256!("0x2222222222222222222222222222222222222222222222222222222222222222");
    const ANCHOR_L2_BLOCK_NUMBER: u64 = 42;
    const ANCHOR_GAME: Address = address!("0x3333333333333333333333333333333333333333");
    const REGISTRY: Address = address!("0x4444444444444444444444444444444444444444");

    fn request_id(req: &HttpMockRequest) -> Value {
        serde_json::from_slice::<Value>(&req.body_vec())
            .ok()
            .and_then(|body| body.get("id").cloned())
            .unwrap_or(Value::Null)
    }

    fn json_rpc_response(req: &HttpMockRequest, payload: Value) -> HttpMockResponse {
        let mut body = json!({ "jsonrpc": "2.0", "id": request_id(req) });
        body.as_object_mut().unwrap().extend(payload.as_object().unwrap().clone());
        HttpMockResponse::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(body.to_string())
            .build()
    }

    /// Return data of a successful `aggregate3` over `getAnchorRoot` and `anchorGame`.
    fn aggregate3_output() -> Value {
        let results = vec![
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::getAnchorRootCall::abi_encode_returns(
                    &IAnchorStateRegistry::getAnchorRootReturn {
                        root: ANCHOR_ROOT,
                        l2SequenceNumber: U256::from(ANCHOR_L2_BLOCK_NUMBER),
                    },
                )
                .into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::anchorGameCall::abi_encode_returns(&ANCHOR_GAME)
                    .into(),
            },
        ];
        Value::String(hex::encode_prefixed(IMulticall3::aggregate3Call::abi_encode_returns(
            &results,
        )))
    }

    /// Answers every `eth_call` with `payload` and records its request body.
    /// Every other request hits the returned catch-all mock, which answers
    /// with an error so tests can assert it was never reached.
    async fn mock_rpc(server: &MockServer, payload: Value) -> (Arc<Mutex<Vec<Value>>>, Mock<'_>) {
        let eth_calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&eth_calls);
        server
            .mock_async(move |when, then| {
                when.method(POST).json_body_includes(r#"{"method":"eth_call"}"#);
                then.respond_with(move |req| {
                    recorded.lock().unwrap().push(serde_json::from_slice(&req.body_vec()).unwrap());
                    json_rpc_response(req, payload.clone())
                });
            })
            .await;
        let other_requests = server
            .mock_async(|when, then| {
                when.body_excludes(r#""method":"eth_call""#);
                then.respond_with(|req| {
                    json_rpc_response(
                        req,
                        json!({ "error": { "code": -32601, "message": "unexpected method" } }),
                    )
                });
            })
            .await;
        (eth_calls, other_requests)
    }

    async fn anchor_snapshot_from(server: &MockServer) -> Result<AnchorSnapshot, ContractError> {
        let provider = RootProvider::new_http(server.url("/").parse().unwrap());
        AnchorStateRegistryContractClient::new(REGISTRY, provider).anchor_snapshot().await
    }

    #[tokio::test]
    async fn anchor_snapshot_reads_both_values_in_one_multicall() {
        let server = MockServer::start_async().await;
        let (eth_calls, other_requests) =
            mock_rpc(&server, json!({ "result": aggregate3_output() })).await;

        let snapshot = anchor_snapshot_from(&server).await;

        other_requests.assert_calls_async(0).await;
        assert_eq!(
            snapshot.unwrap(),
            AnchorSnapshot {
                anchor_root: AnchorRoot {
                    root: ANCHOR_ROOT,
                    l2_block_number: ANCHOR_L2_BLOCK_NUMBER,
                },
                anchor_game: ANCHOR_GAME,
            }
        );
        let eth_calls = eth_calls.lock().unwrap();
        assert_eq!(eth_calls.len(), 1, "expected exactly one eth_call");
        let call = &eth_calls[0];
        assert_eq!(call["params"][1], json!("latest"));
        let tx = &call["params"][0];
        assert_eq!(tx["to"], json!(MULTICALL3_ADDRESS));
        assert!(tx.get("gas").is_none(), "eth_call must not cap gas");
        let input = tx.get("input").or_else(|| tx.get("data")).and_then(Value::as_str).unwrap();
        let aggregate3 =
            IMulticall3::aggregate3Call::abi_decode(&hex::decode(input).unwrap()).unwrap();
        assert_eq!(aggregate3.calls.len(), 2);
        let selectors = [
            IAnchorStateRegistry::getAnchorRootCall::SELECTOR,
            IAnchorStateRegistry::anchorGameCall::SELECTOR,
        ];
        for (sub_call, selector) in aggregate3.calls.iter().zip(selectors) {
            assert_eq!(sub_call.target, REGISTRY);
            assert!(!sub_call.allowFailure, "sub-calls must not be allowed to fail");
            assert_eq!(sub_call.callData.as_ref(), selector.as_slice());
        }
    }

    #[tokio::test]
    async fn anchor_snapshot_fails_when_multicall3_is_not_deployed() {
        let server = MockServer::start_async().await;
        let (_, other_requests) = mock_rpc(&server, json!({ "result": "0x" })).await;

        let error = anchor_snapshot_from(&server).await.unwrap_err();

        other_requests.assert_calls_async(0).await;
        assert!(error.to_string().starts_with(ANCHOR_SNAPSHOT_MULTICALL_FAILED), "{error}");
    }

    #[tokio::test]
    async fn anchor_snapshot_fails_when_a_call_reverts() {
        let server = MockServer::start_async().await;
        let (_, other_requests) = mock_rpc(
            &server,
            json!({ "error": { "code": 3, "message": "execution reverted", "data": "0x" } }),
        )
        .await;

        let error = anchor_snapshot_from(&server).await.unwrap_err();

        other_requests.assert_calls_async(0).await;
        assert!(error.to_string().starts_with(ANCHOR_SNAPSHOT_MULTICALL_FAILED), "{error}");
    }
}
