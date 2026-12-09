use std::{
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};

use alloy_chains::Chain;
use base_common_chains::ChainConfig;
use base_consensus_cli::ConsensusChainArgs;
use base_execution_chainspec::BaseChainSpec;
use eyre::WrapErr;
use serde::{Deserialize, Serialize};

/// Prefix for chain configuration environment variables.
pub(crate) const BASE_CHAIN_ENV_PREFIX: &str = "BASE_CHAIN_";

/// Chain selection for `--chain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChainArg {
    /// Use one of the built-in static chains, identified by its Base network
    /// selector (`mainnet`, `sepolia`, `zeronet`, `dev`). Legacy namespaced
    /// names (`base`, `base-sepolia`, `base-zeronet`) are accepted for backwards
    /// compatibility and normalized to the selector.
    BuiltIn(String),
    /// Load chain settings from a TOML file.
    File(PathBuf),
}

impl Default for ChainArg {
    fn default() -> Self {
        Self::BuiltIn("mainnet".to_owned())
    }
}

impl FromStr for ChainArg {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let selector = value.to_ascii_lowercase();
        // Accept both the Base-centric selectors (`mainnet`/`sepolia`/`zeronet`/
        // `dev`) and the legacy namespaced names (`base`/`base-sepolia`/
        // `base-zeronet`/`dev`) used by the former split `base-reth-node`,
        // normalizing either to the canonical selector so the rest of the
        // pipeline only ever sees a selector. Anything unrecognized is treated as
        // a path to a TOML chain config file.
        Ok(ChainConfig::by_any_name(&selector)
            .and_then(ChainConfig::base_chain_selector)
            .map_or_else(
                || Self::File(PathBuf::from(value)),
                |selector| Self::BuiltIn(selector.to_owned()),
            ))
    }
}

/// The resolved chain config used by the `base` binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ResolvedChainConfig {
    /// Human-readable chain name.
    pub(crate) name: String,
    /// L2 chain ID.
    pub(crate) l2_chain_id: u64,
    /// L1 chain ID.
    pub(crate) l1_chain_id: u64,
}

impl ResolvedChainConfig {
    /// Returns the execution chainspec for this chain.
    pub(crate) fn execution_chain_spec(&self) -> eyre::Result<Arc<BaseChainSpec>> {
        let config = ChainConfig::by_chain_id(self.l2_chain_id).ok_or_else(|| {
            eyre::eyre!("no built-in execution chainspec for L2 chain ID {}", self.l2_chain_id)
        })?;
        Ok(Arc::new(BaseChainSpec::try_from(config)?))
    }

    /// Returns the consensus chain arguments for this chain.
    pub(crate) fn consensus_chain_args(&self) -> ConsensusChainArgs {
        ConsensusChainArgs { l2_chain_id: Chain::from(self.l2_chain_id) }
    }
}

/// Resolves a chain selection into a concrete config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChainResolver {
    /// The requested chain input.
    pub(crate) chain: ChainArg,
    /// Whether the chain was explicitly supplied through CLI args or env.
    pub(crate) chain_explicitly_set: bool,
}

impl ChainResolver {
    /// Creates a new chain resolver.
    pub(crate) fn new(chain: Option<ChainArg>) -> Self {
        let chain_explicitly_set = chain.is_some();
        Self { chain: chain.unwrap_or_default(), chain_explicitly_set }
    }

    /// Rejects top-level chain selectors for commands that manage their own chain configuration.
    pub(crate) fn reject_for_reth_command(&self, command: &str) -> eyre::Result<()> {
        if !self.chain_explicitly_set {
            return Ok(());
        }

        eyre::bail!(
            "`base --chain`/`BASE_CHAIN` only applies to integrated node commands; `{command}` manages its own chain configuration"
        );
    }

    /// Resolves the configured chain input using process environment variables.
    pub(crate) fn resolve(&self) -> eyre::Result<ResolvedChainConfig> {
        let env = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
        self.resolve_with_env(env)
    }

