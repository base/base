//! Helpers shared by basectl's JSON-RPC endpoint clients.

use std::time::Duration;

use jsonrpsee::{
    core::client::Error as JsonRpcClientError,
    http_client::{HttpClient, HttpClientBuilder},
    types::error::METHOD_NOT_FOUND_CODE,
};
use url::Url;

/// Client construction, error classification, and redaction for JSON-RPC endpoints.
#[derive(Debug)]
pub struct RpcEndpoint;

impl RpcEndpoint {
    /// Returns `scheme://host[:port]` of `url` for output, logs, and errors.
    ///
    /// Operator RPC URLs commonly embed API keys or basic-auth credentials in the userinfo, path,
    /// or query, so only the origin may be shown.
    pub fn origin(url: &Url) -> String {
        url.origin().ascii_serialization()
    }

    /// Builds a JSON-RPC HTTP client for `url` whose requests fail after `timeout`.
    pub fn http_client(url: &Url, timeout: Duration) -> Result<HttpClient, JsonRpcClientError> {
        HttpClientBuilder::default().request_timeout(timeout).build(url.as_str())
    }

    /// Returns whether `error` is a JSON-RPC "method not found" response.
    pub fn is_method_not_found(error: &JsonRpcClientError) -> bool {
        matches!(error, JsonRpcClientError::Call(payload) if payload.code() == METHOD_NOT_FOUND_CODE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_drops_credentials_path_and_query() {
        let url = Url::parse("https://user:secret@l1.example:8443/v1/api-key-123?q=1").unwrap();

        assert_eq!(RpcEndpoint::origin(&url), "https://l1.example:8443");
    }
}
