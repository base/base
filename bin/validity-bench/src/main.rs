#![doc = include_str!("../README.md")]
#![doc(issue_tracker_base_url = "https://github.com/base/base/issues/")]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

use base_validity_bench::{BenchArgs, ValidityBench};
use clap::Parser;

// The production builder's allocator, so memory and latency match `base-builder`.
#[global_allocator]
static ALLOC: reth_cli_util::allocator::Allocator = reth_cli_util::allocator::new_allocator();

fn main() -> eyre::Result<()> {
    base_reth_cli::init_keccak_cache!();
    base_reth_cli::init_engine!();
    base_reth_cli::init_rpc!();
    let args = BenchArgs::parse();
    ValidityBench::init_tracing();
    let mut bench = ValidityBench::new(args);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let result = runtime.block_on(bench.run()).map(drop);
    // Node tasks hold the database until the runtime stops; only then remove the datadir.
    drop(runtime);
    drop(bench);
    result
}
