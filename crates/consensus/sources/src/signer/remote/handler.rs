use std::sync::Arc;

use alloy_primitives::{Address, B256, ChainId, SignatureError};
use alloy_rpc_client::RpcClient;
use alloy_signer::Signature;
use base_common_rpc_types_engine::PayloadHash;
use notify::RecommendedWatcher;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::RwLock;

/// Request parameters for signing a block payload
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BlockPayloadArgs {
    domain: B256,
    chain_id: u64,
    payload_hash: B256,
    sender_address: Address,
}

/// Response from the remote signer
#[derive(Debug, Deserialize)]
struct SignResponse {
    signature: String,
}

/// Remote signer that communicates with an external signing service via JSON-RPC
#[derive(Debug)]
pub struct RemoteSignerHandler {
    /// The JSON-RPC client.
    pub(super) client: Arc<RwLock<RpcClient>>,
    /// The address of the signer.
    pub(super) address: Address,
    /// Held only to keep the certificate watcher running until the handler drops.
    pub(super) _watcher_handle: Option<RecommendedWatcher>,
}

/// Errors that can occur when using the remote signer
#[derive(Debug, Error)]
pub enum RemoteSignerError {
    /// JSON-RPC transport error
    #[error("JSON-RPC transport error: {0}")]
    SigningRPCError(#[from] alloy_transport::TransportError),
    /// Invalid signature hex encoding
    #[error("Invalid signature hex encoding: {0}")]
    InvalidSignatureHex(alloy_primitives::hex::FromHexError),
    /// Invalid signature length
    #[error("Invalid signature length, expected 65 bytes, got {0}")]
    InvalidSignatureLength(usize),
    /// Signature error
    #[error("Signature error: {0}")]
    SignatureError(#[from] SignatureError),
    /// Invalid address
    #[error(
        "Unsafe block signer address does not match remote signer address: {unsafe_block_signer} != {remote_signer}"
    )]
    InvalidAddress {
        /// The unsafe block signer address.
        unsafe_block_signer: Address,
        /// The remote signer address.
        remote_signer: Address,
    },
}

