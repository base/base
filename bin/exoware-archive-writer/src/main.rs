//! Standalone single-writer Exoware archive sidecar binary.

use std::process::ExitCode;

use base_cli_utils::LogConfig;
use base_exoware_archive::ArchiveWriterArgs;
use clap::Parser;

base_cli_utils::define_log_args!("BASE_ARCHIVE_WRITER");

#[derive(Debug, Parser)]
#[command(
    name = "base-exoware-archive-writer",
    about = "Standalone single-writer archive exporter pulling verified finalized blocks from one or more upstream full nodes (zero reth node dependencies)"
)]
struct Cli {
    #[command(flatten)]
    log: LogArgs,

    #[command(flatten)]
    writer: ArchiveWriterArgs,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(err) = LogConfig::from(cli.log).init_tracing_subscriber() {
        eprintln!("base-exoware-archive-writer failed to initialize tracing: {err}");
        return ExitCode::FAILURE;
    }
    if let Err(err) = cli.writer.run().await {
        eprintln!("base-exoware-archive-writer failed: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
