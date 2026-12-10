//! Standalone single-writer Exoware archive sidecar binary.

use std::process::ExitCode;

use base_cli_utils::{LogConfig, RuntimeManager};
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

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(err) = LogConfig::from(cli.log).init_tracing_subscriber() {
        eprintln!("base-exoware-archive-writer failed to initialize tracing: {err}");
        return ExitCode::FAILURE;
    }
    if let Err(err) = RuntimeManager::new().run_until_shutdown(|cancel| async move {
        cli.writer.run(cancel.cancelled_owned()).await.map_err(Into::into)
    }) {
        eprintln!("base-exoware-archive-writer failed: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
