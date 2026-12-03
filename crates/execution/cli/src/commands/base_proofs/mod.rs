//! Base Proofs management commands

use std::sync::Arc;

use base_common_consensus::BasePrimitives;
use base_execution_chainspec::BaseChainSpec;
use clap::{Parser, Subcommand};
use reth_cli::chainspec::ChainSpecParser;
use reth_cli_commands::common::CliNodeTypes;
use reth_node_metrics::recorder::install_prometheus_recorder;

pub mod init;
pub mod prune;
pub mod unwind;

/// `base-node base-proofs` command
#[derive(Debug, Parser)]
pub struct Command<C: ChainSpecParser> {
    #[command(subcommand)]
    command: Subcommands<C>,
}

impl<C: ChainSpecParser<ChainSpec = BaseChainSpec>> Command<C> {
    /// Execute `base-proofs` command
    pub async fn execute<N: CliNodeTypes<ChainSpec = C::ChainSpec, Primitives = BasePrimitives>>(
        self,
        runtime: reth_tasks::Runtime,
    ) -> eyre::Result<()> {
        // Histogram buckets are append-only until upkeep drains them. The node drains them from
        // its metrics endpoint, which these subcommands never start.
        install_prometheus_recorder().spawn_upkeep();

        match self.command {
            Subcommands::Init(cmd) => cmd.execute::<N>(runtime.clone()).await,
            Subcommands::Prune(cmd) => cmd.execute::<N>(runtime.clone()).await,
            Subcommands::Unwind(cmd) => cmd.execute::<N>(runtime).await,
        }
    }
}

impl<C: ChainSpecParser> Command<C> {
    /// Returns the underlying chain being used to run this command
    pub const fn chain_spec(&self) -> Option<&Arc<C::ChainSpec>> {
        match &self.command {
            Subcommands::Init(cmd) => cmd.chain_spec(),
            Subcommands::Prune(cmd) => cmd.chain_spec(),
            Subcommands::Unwind(cmd) => cmd.chain_spec(),
        }
    }
}

/// `base-node base-proofs` subcommands
#[derive(Debug, Subcommand)]
pub enum Subcommands<C: ChainSpecParser> {
    /// Initialize the proofs storage with the current state of the chain
    #[command(name = "init")]
    Init(init::InitCommand<C>),
    /// Prune old proof history to reclaim space
    #[command(name = "prune")]
    Prune(prune::PruneCommand<C>),
    /// Unwind the proofs storage to a specific block
    #[command(name = "unwind")]
    Unwind(unwind::UnwindCommand<C>),
}
