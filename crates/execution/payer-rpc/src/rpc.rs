//! `payer_getTerms` and `payer_sendTransaction` proxy.

use std::fmt;

use alloy_consensus::BlockHeader;
use base_common_chains::{BaseFeature, Upgrades};
use base_execution_rpc::SequencerClient;
use jsonrpsee::{
    core::{RpcResult, async_trait},
    proc_macros::rpc,
    types::{ErrorCode, ErrorObjectOwned},
};
use reth_chainspec::{ChainSpecProvider, EthChainSpec};
use reth_storage_api::BlockReaderIdExt;
use serde_json::{Value, value::RawValue};
use tracing::{debug, warn};

use crate::{PayerChainState, PayerRejection, PayerRequestFilter, PayerTransaction};

/// Rejection returned when `payer_*` is called before Everest activates EIP-8430.
pub const PAYER_PRE_EVEREST_RPC_ERROR: &str = "payer methods require EIP-8430, which is gated \
     behind Everest; they are not accepted before Everest is active";

/// `TEMPORARILY_UNAVAILABLE` reason for a request the payer did not answer.
pub const PAYER_UNREACHABLE_RPC_ERROR: &str = "payer unreachable";

/// Payer methods exposed on the execution RPC.
///
/// `payer_signTransaction` and `payer_getSponsorshipBalance` are intentionally
/// absent, so callers receive JSON-RPC method-not-found.
#[rpc(server, namespace = "payer")]
pub trait PayerApi {
    /// Quotes token-payment terms and forwards the request upstream.
    #[method(name = "getTerms")]
    async fn get_terms(&self, request: Box<RawValue>) -> RpcResult<Value>;

    /// Checks a sender-signed transaction and forwards it for the payer to co-sign and submit.
    #[method(name = "sendTransaction")]
    async fn send_transaction(&self, request: Box<RawValue>) -> RpcResult<Value>;
}

/// Proxies payer methods to the upstream payer service.
pub struct PayerApiImpl<Provider, State> {
    provider: Provider,
    client: SequencerClient,
    state: State,
}

impl<Provider, State> fmt::Debug for PayerApiImpl<Provider, State> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PayerApiImpl").finish_non_exhaustive()
    }
}

impl<Provider, State> PayerApiImpl<Provider, State> {
    /// Creates a proxy that forwards payer methods through `client` and checks each
    /// `payer_sendTransaction` against `state`.
    pub const fn new(provider: Provider, client: SequencerClient, state: State) -> Self {
        Self { provider, client, state }
    }
}

impl<Provider, State> PayerApiImpl<Provider, State>
where
    Provider: BlockReaderIdExt + ChainSpecProvider + Clone,
    Provider::ChainSpec: Upgrades + EthChainSpec,
    State: PayerChainState,
{
    fn chain_id(&self) -> u64 {
        self.provider.chain_spec().chain().id()
    }

    /// Rejects the call unless Everest is active at the latest block.
    fn check_everest(&self) -> RpcResult<()> {
        let header = self.provider.latest_header().map_err(|error| {
            warn!(error = %error, "failed to read latest header for payer fork gate");
            PayerRejection::temporarily_unavailable("failed to resolve latest header")
        })?;
        header
            .filter(|header| {
                self.provider
                    .chain_spec()
                    .is_feature_active_at_timestamp(BaseFeature::Eip8430, header.timestamp())
            })
            .map(|_| ())
            .ok_or_else(|| invalid_params(PAYER_PRE_EVEREST_RPC_ERROR))
    }

    /// Rejects a transaction the payer would reject as `INVALID_TRANSACTION`, without forwarding
    /// it: one that does not decode, does not leave a payer to co-sign, lacks a valid sender
    /// signature, or reuses a nonce.
    ///
    /// Execution is left to the payer, which simulates before co-signing and answers a failed
    /// payment with a more specific rejection than the node could, such as
    /// `SENDER_BALANCE_INSUFFICIENT` with other offers to switch to. A nonce that cannot be read
    /// passes the transaction on, since the payer checks it too.
    async fn check_transaction(&self, raw: &[u8]) -> RpcResult<()> {
        let transaction = PayerTransaction::decode(raw, self.chain_id()).map_err(|error| {
            debug!(error = %error, "rejected payer_sendTransaction transaction before forward");
            PayerRejection::invalid_transaction(error)
        })?;
        let Some((sender, nonce_key)) = transaction.nonce_channel() else {
            return Ok(());
        };
        match self.state.nonce(sender, nonce_key).await {
            Ok(next) => transaction.check_nonce(next).map_err(|error| {
                debug!(error = %error, "rejected payer_sendTransaction nonce before forward");
                PayerRejection::invalid_transaction(error)
            }),
            Err(error) => {
                warn!(error = %error, "payer_sendTransaction nonce could not be read");
                Ok(())
            }
        }
    }

    /// Forwards `method`, rejecting it as `TEMPORARILY_UNAVAILABLE` when the payer does not
    /// answer. The payer's own errors pass through unchanged.
    async fn forward(&self, method: &'static str, request: &Value) -> RpcResult<Value> {
        self.client.request(method, (request,)).await.map_err(|error| {
            PayerRejection::from_upstream(&error).unwrap_or_else(|| {
                debug!(error = %error, method, "payer did not answer");
                PayerRejection::temporarily_unavailable(PAYER_UNREACHABLE_RPC_ERROR)
            })
        })
    }
}

