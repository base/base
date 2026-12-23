#![doc = include_str!("../README.md")]

use base_cli_utils::RuntimeManager;
use base_rpc_collector::{RpcCollector, RpcCollectorArgs};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = RpcCollectorArgs::try_parse_redacted(std::env::args_os())
        .unwrap_or_else(|error| error.exit());

    // Debug logs of HTTP dependencies can include endpoint credentials, so only ours are enabled.
    let debug = ["LOG_LEVEL", "CSF_LOG_LEVEL"]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|level| level == "debug"));
    let filter = if debug { "info,base_rpc_collector=debug" } else { "info" };
    tracing_subscriber::fmt().json().with_env_filter(EnvFilter::new(filter)).init();

    let cancel = CancellationToken::new();
    RuntimeManager::install_signal_handler(cancel.clone());
    RpcCollector::run(args, cancel).await
}