impl RemoteSignerHandler {
    /// Signs a block payload hash using the remote signer via JSON-RPC
    pub async fn sign_block_v1(
        &self,
        payload_hash: PayloadHash,
        chain_id: ChainId,
        sender_address: Address,
    ) -> Result<Signature, RemoteSignerError> {
        if sender_address != self.address {
            return Err(RemoteSignerError::InvalidAddress {
                unsafe_block_signer: sender_address,
                remote_signer: self.address,
            });
        }

        let params = BlockPayloadArgs {
            // For v1 payloads, the domain is always zero
            domain: B256::ZERO,
            chain_id,
            payload_hash: payload_hash.0,
            sender_address,
        };

        let response: SignResponse =
            self.client.read().await.request("opsigner_signBlockPayload", &params).await?;

        let signature_bytes =
            alloy_primitives::hex::decode(response.signature.trim_start_matches("0x"))
                .map_err(RemoteSignerError::InvalidSignatureHex)?;

        if signature_bytes.len() != 65 {
            return Err(RemoteSignerError::InvalidSignatureLength(signature_bytes.len()));
        }

        let signature = Signature::from_raw(signature_bytes.as_slice())?;
        // Validate r and s are in [1, N) before normalizing: `normalize_s` uses wrapping
        // subtraction on `U256`, so an out-of-range `s >= N` would wrap instead of failing.
        signature.to_k256().map_err(SignatureError::from)?;
        Ok(signature.normalized_s())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_primitives::{B256, U256, hex, uint};
    use alloy_rpc_client::ClientBuilder;
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_rpc_types_engine::{NetworkPayloadEnvelope, PayloadHash};
    use httpmock::{HttpMockRequest, HttpMockResponse, Method::POST, Mock, MockServer};
    use serde_json::{Value, json};
    use tokio::sync::RwLock;
    use url::Url;

    use super::{RemoteSignerError, RemoteSignerHandler};

    const SECP256K1_N: U256 =
        uint!(0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256);

    async fn mock_sign_block_v1(server: &MockServer, sig_hex: String) -> Mock<'_> {
        let sig = format!("0x{sig_hex}");
        server
            .mock_async(move |when, then| {
                when.method(POST)
                    .path("/")
                    .json_body_includes(r#"{"method":"opsigner_signBlockPayload"}"#);
                then.respond_with(move |req: &HttpMockRequest| {
                    let id = serde_json::from_slice::<Value>(&req.body_vec())
                        .ok()
                        .and_then(|body| body.get("id").cloned())
                        .unwrap_or(Value::Null);
                    HttpMockResponse::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "signature": sig },
                            })
                            .to_string(),
                        )
                        .build()
                });
            })
            .await
    }

    fn handler_for(server: &MockServer, address: alloy_primitives::Address) -> RemoteSignerHandler {
        let url = Url::parse(&server.url("/")).unwrap();
        let client = ClientBuilder::default().http(url);
        RemoteSignerHandler {
            client: Arc::new(RwLock::new(client)),
            address,
            _watcher_handle: None,
        }
    }

    #[tokio::test]
    async fn test_sign_block_v1_normalizes_high_s_roundtrip() {
        let signer = PrivateKeySigner::random();
        let address = signer.address();
        let chain_id = 8453;
        let fixture = hex::decode("0x9105f043cee25401b6853202950d1d8a082f31a80c4fef5782c049a731f5d104b1b9b9aa7618605b420438ae98b44c8aaaebd482854473c2ae57c079286bb634bece5210000000006a03000412346a1d00fe0100fe0100fe0100fe0100fe0100fe01004201000c5766d26721950430020106f6010001440104b60100049876").unwrap();
        let template = NetworkPayloadEnvelope::decode_v4(&fixture).unwrap();
        let payload = template.payload;
        let parent_beacon_block_root = template.parent_beacon_block_root;
        let payload_hash = template.payload_hash;
        let msg = payload_hash.signature_message(chain_id);
        let canonical = signer.sign_hash_sync(&msg).unwrap();
        assert!(canonical.normalize_s().is_none());

        let high_s = SECP256K1_N - canonical.s();
        let flipped_parity = u8::from(!canonical.v());
        for v_byte in [flipped_parity, 27 + flipped_parity] {
            let mut raw = [0u8; 65];
            raw[..32].copy_from_slice(&canonical.r().to_be_bytes::<32>());
            raw[32..64].copy_from_slice(&high_s.to_be_bytes::<32>());
            raw[64] = v_byte;

            let server = MockServer::start_async().await;
            let mock = mock_sign_block_v1(&server, hex::encode(raw)).await;
            let handler = handler_for(&server, address);
            let sig = handler.sign_block_v1(payload_hash, chain_id, address).await.unwrap();
            mock.assert_calls_async(1).await;

            assert!(sig.normalize_s().is_none());
            assert_eq!(sig, canonical);
            assert_eq!(sig.recover_address_from_prehash(&msg).unwrap(), address);

            let envelope = NetworkPayloadEnvelope {
                payload: payload.clone(),
                signature: sig,
                payload_hash,
                parent_beacon_block_root,
            };
            let encoded = envelope.encode_v4().unwrap();
            let decoded = NetworkPayloadEnvelope::decode_v4(&encoded).unwrap();
            assert_eq!(decoded.payload_hash, payload_hash);
            assert_eq!(decoded.signature, canonical);
            assert_eq!(decoded.signature.recover_address_from_prehash(&msg).unwrap(), address);
        }
    }

    #[tokio::test]
    async fn test_sign_block_v1_preserves_low_s_signature() {
        let signer = PrivateKeySigner::random();
        let address = signer.address();
        let chain_id = 8453;
        let payload_hash = PayloadHash::from(B256::repeat_byte(0x33).as_slice());
        let msg = payload_hash.signature_message(chain_id);
        let canonical = signer.sign_hash_sync(&msg).unwrap();

        let mut raw = canonical.as_bytes();
        raw[64] = u8::from(canonical.v());
        let server = MockServer::start_async().await;
        let mock = mock_sign_block_v1(&server, hex::encode(raw)).await;
        let handler = handler_for(&server, address);
        let sig = handler.sign_block_v1(payload_hash, chain_id, address).await.unwrap();
        mock.assert_calls_async(1).await;

        assert_eq!(sig, canonical);
    }

    #[tokio::test]
    async fn test_sign_block_v1_rejects_out_of_range_s() {
        let signer = PrivateKeySigner::random();
        let address = signer.address();
        let chain_id = 8453;
        let payload_hash = PayloadHash::from(B256::repeat_byte(0x44).as_slice());
        let msg = payload_hash.signature_message(chain_id);
        let canonical = signer.sign_hash_sync(&msg).unwrap();

        for invalid_s in [U256::ZERO, SECP256K1_N, U256::MAX] {
            let mut raw = [0u8; 65];
            raw[..32].copy_from_slice(&canonical.r().to_be_bytes::<32>());
            raw[32..64].copy_from_slice(&invalid_s.to_be_bytes::<32>());
            raw[64] = 0;

            let server = MockServer::start_async().await;
            let mock = mock_sign_block_v1(&server, hex::encode(raw)).await;
            let handler = handler_for(&server, address);
            let err = handler.sign_block_v1(payload_hash, chain_id, address).await.unwrap_err();
            mock.assert_calls_async(1).await;

            assert!(matches!(err, RemoteSignerError::SignatureError(_)));
        }
    }
}
