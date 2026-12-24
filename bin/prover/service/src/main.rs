#![doc = include_str!("../README.md")]
#![doc(issue_tracker_base_url = "https://github.com/base/base/issues/")]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

use serde as _;

mod cli;

fn main() {
    let _ = base_cli_utils::DefaultTraceValues::default()
        .with_service_name("base-prover-service")
        .try_init();
    base_cli_utils::init_common!();
    if let Err(err) = cli::ParsedCli::run_from_args(std::env::args_os()) {
        eprintln!("Error: {err:?}");
        std::process::exit(1);
    }
}
