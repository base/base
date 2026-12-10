//! Standalone HTTP/2 Exoware archive reader binary colocatable on the Exoware host.

use std::process::ExitCode;

use base_cli_utils::{LogConfig, RuntimeManager};
use base_exoware_archive::ArchiveServerArgs;
use clap::Parser;

base_cli_utils::define_log_args!("BASE_ARCHIVE_READER");

#[derive(Debug, Parser)]
#[command(
    name = "base-exoware-archive-reader",
    about = "Standalone HTTP/2 archive reader colocatable on the Exoware host (zero reth node dependencies)"
)]
struct Cli {
    #[command(flatten)]
    log: LogArgs,

    #[command(flatten)]
    server: ArchiveServerArgs,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(err) = LogConfig::from(cli.log).init_tracing_subscriber() {
        eprintln!("base-exoware-archive-reader failed to initialize tracing: {err}");
        return ExitCode::FAILURE;
    }
    if let Err(err) = RuntimeManager::new().run_until_shutdown(|cancel| async move {
        cli.server.run(cancel.cancelled_owned()).await.map_err(Into::into)
    }) {
        eprintln!("base-exoware-archive-reader failed: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
