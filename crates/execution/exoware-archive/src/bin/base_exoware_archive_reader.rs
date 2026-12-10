//! Thin CLI entrypoint for the standalone Exoware archive reader server.

use base_exoware_archive::ArchiveServerArgs;
use clap::Parser;

#[tokio::main]
async fn main() {
    let args = ArchiveServerArgs::parse();
    if let Err(err) = args.run().await {
        eprintln!("base-exoware-archive-reader failed: {err}");
        std::process::exit(1);
    }
}
