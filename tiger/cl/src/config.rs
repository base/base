//! The embedded CL's options, named as base-consensus names them (crates/consensus/cli), with
//! their environment variables.

use std::{path::PathBuf, sync::Arc, time::Duration};

use base_common_genesis::RollupConfig;

use crate::{UpgradeSchedule, UpgradeSignalArgs, UpgradeSignalMode, UpgradeSignalTag};

/// Base mainnet's rollup config, as base-consensus's built-in chain config serializes it.
pub const ROLLUP_8453: &str = include_str!("../res/rollup-8453.json");
/// Base Sepolia's rollup config.
pub const ROLLUP_84532: &str = include_str!("../res/rollup-84532.json");
/// Ethereum mainnet's chain config (base-consensus's `L1_CONFIGS`).
pub const L1_1: &str = include_str!("../res/l1-1.json");
/// Sepolia's chain config.
pub const L1_11155111: &str = include_str!("../res/l1-11155111.json");

/// base-consensus's L1 head poll interval (`HEAD_STREAM_POLL_INTERVAL`).
pub const HEAD_POLL_INTERVAL: Duration = Duration::from_secs(4);

/// The embedded CL's configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// The rollup config.
    pub rollup: Arc<RollupConfig>,
    /// The L1 chain config.
    pub l1_chain: Arc<alloy_genesis::ChainConfig>,
    /// `--l1-eth-rpc` (`--l1`).
    pub l1_rpc: String,
    /// `--l1-beacon` (`--l1.beacon`).
    pub l1_beacon: String,
    /// `--l1-slot-duration-override`.
    pub l1_slot_duration_override: Option<u64>,
    /// `--l1.rpc-timeout-ms`.
    pub l1_rpc_timeout: Duration,
    /// `--l1.verifier-confs`.
    pub verifier_confs: u64,
    /// `--l1.finalized-poll-interval-ms`, or base-consensus's default for the L1 chain.
    pub finalized_poll_interval: Duration,
    /// `--safedb.path`; the safe-head database is off without it, as in base-consensus.
    pub safedb_path: Option<PathBuf>,
    /// `--p2p.unsafe.block.signer`: the signer when L1 and the built-in config have none.
    pub unsafe_block_signer: Option<alloy_primitives::Address>,
    /// The `--upgrade-signal.*` flags.
    pub upgrade_signal: UpgradeSignalArgs,
    /// The arguments this parser does not own (RPC and p2p flags), for their own parsers.
    pub rest: Vec<String>,
}

/// base-consensus's finalized poll interval for an L1 chain (`default_finalized_poll_interval`).
pub const fn default_finalized_poll_interval(l1_chain_id: u64) -> Duration {
    match l1_chain_id {
        1 | 11_155_111 => Duration::from_secs(384),
        900 => Duration::from_secs(2),
        _ => Duration::from_secs(60),
    }
}

fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|error| format!("failed to open config file {path}: {error}"))
}