    /// Resolves the configured chain input using the supplied environment variables.
    pub(crate) fn resolve_with_env<I, K, V>(&self, env: I) -> eyre::Result<ResolvedChainConfig>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        match &self.chain {
            ChainArg::BuiltIn(chain) => {
                let config = ChainConfig::from_base_chain(chain)
                    .ok_or_else(|| eyre::eyre!("unknown built-in chain `{chain}`"))?;
                let mut partial = PartialChainConfig {
                    name: Some(chain.clone()),
                    l2_chain_id: Some(config.chain_id),
                    l1_chain_id: Some(config.l1_chain_id),
                };
                partial.apply_env(env).and_then(|()| partial.into_resolved()).wrap_err_with(|| {
                    format!("failed to resolve chain config for built-in chain `{chain}`")
                })
            }
            ChainArg::File(path) => Self::resolve_file_with_env(path, env),
        }
    }

    /// Resolves a chain config from a TOML file using the supplied environment variables.
    pub(crate) fn resolve_file_with_env<I, K, V>(
        path: &Path,
        env: I,
    ) -> eyre::Result<ResolvedChainConfig>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        (|| -> eyre::Result<ResolvedChainConfig> {
            let contents = std::fs::read_to_string(path)?;
            let mut partial: PartialChainConfig = toml::from_str(&contents)?;
            partial.apply_env(env)?;
            partial.into_resolved()
        })()
        .wrap_err_with(|| format!("failed to resolve chain config from {}", path.display()))
    }
}

/// Partially populated chain config before applying environment overrides.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct PartialChainConfig {
    /// Human-readable chain name.
    pub(crate) name: Option<String>,
    /// L2 chain ID.
    pub(crate) l2_chain_id: Option<u64>,
    /// L1 chain ID.
    pub(crate) l1_chain_id: Option<u64>,
}

