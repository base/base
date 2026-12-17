//! Reth RPC server default initialization utilities.

use reth_node_core::args::DefaultRpcServerArgs;

/// Request encodings the HTTP RPC server decodes by default. Transaction forwarders always send
/// zstd-compressed requests, so every Base node accepts them.
const HTTP_DECOMPRESSION: &str = "zstd";

/// Reth RPC server default initialization for Base execution layer binaries.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Rpc;

impl Rpc {
    /// Initializes Reth's global RPC server defaults: HTTP request bodies may be zstd-compressed.
    ///
    /// An explicit `--http.decompression` flag still overrides this value.
    ///
    /// ### Panics
    ///
    /// Panics if the RPC server defaults were already initialized.
    pub fn init_rpc() {
        DefaultRpcServerArgs::default()
            .with_http_decompression_algorithms(Some(vec![HTTP_DECOMPRESSION.to_owned()]))
            .try_init()
            .expect("failed to initialize rpc server defaults");
    }
}

/// Initializes Reth's global RPC server defaults.
///
/// Use this in execution layer binaries (base-node-reth, base-builder) before parsing the CLI.
#[macro_export]
macro_rules! init_rpc {
    () => {
        $crate::Rpc::init_rpc()
    };
}

#[cfg(test)]
mod tests {
    use reth_node_core::args::RpcServerArgs;

    use super::*;

    #[test]
    fn http_decompresses_zstd_requests_by_default() {
        Rpc::init_rpc();

        let args = RpcServerArgs::default();
        assert_eq!(args.http_decompression_algorithms, Some(vec!["zstd".to_owned()]));
    }
}