impl Config {
    /// Parses the CL's flags (and their environment variables) from `args`; flags it does not
    /// know are kept in [`Self::rest`].
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut values: Vec<(&'static str, String)> = Vec::new();
        let mut rest = Vec::new();
        // (flag names, key); every flag takes a value.
        const FLAGS: &[(&[&str], &str)] = &[
            (&["--chain", "-n"], "chain"),
            (&["--l2-config-file", "--rollup-cfg"], "l2-config"),
            (&["--l1-config-file", "--rollup-l1-cfg"], "l1-config"),
            (&["--l1-eth-rpc", "--l1"], "l1"),
            (&["--l1-beacon", "--l1.beacon"], "beacon"),
            (&["--l1-slot-duration-override", "--l1.slot-duration-override"], "slot"),
            (&["--l1.rpc-timeout-ms"], "timeout"),
            (&["--l1.verifier-confs"], "confs"),
            (&["--l1.finalized-poll-interval-ms"], "finalized-poll"),
            (&["--safedb.path"], "safedb"),
            (&["--p2p.unsafe.block.signer"], "signer"),
            (&["--upgrade-signal.contract"], "upgrade-contract"),
            (&["--upgrade-signal.mode"], "upgrade-mode"),
            (&["--upgrade-signal.l1-block-tag"], "upgrade-tag"),
            (&["--upgrade-signal.l1-rpc"], "upgrade-l1-rpc"),
        ];
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (arg.as_str(), None),
            };
            let Some(&(_, key)) = FLAGS.iter().find(|(names, _)| names.contains(&name)) else {
                rest.push(arg.clone());
                i += 1;
                continue;
            };
            let value = match inline {
                Some(value) => value,
                None => {
                    i += 1;
                    args.get(i).cloned().ok_or_else(|| format!("{name} needs a value"))?
                }
            };
            values.push((key, value));
            i += 1;
        }
        let env = |key: &str, var: &str| -> Option<String> {
            values
                .iter()
                .rev()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone())
                .or_else(|| std::env::var(var).ok())
        };
        let parse_u64 = |key: &str, var: &str| -> Result<Option<u64>, String> {
            env(key, var).map(|v| v.parse::<u64>().map_err(|e| format!("{key}: {e}"))).transpose()
        };

        // The L1 upgrade signal. metrics-only leaves the built-in schedule in force; startup-apply
        // reads the L1 schedule once before startup (`Config::read_startup_upgrade_schedule`);
        // runtime-admin, which re-applies it live, is not implemented and refuses to start.
        let mut upgrade_signal = UpgradeSignalArgs::default();
        if let Some(contract) = env("upgrade-contract", "BASE_NODE_UPGRADE_SIGNAL_CONTRACT") {
            upgrade_signal.contract = Some(
                contract
                    .parse::<alloy_primitives::Address>()
                    .map_err(|e| format!("--upgrade-signal.contract: {e}"))?,
            );
        }
        upgrade_signal.mode = match env("upgrade-mode", "BASE_NODE_UPGRADE_SIGNAL_MODE").as_deref() {
            None | Some("metrics-only") => UpgradeSignalMode::MetricsOnly,
            Some("startup-apply") => UpgradeSignalMode::StartupApply,
            Some(mode @ "runtime-admin") => {
                return Err(format!(
                    "--upgrade-signal.mode {mode} is not supported: tiger applies the L1 upgrade schedule only \
                     at startup (startup-apply) or runs the built-in schedule (metrics-only)"
                ));
            }
            Some(mode) => {
                return Err(format!(
                    "--upgrade-signal.mode: invalid value '{mode}' [possible values: metrics-only, \
                     startup-apply, runtime-admin]"
                ));
            }
        };
        upgrade_signal.tag = match env("upgrade-tag", "BASE_NODE_UPGRADE_SIGNAL_L1_BLOCK_TAG").as_deref() {
            None | Some("finalized") => UpgradeSignalTag::Finalized,
            Some("safe") => UpgradeSignalTag::Safe,
            Some("latest") => UpgradeSignalTag::Latest,
            Some(tag) => {
                return Err(format!(
                    "--upgrade-signal.l1-block-tag: invalid value '{tag}' [possible values: finalized, safe, latest]"
                ));
            }
        };

        let chain = parse_u64("chain", "BASE_NODE_NETWORK")?.unwrap_or(8453);
        let rollup: RollupConfig = match env("l2-config", "BASE_NODE_ROLLUP_CONFIG") {
            Some(path) => serde_json::from_str(&read(&path)?)
                .map_err(|error| format!("failed to parse config: {error}"))?,
            None => {
                let json = match chain {
                    8453 => ROLLUP_8453,
                    84532 => ROLLUP_84532,
                    _ => return Err(format!("failed to find config for chain ID {chain}")),
                };
                serde_json::from_str(json).expect("built-in rollup config parses")
            }
        };
        let l1_chain: alloy_genesis::ChainConfig = match env("l1-config", "BASE_NODE_L1_CHAIN_CONFIG") {
            Some(path) => serde_json::from_str(&read(&path)?)
                .map_err(|error| format!("failed to parse config: {error}"))?,
            None => {
                let json = match rollup.l1_chain_id {
                    1 => L1_1,
                    11_155_111 => L1_11155111,
                    id => return Err(format!("failed to find config for chain ID {id}")),
                };
                serde_json::from_str(json).expect("built-in L1 config parses")
            }
        };
        upgrade_signal.apply_chain_default(rollup.l2_chain_id.id());
        upgrade_signal.l1_rpc = env("upgrade-l1-rpc", "BASE_NODE_UPGRADE_SIGNAL_L1_RPC");
        let l1_rpc = env("l1", "BASE_NODE_L1_ETH_RPC").ok_or("--l1-eth-rpc is required")?;
        let l1_beacon = env("beacon", "BASE_NODE_L1_BEACON").ok_or("--l1-beacon is required")?;
        let finalized_poll_interval = parse_u64("finalized-poll", "BASE_NODE_FINALIZED_POLL_INTERVAL_MS")?
            .map(Duration::from_millis)
            .unwrap_or_else(|| default_finalized_poll_interval(rollup.l1_chain_id));
        Ok(Self {
            rollup: Arc::new(rollup),
            l1_chain: Arc::new(l1_chain),
            l1_rpc,
            l1_beacon,
            l1_slot_duration_override: parse_u64("slot", "BASE_NODE_L1_SLOT_DURATION_OVERRIDE")?,
            l1_rpc_timeout: Duration::from_millis(
                parse_u64("timeout", "BASE_NODE_L1_RPC_TIMEOUT_MS")?.unwrap_or(10_000),
            ),
            verifier_confs: parse_u64("confs", "BASE_NODE_VERIFIER_L1_CONFS")?.unwrap_or(0),
            finalized_poll_interval,
            safedb_path: env("safedb", "BASE_NODE_SAFEDB_PATH").map(PathBuf::from),
            unsafe_block_signer: env("signer", "BASE_NODE_P2P_UNSAFE_BLOCK_SIGNER")
                .map(|v| v.parse().map_err(|e| format!("--p2p.unsafe.block.signer: {e}")))
                .transpose()?,
            upgrade_signal,
            rest,
        })
    }

    /// With `--upgrade-signal.mode startup-apply`, reads the L1 upgrade schedule (retrying until
    /// L1 answers with a non-empty schedule) and checks it; none in other modes. The caller
    /// applies it with [`Self::apply_upgrade_schedule`] and to the EL before either starts.
    pub fn read_startup_upgrade_schedule(&self) -> Result<Option<UpgradeSchedule>, String> {
        if self.upgrade_signal.mode != UpgradeSignalMode::StartupApply {
            return Ok(None);
        }
        let Some(contract) = self.upgrade_signal.contract else { return Ok(None) };
        let l1_rpc = self.upgrade_signal.l1_rpc.as_deref().unwrap_or(&self.l1_rpc);
        let l1 = crate::L1Client::new(l1_rpc, &self.l1_beacon)?;
        UpgradeSchedule::read_startup(&l1, contract, self.upgrade_signal.tag).map(Some)
    }

    /// Applies an upgrade schedule to the rollup config.
    pub fn apply_upgrade_schedule(&mut self, schedule: &UpgradeSchedule) {
        let (applied, cleared, ignored) = schedule.apply_to_rollup(Arc::make_mut(&mut self.rollup));
        eprintln!(
            "tiger-cl: upgrade signal: rollup config applied={applied} cleared={cleared} ignored={ignored} l1_block={}",
            schedule.l1_block_number
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_configs_parse_and_flags_split() {
        let args: Vec<String> = [
            "--l1",
            "http://l1",
            "--l1-beacon=http://beacon",
            "--l1.verifier-confs",
            "4",
            "--rpc.port",
            "9545",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let config = Config::parse(&args).unwrap();
        assert_eq!(config.rollup.l2_chain_id.id(), 8453);
        assert_eq!(config.l1_chain.chain_id, 1);
        assert_eq!(config.verifier_confs, 4);
        assert_eq!(config.finalized_poll_interval, Duration::from_secs(384));
        assert_eq!(config.rest, vec!["--rpc.port".to_string(), "9545".to_string()]);
        let sepolia: RollupConfig = serde_json::from_str(ROLLUP_84532).unwrap();
        assert_eq!(sepolia.l1_chain_id, 11_155_111);
    }

    #[test]
    fn upgrade_signal_modes() {
        let args = |extra: &[&str]| -> Vec<String> {
            ["--l1", "http://l1", "--l1-beacon", "http://beacon"]
                .iter()
                .chain(extra)
                .map(|s| s.to_string())
                .collect()
        };
        let config = Config::parse(&args(&[
            "--upgrade-signal.mode",
            "metrics-only",
            "--upgrade-signal.l1-block-tag=safe",
            "--upgrade-signal.contract",
            "0x7480Afc8D99a5c645c247dB5A1e4a4f440e6e095",
        ]))
        .unwrap();
        assert!(config.rest.is_empty());
        assert_eq!(config.upgrade_signal.tag, UpgradeSignalTag::Safe);
        // The mainnet contract is the default; startup-apply is accepted, runtime-admin is not.
        let config = Config::parse(&args(&["--upgrade-signal.mode", "startup-apply"])).unwrap();
        assert_eq!(config.upgrade_signal.mode, UpgradeSignalMode::StartupApply);
        assert!(config.upgrade_signal.contract.is_some());
        let error = Config::parse(&args(&["--upgrade-signal.mode", "runtime-admin"])).unwrap_err();
        assert!(error.contains("not supported"), "{error}");
        assert!(Config::parse(&args(&["--upgrade-signal.mode=apply"])).is_err());
    }
}