#[async_trait]
impl<Provider, State> PayerApiServer for PayerApiImpl<Provider, State>
where
    Provider: BlockReaderIdExt + ChainSpecProvider + Clone + Send + Sync + 'static,
    Provider::ChainSpec: Upgrades + EthChainSpec,
    State: PayerChainState,
{
    async fn get_terms(&self, request: Box<RawValue>) -> RpcResult<Value> {
        let request = PayerRequestFilter::parse(&request).map_err(|error| {
            debug!(error = %error, "rejected payer_getTerms before forward");
            invalid_params(error)
        })?;
        self.check_everest()?;
        PayerRequestFilter::validate_get_terms(&request, self.chain_id()).map_err(|error| {
            debug!(error = %error, "rejected payer_getTerms before forward");
            invalid_params(error)
        })?;
        self.forward("payer_getTerms", &request).await
    }

    async fn send_transaction(&self, request: Box<RawValue>) -> RpcResult<Value> {
        let request = PayerRequestFilter::parse(&request).map_err(|error| {
            debug!(error = %error, "rejected payer_sendTransaction before forward");
            invalid_params(error)
        })?;
        self.check_everest()?;
        let raw = PayerRequestFilter::validate_send_transaction(&request).map_err(|error| {
            debug!(error = %error, "rejected payer_sendTransaction before forward");
            invalid_params(error)
        })?;
        self.check_transaction(&raw).await?;
        self.forward("payer_sendTransaction", &request).await
    }
}

