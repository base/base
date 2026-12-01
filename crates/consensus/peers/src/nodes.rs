//! Bootnodes for consensus network discovery.

use base_common_chains::ChainConfig;
use derive_more::Deref;

use crate::{BootNode, BootNodeParseError};

/// Bootnodes for Base.
#[derive(Debug, Clone, Deref, PartialEq, Eq, Default, derive_more::From)]
pub struct BootNodes(pub Vec<BootNode>);

impl TryFrom<&ChainConfig> for BootNodes {
    type Error = BootNodeParseError;

    fn try_from(config: &ChainConfig) -> Result<Self, Self::Error> {
        config
            .bootnodes
            .consensus
            .iter()
            .map(|raw| BootNode::parse_bootnode(raw))
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
    }
}

impl BootNodes {
    /// Returns the bootnodes for the given chain id.
    ///
    /// If the chain id is not recognized, no bootnodes are returned.
    pub fn from_chain_id(id: u64) -> Self {
        ChainConfig::by_chain_id(id)
            .map(|c| Self::try_from(c).expect("hardcoded bootnode should parse"))
            .unwrap_or_default()
    }

    /// Returns the bootnodes for the mainnet.
    pub fn mainnet() -> Self {
        Self::try_from(ChainConfig::mainnet()).expect("hardcoded bootnode should parse")
    }

    /// Returns the bootnodes for the testnet.
    pub fn testnet() -> Self {
        Self::try_from(ChainConfig::sepolia()).expect("hardcoded bootnode should parse")
    }
}

#[cfg(test)]
mod tests {
    use base_common_chains::ChainConfig;

    use super::*;

    #[test]
    fn test_parse_raw_bootnodes() {
        for cfg in [ChainConfig::mainnet(), ChainConfig::sepolia(), ChainConfig::zeronet()] {
            for raw in cfg.bootnodes.execution.iter().chain(cfg.bootnodes.consensus.iter()) {
                BootNode::parse_bootnode(raw).expect("hardcoded bootnode should parse");
            }
        }
    }

    #[test]
    fn test_bootnodes_from_chain_id() {
        // `BootNodes::from_chain_id` returns CL bootnodes only.
        let mainnet = BootNodes::from_chain_id(ChainConfig::mainnet().chain_id);
        assert_eq!(mainnet.len(), 5);

        let testnet = BootNodes::from_chain_id(ChainConfig::sepolia().chain_id);
        assert_eq!(testnet.len(), 2);

        let zeronet = BootNodes::from_chain_id(ChainConfig::zeronet().chain_id);
        assert_eq!(zeronet.len(), 1);

        let unknown = BootNodes::from_chain_id(0);
        assert!(unknown.is_empty());
    }
}
