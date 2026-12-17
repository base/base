//! Base bootnode plus upstream P2P commands, including their download retry policy.

use std::sync::Arc;

use base_execution_chainspec::BaseChainSpec;
use clap::{ArgMatches, Args, FromArgMatches};
use reth_cli_commands::{common::CliNodeTypes, p2p};

use crate::chainspec::BaseChainSpecParser;

pub mod bootnode;

/// P2P debugging utilities.
#[derive(Debug)]
pub enum Command {
    /// Discovery-only bootnode using Base's protocol identity and NAT handling.
    Bootnode(Box<bootnode::Command>),
    /// All other commands use Reth's native parser and implementation.
    Upstream(Box<p2p::Command<BaseChainSpecParser>>),
}

impl Args for Command {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        p2p::Command::<BaseChainSpecParser>::augment_args(cmd).mut_subcommand("bootnode", |_| {
            bootnode::Command::augment_args(clap::Command::new("bootnode"))
        })
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        p2p::Command::<BaseChainSpecParser>::augment_args_for_update(cmd)
            .mut_subcommand("bootnode", |_| {
                bootnode::Command::augment_args_for_update(clap::Command::new("bootnode"))
            })
    }
}

impl FromArgMatches for Command {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        if let Some(args) = matches.subcommand_matches("bootnode") {
            return bootnode::Command::from_arg_matches(args).map(Box::new).map(Self::Bootnode);
        }
        p2p::Command::from_arg_matches(matches).map(Box::new).map(Self::Upstream)
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        match (self, matches.subcommand_matches("bootnode")) {
            (Self::Bootnode(cmd), Some(args)) => cmd.update_from_arg_matches(args),
            (Self::Upstream(cmd), None) => cmd.update_from_arg_matches(matches),
            (cmd, _) => {
                *cmd = Self::from_arg_matches(matches)?;
                Ok(())
            }
        }
    }
}

impl Command {
    /// Execute the selected P2P command.
    pub async fn execute<N: CliNodeTypes<ChainSpec = BaseChainSpec>>(self) -> eyre::Result<()> {
        match self {
            Self::Bootnode(command) => command.execute().await,
            Self::Upstream(command) => command.execute::<N>().await,
        }
    }

    /// Returns the chain spec embedded in a download command.
    pub fn chain_spec(&self) -> Option<&Arc<BaseChainSpec>> {
        match self {
            Self::Bootnode(_) => None,
            Self::Upstream(command) => command.chain_spec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_bootnode_and_reth_download_options_coexist() {
        let parser = Command::augment_args(clap::Command::new("p2p"));
        let args = parser
            .clone()
            .try_get_matches_from(["p2p", "bootnode", "--v5", "--v5-addr", "127.0.0.1:9123"])
            .unwrap();
        let Command::Bootnode(cmd) = Command::from_arg_matches(&args).unwrap() else {
            panic!("expected Base bootnode");
        };
        assert!(cmd.v5);
        assert_eq!(cmd.v5_addr.port(), 9123);
        let args = parser.try_get_matches_from(["p2p", "header", "--retries", "2", "1"]).unwrap();
        assert!(Command::from_arg_matches(&args).unwrap().chain_spec().is_some());
    }
}
