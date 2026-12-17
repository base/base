//! Reth RPC server default initialization utilities.

use reth_node_core::args::DefaultRpcServerArgs;

/// Request encodings the HTTP RPC server decodes by default, so transaction forwarders can send
/// zstd-compressed requests (`--tx-forwarding-zstd`) to builders.
const HTTP_DECOMPRESSION: &str = "zstd";

/// Reth RPC server default initialization for Base execution layer binaries.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Rpc;

impl Rpc {
    /// Initializes Reth's global RPC server defaults: HTTP request bodies may be zstd-compressed.
    ///
    /// An explicit `--http.decompression` flag replaces the list, but reth offers no value that
    /// turns decompression off, so only binaries that receive forwarded transactions call this.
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
/// Use this in `base-builder`, which receives forwarded transactions, before parsing the CLI.
/// Public RPC nodes leave request decompression off.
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