fn invalid_params(error: impl ToString) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ErrorCode::InvalidParams.code(), error.to_string(), None::<()>)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_eips::Encodable2718;
    use alloy_primitives::{Address, Bytes, U256, hex};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_chains::ChainConfig;
    use base_common_consensus::{BasePrimitives, BaseTxEnvelope, Call, TxBase, TxBaseSigned};
    use base_execution_chainspec::{BaseChainSpec, BaseChainSpecBuilder};
    use base_test_utils::build_test_genesis_everest;
    use httpmock::prelude::*;
    use reth_provider::test_utils::MockEthProvider;
    use serde_json::{json, value::to_raw_value};

    use super::*;
    use crate::{PayerRequestError, PayerTransactionError, state::MockPayerChainState};

    fn everest_provider() -> MockEthProvider<BasePrimitives, Arc<BaseChainSpec>> {
        let mut genesis = build_test_genesis_everest();
        genesis.config.chain_id = ChainConfig::mainnet().chain_id;
        MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
            .with_genesis_block()
    }

    fn pre_everest_provider() -> MockEthProvider<BasePrimitives, Arc<BaseChainSpec>> {
        MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::new(
                BaseChainSpecBuilder::base_mainnet().cobalt_activated().build(),
            ))
            .with_genesis_block()
    }

    fn client(sequencer: &MockServer) -> SequencerClient {
        SequencerClient::new_http_with_headers(sequencer.base_url(), vec![]).unwrap()
    }

    fn terms_request(from_byte: u8) -> Box<RawValue> {
        to_raw_value(&json!({
            "chainId": "0x2105",
            "from": format!("0x{:040x}", from_byte),
            "calls": [{ "to": "0x0000000000000000000000000000000000000002" }]
        }))
        .unwrap()
    }

    fn terms_response() -> Value {
        json!({
            "options": [{
                "kind": "token",
                "ttl": 60,
                "tokens": [{ "token": "native", "symbol": "ETH", "decimals": 18, "rate": "0x1" }]
            }]
        })
    }

    /// Sends `param` as the only parameter of `method` through the RPC module and returns the
    /// error code and message. The chain state has no expectations, so reading it panics.
    async fn rpc_error(method: &str, param: &str) -> (i64, String) {
        let module = PayerApiImpl::new(
            everest_provider(),
            client(&MockServer::start()),
            MockPayerChainState::new(),
        )
        .into_rpc();
        let request =
            format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":[{param}]}}"#);
        let (response, _) = module.raw_json_request(&request, 1).await.unwrap();
        let response: Value = serde_json::from_str(response.get()).unwrap();
        let error = &response["error"];
        (error["code"].as_i64().unwrap(), error["message"].as_str().unwrap().to_owned())
    }

    /// Pads `{"<field>":<value>, ... }` with whitespace inside the object to `len` bytes.
    fn padded_object(field_and_value: &str, len: usize) -> String {
        let padding = len - field_and_value.len() - 2;
        format!("{{{field_and_value}{}}}", " ".repeat(padding))
    }

    fn state_error(code: i32, message: &'static str) -> ErrorObjectOwned {
        ErrorObjectOwned::owned(code, message, Some("0x"))
    }

    /// State under which every nonce is unused.
    fn passing_state() -> MockPayerChainState {
        let mut state = MockPayerChainState::new();
        state.expect_nonce().returning(|_, _| Ok(U256::ZERO));
        state
    }

    /// A `payer_sendTransaction` request for an EOA-signed transaction paid by `payer`.
    fn send_request_paid_by(payer: Option<Address>) -> Box<RawValue> {
        let signer = PrivateKeySigner::random();
        let call = Call { to: Address::repeat_byte(0x11), value: U256::ZERO, data: Bytes::new() };
        let tx = TxBase {
            chain_id: ChainConfig::mainnet().chain_id,
            max_fee_per_gas: 1,
            gas_limit: 100_000,
            calls: vec![vec![call]],
            payer,
            ..Default::default()
        };
        let sender_auth = signer.sign_hash_sync(&tx.sender_signature_hash()).unwrap().as_bytes();
        let signed = TxBaseSigned::new(tx, Bytes::from(sender_auth.to_vec()), Bytes::new());
        let transaction = hex::encode_prefixed(BaseTxEnvelope::Base(signed).encoded_2718());
        to_raw_value(&json!({ "transaction": transaction })).unwrap()
    }

    fn send_request() -> Box<RawValue> {
        send_request_paid_by(Some(Address::repeat_byte(0xaa)))
    }

    fn rejection_data(error: &ErrorObjectOwned) -> Value {
        assert_eq!(error.code(), PayerRejection::CODE);
        serde_json::from_str(error.data().expect("rejection data").get()).unwrap()
    }

    fn rpc_result(then: httpmock::Then, result: Value) {
        then.status(200)
            .header("content-type", "application/json")
            .json_body(json!({ "jsonrpc": "2.0", "id": 0, "result": result }));
    }

    /// Answers as a gateway such as proxyd does when no payer backend is healthy.
    fn gateway_payer_down(then: httpmock::Then) {
        then.status(503).header("content-type", "application/json").json_body(json!({
            "jsonrpc": "2.0",
            "id": 0,
            "error": {
                "code": -32011,
                "message": "no backend is currently healthy to serve traffic"
            }
        }));
    }

    #[tokio::test]
    async fn rejects_get_terms_before_everest_without_forwarding() {
        let sequencer = MockServer::start();
        let mock = sequencer.mock(|when, then| {
            when.method(POST).path("/");
            then.status(500);
        });
        let api = PayerApiImpl::new(
            pre_everest_provider(),
            client(&sequencer),
            MockPayerChainState::new(),
        );

        let error = api.get_terms(terms_request(1)).await.expect_err("pre-everest rejection");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert_eq!(error.message(), PAYER_PRE_EVEREST_RPC_ERROR);
        mock.assert_calls(0);
    }

    #[tokio::test]
    async fn forwards_each_get_terms() {
        let sequencer = MockServer::start();
        let mock = sequencer.mock(|when, then| {
            when.method(POST).body_includes("payer_getTerms");
            rpc_result(then, terms_response());
        });
        let api = PayerApiImpl::new(everest_provider(), client(&sequencer), passing_state());

        assert_eq!(api.get_terms(terms_request(1)).await.unwrap(), terms_response());
        assert_eq!(api.get_terms(terms_request(1)).await.unwrap(), terms_response());

        mock.assert_calls(2);
    }

    #[tokio::test]
    async fn answers_get_terms_temporarily_unavailable_when_the_payer_does_not_answer() {
        let sequencer = MockServer::start();
        sequencer.mock(|when, then| {
            when.method(POST).body_includes("payer_getTerms");
            gateway_payer_down(then);
        });
        let api = PayerApiImpl::new(everest_provider(), client(&sequencer), passing_state());

        let error = api.get_terms(terms_request(1)).await.expect_err("payer down");

        assert_eq!(rejection_data(&error)["code"], "TEMPORARILY_UNAVAILABLE");
    }

    #[tokio::test]
    async fn forwards_each_send_transaction() {
        let sequencer = MockServer::start();
        let hash = format!("0x{}", "11".repeat(32));
        let mock = sequencer.mock(|when, then| {
            when.method(POST).body_includes("payer_sendTransaction");
            rpc_result(then, json!({ "transactionHash": hash }));
        });
        let api = PayerApiImpl::new(everest_provider(), client(&sequencer), passing_state());

        let result = api.send_transaction(send_request()).await.unwrap();
        api.send_transaction(send_request()).await.unwrap();

        assert_eq!(result["transactionHash"], hash);
        mock.assert_calls(2);
    }

    #[tokio::test]
    async fn passes_the_payer_rejection_through_unchanged_whatever_its_http_status() {
        let rejection = json!({ "code": "PAYMENT_INSUFFICIENT", "reason": "rate moved" });

        for status in [200, 400, 500] {
            let sequencer = MockServer::start();
            sequencer.mock(|when, then| {
                when.method(POST).body_includes("payer_sendTransaction");
                then.status(status).header("content-type", "application/json").json_body(json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "error": { "code": -32000, "message": "PAYER_REJECTED", "data": rejection }
                }));
            });
            let api = PayerApiImpl::new(everest_provider(), client(&sequencer), passing_state());

            let error = api.send_transaction(send_request()).await.expect_err("rejected");

            assert_eq!(rejection_data(&error), rejection, "status {status}");
        }
    }

    #[tokio::test]
    async fn answers_temporarily_unavailable_only_when_the_payer_does_not_answer() {
        let sequencer = MockServer::start();
        let mut payer_down = sequencer.mock(|when, then| {
            when.method(POST).body_includes("payer_sendTransaction");
            gateway_payer_down(then);
        });
        let api = PayerApiImpl::new(everest_provider(), client(&sequencer), passing_state());
        let error = api.send_transaction(send_request()).await.expect_err("payer down");
        assert_eq!(rejection_data(&error)["code"], "TEMPORARILY_UNAVAILABLE");
        payer_down.delete();

        let unreachable =
            SequencerClient::new_http_with_headers("http://127.0.0.1:9", vec![]).unwrap();
        let api = PayerApiImpl::new(everest_provider(), unreachable, passing_state());
        let error = api.send_transaction(send_request()).await.expect_err("unreachable");
        assert_eq!(rejection_data(&error)["code"], "TEMPORARILY_UNAVAILABLE");

        sequencer.mock(|when, then| {
            when.method(POST).body_includes("payer_sendTransaction");
            then.status(200).header("content-type", "application/json").json_body(json!({
                "jsonrpc": "2.0",
                "id": 0,
                "error": { "code": -32601, "message": "Method not found" }
            }));
        });
        let api = PayerApiImpl::new(everest_provider(), client(&sequencer), passing_state());
        let error = api.send_transaction(send_request()).await.expect_err("no payer");
        assert_eq!(error.code(), ErrorCode::MethodNotFound.code());
    }

    #[tokio::test]
    async fn rejects_a_transaction_without_a_payer_without_forwarding() {
        let sequencer = MockServer::start();
        let mock = sequencer.mock(|when, then| {
            when.method(POST);
            then.status(500);
        });
        let api =
            PayerApiImpl::new(everest_provider(), client(&sequencer), MockPayerChainState::new());

        let error = api.send_transaction(send_request_paid_by(None)).await.expect_err("no payer");

        assert_eq!(rejection_data(&error)["code"], "INVALID_TRANSACTION");
        mock.assert_calls(0);
    }

    #[tokio::test]
    async fn rejects_a_transaction_whose_nonce_was_used_without_forwarding() {
        let sequencer = MockServer::start();
        let mock = sequencer.mock(|when, then| {
            when.method(POST);
            then.status(500);
        });
        let mut state = MockPayerChainState::new();
        state.expect_nonce().returning(|_, _| Ok(U256::from(1)));
        let api = PayerApiImpl::new(everest_provider(), client(&sequencer), state);

        let error = api.send_transaction(send_request()).await.expect_err("replayed");

        let data = rejection_data(&error);
        assert_eq!(data["code"], "INVALID_TRANSACTION");
        assert_eq!(data["reason"], PayerTransactionError::NonceUsed.to_string());
        mock.assert_calls(0);
    }

    #[tokio::test]
    async fn forwards_a_transaction_whose_nonce_cannot_be_read() {
        let sequencer = MockServer::start();
        let mock = sequencer.mock(|when, then| {
            when.method(POST).body_includes("payer_sendTransaction");
            rpc_result(then, json!({ "transactionHash": format!("0x{}", "11".repeat(32)) }));
        });
        let mut state = MockPayerChainState::new();
        state.expect_nonce().returning(|_, _| {
            Err(state_error(ErrorCode::InternalError.code(), "state unavailable"))
        });
        let api = PayerApiImpl::new(everest_provider(), client(&sequencer), state);

        api.send_transaction(send_request()).await.unwrap();

        mock.assert_calls(1);
    }

    #[test]
    fn registers_only_the_enabled_payer_methods() {
        let client = SequencerClient::new_http_with_headers("http://127.0.0.1:9", vec![]).unwrap();
        let module =
            PayerApiImpl::new(everest_provider(), client, MockPayerChainState::new()).into_rpc();
        let names: Vec<_> = module.method_names().collect();

        assert!(names.contains(&"payer_getTerms"));
        assert!(names.contains(&"payer_sendTransaction"));
        assert!(!names.contains(&"payer_signTransaction"));
        assert!(!names.contains(&"payer_getSponsorshipBalance"));
    }

    #[tokio::test]
    async fn request_size_limit_counts_raw_bytes() {
        let limit = PayerRequestFilter::MAX_REQUEST_BYTES;
        let cases = [
            ("payer_getTerms", r#""chainId":"0x1""#, PayerRequestError::ChainIdMismatch),
            (
                "payer_sendTransaction",
                r#""transaction":"0x""#,
                PayerRequestError::InvalidTransaction,
            ),
        ];

        for (method, field, at_limit) in cases {
            let (code, message) = rpc_error(method, &padded_object(field, limit)).await;
            assert_eq!(
                (code, message),
                (ErrorCode::InvalidParams.code() as i64, at_limit.to_string())
            );

            let (code, message) = rpc_error(method, &padded_object(field, limit + 1)).await;
            assert_eq!(
                (code, message),
                (ErrorCode::InvalidParams.code() as i64, PayerRequestError::TooLarge.to_string())
            );
        }
    }

    #[tokio::test]
    async fn undecodable_request_is_malformed() {
        let nested = format!("{}{}", "[".repeat(1_000), "]".repeat(1_000));

        for method in ["payer_getTerms", "payer_sendTransaction"] {
            assert_eq!(
                rpc_error(method, &nested).await,
                (ErrorCode::InvalidParams.code() as i64, PayerRequestError::Malformed.to_string())
            );
            assert_eq!(
                rpc_error(method, r#""not an object""#).await,
                (
                    ErrorCode::InvalidParams.code() as i64,
                    PayerRequestError::NotAnObject.to_string()
                )
            );
        }
    }
}