impl PartialChainConfig {
    /// Applies `BASE_CHAIN_*` environment variable overrides.
    pub(crate) fn apply_env<I, K, V>(&mut self, env: I) -> eyre::Result<()>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        for (key, value) in env {
            let key = key.as_ref();
            let Some(suffix) = key.get(..BASE_CHAIN_ENV_PREFIX.len()).and_then(|prefix| {
                prefix
                    .eq_ignore_ascii_case(BASE_CHAIN_ENV_PREFIX)
                    .then(|| &key[BASE_CHAIN_ENV_PREFIX.len()..])
            }) else {
                continue;
            };
            let value = value.as_ref();
            if suffix.eq_ignore_ascii_case("name") {
                self.name = Some(value.to_owned());
            } else if suffix.eq_ignore_ascii_case("l2_chain_id") {
                self.l2_chain_id = Some(
                    value
                        .parse::<u64>()
                        .wrap_err_with(|| format!("invalid integer for `{key}`: `{value}`"))?,
                );
            } else if suffix.eq_ignore_ascii_case("l1_chain_id") {
                self.l1_chain_id = Some(
                    value
                        .parse::<u64>()
                        .wrap_err_with(|| format!("invalid integer for `{key}`: `{value}`"))?,
                );
            }
        }
        Ok(())
    }

    /// Finalizes the partial config into a [`ResolvedChainConfig`].
    pub(crate) fn into_resolved(self) -> eyre::Result<ResolvedChainConfig> {
        Ok(ResolvedChainConfig {
            name: self.name.ok_or_else(|| eyre::eyre!("missing field `name`"))?,
            l2_chain_id: self
                .l2_chain_id
                .ok_or_else(|| eyre::eyre!("missing field `l2_chain_id`"))?,
            l1_chain_id: self
                .l1_chain_id
                .ok_or_else(|| eyre::eyre!("missing field `l1_chain_id`"))?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY_ENV: [(&str, &str); 0] = [];

    #[test]
    fn resolves_mainnet_builtin() {
        let resolved = ChainResolver::new(Some(ChainArg::BuiltIn("mainnet".to_owned())))
            .resolve_with_env(EMPTY_ENV)
            .unwrap();

        assert_eq!(resolved.name, "mainnet");
        assert_eq!(resolved.l2_chain_id, 8453);
        assert_eq!(resolved.l1_chain_id, 1);
    }

    #[test]
    fn resolves_sepolia_builtin() {
        let resolved = ChainResolver::new(Some(ChainArg::BuiltIn("sepolia".to_owned())))
            .resolve_with_env(EMPTY_ENV)
            .unwrap();

        assert_eq!(resolved.name, "sepolia");
        assert_eq!(resolved.l2_chain_id, 84532);
        assert_eq!(resolved.l1_chain_id, 11155111);
    }

    #[test]
    fn resolves_zeronet_builtin() {
        let resolved = ChainResolver::new(Some(ChainArg::BuiltIn("zeronet".to_owned())))
            .resolve_with_env(EMPTY_ENV)
            .unwrap();

        assert_eq!(resolved.name, "zeronet");
        assert_eq!(resolved.l2_chain_id, 763360);
    }

    #[test]
    fn resolves_dev_builtin() {
        let resolved = ChainResolver::new(Some(ChainArg::BuiltIn("dev".to_owned())))
            .resolve_with_env(EMPTY_ENV)
            .unwrap();

        assert_eq!(resolved.name, "dev");
        assert_eq!(resolved.l2_chain_id, 84538453);
        assert_eq!(resolved.l1_chain_id, 1337);
    }

    #[test]
    fn from_str_normalizes_legacy_names_to_selectors() {
        // Legacy namespaced names (the former `base-reth-node` `--chain` surface)
        // normalize to the Base-centric selectors.
        assert_eq!("base".parse::<ChainArg>().unwrap(), ChainArg::BuiltIn("mainnet".to_owned()));
        assert_eq!(
            "base-sepolia".parse::<ChainArg>().unwrap(),
            ChainArg::BuiltIn("sepolia".to_owned())
        );
        assert_eq!(
            "base-zeronet".parse::<ChainArg>().unwrap(),
            ChainArg::BuiltIn("zeronet".to_owned())
        );

        // Base-centric selectors keep resolving as before.
        assert_eq!("mainnet".parse::<ChainArg>().unwrap(), ChainArg::BuiltIn("mainnet".to_owned()));

        // Matching is case-insensitive.
        assert_eq!("BASE".parse::<ChainArg>().unwrap(), ChainArg::BuiltIn("mainnet".to_owned()));

        // Unrecognized values are still treated as TOML file paths.
        assert_eq!(
            "./chain.toml".parse::<ChainArg>().unwrap(),
            ChainArg::File(PathBuf::from("./chain.toml"))
        );
    }

    #[test]
    fn resolves_legacy_base_name_to_mainnet() {
        let chain: ChainArg = "base".parse().unwrap();
        let resolved = ChainResolver::new(Some(chain)).resolve_with_env(EMPTY_ENV).unwrap();

        assert_eq!(resolved.name, "mainnet");
        assert_eq!(resolved.l2_chain_id, 8453);
        assert_eq!(resolved.l1_chain_id, 1);
    }

    #[test]
    fn resolves_custom_toml_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chain.toml");
        std::fs::write(
            &path,
            "name = \"custom-chain\"\nl2_chain_id = 999\nl1_chain_id = 11155111\n",
        )
        .unwrap();

        let resolved = ChainResolver::resolve_file_with_env(&path, EMPTY_ENV).unwrap();

        assert_eq!(resolved.name, "custom-chain");
        assert_eq!(resolved.l2_chain_id, 999);
        assert_eq!(resolved.l1_chain_id, 11155111);
    }

    #[test]
    fn env_overrides_builtin_config() {
        let resolved = ChainResolver::new(Some(ChainArg::BuiltIn("dev".to_owned())))
            .resolve_with_env([
                ("BASE_CHAIN_NAME", "custom-dev"),
                ("base_chain_l2_chain_id", "42"),
                ("BASE_CHAIN_L1_CHAIN_ID", "7"),
                ("BASE_CHAIN_IGNORED", "value"),
            ])
            .unwrap();

        assert_eq!(resolved.name, "custom-dev");
        assert_eq!(resolved.l2_chain_id, 42);
        assert_eq!(resolved.l1_chain_id, 7);
    }

    #[test]
    fn env_completes_and_overrides_toml_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chain.toml");
        std::fs::write(&path, "name = \"from-toml\"\nl1_chain_id = 1\n").unwrap();

        let resolved = ChainResolver::resolve_file_with_env(
            &path,
            [("BASE_CHAIN_L2_CHAIN_ID", "999"), ("BASE_CHAIN_NAME", "from-env")],
        )
        .unwrap();

        assert_eq!(resolved.name, "from-env");
        assert_eq!(resolved.l2_chain_id, 999);
        assert_eq!(resolved.l1_chain_id, 1);
    }

    #[test]
    fn rejects_invalid_env_chain_id() {
        let err = ChainResolver::new(Some(ChainArg::BuiltIn("dev".to_owned())))
            .resolve_with_env([("BASE_CHAIN_L2_CHAIN_ID", "not-a-number")])
            .unwrap_err();
        assert!(
            err.to_string().contains("failed to resolve chain config for built-in chain `dev`")
        );
    }

    #[test]
    fn rejects_missing_toml_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chain.toml");
        std::fs::write(&path, "name = \"incomplete\"\nl1_chain_id = 1\n").unwrap();

        let err = ChainResolver::resolve_file_with_env(&path, EMPTY_ENV).unwrap_err();
        assert!(err.to_string().contains("failed to resolve chain config from"));
    }
}
