//! Shared `httpmock` JSON-RPC helpers for unit tests in `base-proof-contracts`.

use std::sync::{Arc, Mutex};

use alloy_primitives::hex;
use alloy_provider::{
    MULTICALL3_ADDRESS,
    bindings::IMulticall3::{self, Result as Call3Result},
};
use alloy_sol_types::SolCall;
use httpmock::{HttpMockRequest, HttpMockResponse, Method::POST, Mock, MockServer};
use serde_json::{Value, json};

fn json_rpc_response(req: &HttpMockRequest, payload: Value) -> HttpMockResponse {
    let id = serde_json::from_slice::<Value>(&req.body_vec())
        .ok()
        .and_then(|body| body.get("id").cloned())
        .unwrap_or(Value::Null);
    let mut body = json!({ "jsonrpc": "2.0", "id": id });
    body.as_object_mut().unwrap().extend(payload.as_object().unwrap().clone());
    HttpMockResponse::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(body.to_string())
        .build()
}

/// Answers successive `eth_call` requests with `payloads` in order and records
/// each request body. Any non-`eth_call` request hits the returned catch-all mock.
pub async fn mock_rpc_sequence(
    server: &MockServer,
    payloads: Vec<Value>,
) -> (Arc<Mutex<Vec<Value>>>, Mock<'_>) {
    let eth_calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&eth_calls);
    let queue = Arc::new(Mutex::new(payloads.into_iter()));
    server
        .mock_async(move |when, then| {
            when.method(POST).json_body_includes(r#"{"method":"eth_call"}"#);
            then.respond_with(move |req| {
                recorded.lock().unwrap().push(serde_json::from_slice(&req.body_vec()).unwrap());
                let payload = queue.lock().unwrap().next().expect("unexpected extra eth_call");
                json_rpc_response(req, payload)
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

/// ABI-encodes `IMulticall3.aggregate3` return data as a `0x`-prefixed JSON string.
pub fn encode_aggregate3_results(results: Vec<Call3Result>) -> Value {
    Value::String(hex::encode_prefixed(IMulticall3::aggregate3Call::abi_encode_returns(&results)))
}

/// Returns the raw calldata bytes from a recorded `eth_call` JSON-RPC request.
pub fn call_input(eth_call: &Value) -> Vec<u8> {
    let tx = &eth_call["params"][0];
    let input = tx.get("input").or_else(|| tx.get("data")).and_then(Value::as_str).unwrap();
    hex::decode(input).unwrap()
}

/// Asserts that a recorded `eth_call` targets `MULTICALL3_ADDRESS` at `"latest"`
/// with no gas cap and returns the decoded `aggregate3` call.
pub fn decode_aggregate3_call(eth_call: &Value) -> IMulticall3::aggregate3Call {
    assert_eq!(eth_call["params"][1], json!("latest"));
    let tx = &eth_call["params"][0];
    assert_eq!(tx["to"], json!(MULTICALL3_ADDRESS));
    assert!(tx.get("gas").is_none(), "eth_call must not cap gas");
    IMulticall3::aggregate3Call::abi_decode(&call_input(eth_call)).unwrap()
}
