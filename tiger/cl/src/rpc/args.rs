//! The RPC server's flags, with base-consensus's names, defaults and environment variables
//! (crates/consensus/cli/src/rpc.rs, `EmbeddedRpcArgs`), parsed by hand like tiger's other
//! flags.

use std::{
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    time::Duration,
};

/// The `--rpc.*` flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcArgs {
    /// `--rpc.disabled`: no RPC server.
    pub disabled: bool,
    /// `--rpc.no-restart`: accepted for compatibility; tiger's server does not stop on its own.
    pub no_restart: bool,
    /// `--rpc.addr` (default 0.0.0.0).
    pub addr: IpAddr,
    /// `--rpc.port` (default 9545).
    pub port: u16,
    /// `--rpc.enable-admin`: serve the `admin_*` methods.
    pub enable_admin: bool,
    /// `--rpc.admin-state`: accepted for compatibility; a validator's admin methods change no
    /// state to persist.
    pub admin_state: Option<PathBuf>,
    /// `--rpc.timeout` in seconds (default 60).
    pub timeout: Duration,
    /// `--rpc.max-concurrent` (default 1024): requests (here, connections) served at once.
    pub max_concurrent: usize,
    /// `--rpc.execution-forwarding-endpoint`: where methods this server does not serve go.
    pub execution_forwarding_endpoint: Option<String>,
}

impl Default for RpcArgs {
    fn default() -> Self {
        Self {
            disabled: false,
            no_restart: false,
            addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 9545,
            enable_admin: false,
            admin_state: None,
            timeout: Duration::from_secs(60),
            max_concurrent: 1024,
            execution_forwarding_endpoint: None,
        }
    }
}

/// Each flag and the environment variable base-consensus also reads it from.
const FLAGS: [(&str, &str); 11] = [
    ("rpc.disabled", "BASE_NODE_RPC_DISABLED"),
    ("rpc.no-restart", "BASE_NODE_RPC_NO_RESTART"),
    ("rpc.addr", "BASE_NODE_RPC_ADDR"),
    ("rpc.port", "BASE_NODE_RPC_PORT"),
    ("rpc.enable-admin", "BASE_NODE_RPC_ENABLE_ADMIN"),
    ("rpc.admin-state", "BASE_NODE_RPC_ADMIN_STATE"),
    ("rpc.ws-enabled", "BASE_NODE_RPC_WS_ENABLED"),
    ("rpc.dev-enabled", "BASE_NODE_RPC_DEV_ENABLED"),
    ("rpc.timeout", "BASE_NODE_RPC_TIMEOUT"),
    ("rpc.max-concurrent", "BASE_NODE_RPC_MAX_CONCURRENT"),
    ("rpc.execution-forwarding-endpoint", "BASE_NODE_RPC_EXECUTION_FORWARDING_ENDPOINT"),
];

const BOOLEANS: [&str; 5] = ["rpc.disabled", "rpc.no-restart", "rpc.enable-admin", "rpc.ws-enabled", "rpc.dev-enabled"];

fn parse_bool(name: &str, value: &str) -> Result<bool, String> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("--{name}: expected true or false, got {value:?}")),
    }
}

impl RpcArgs {
    /// The defaults with base-consensus's `BASE_NODE_RPC_*` environment variables applied.
    pub fn from_env() -> Result<Self, String> {
        let mut args = Self::default();
        for (name, variable) in FLAGS {
            if let Ok(value) = std::env::var(variable) {
                args.parse_flag(&format!("--{name}={value}"), &mut std::iter::empty())?;
            }
        }
        Ok(args)
    }

    /// Parses one flag if it is an RPC flag: `--flag value` (the value taken from `args`),
    /// `--flag=value`, or a bare boolean flag. Returns `Ok(false)` for any other flag.
    pub fn parse_flag(&mut self, flag: &str, args: &mut impl Iterator<Item = String>) -> Result<bool, String> {
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (flag, None),
        };
        let Some(name) = name.strip_prefix("--") else { return Ok(false) };
        if !FLAGS.iter().any(|(flag, _)| *flag == name) {
            return Ok(false);
        }
        if BOOLEANS.contains(&name) {
            let value = inline.map_or(Ok(true), |value| parse_bool(name, &value))?;
            match name {
                "rpc.disabled" => self.disabled = value,
                "rpc.no-restart" => self.no_restart = value,
                "rpc.enable-admin" => self.enable_admin = value,
                // base-consensus's WebSocket transport and dev namespace are not served.
                _ if value => return Err(format!("--{name} is not supported by tiger")),
                _ => {}
            }
            return Ok(true);
        }
        let value = match inline {
            Some(value) => value,
            None => args.next().ok_or_else(|| format!("--{name}: missing value"))?,
        };
        let invalid = |what: &str| format!("--{name}: expected {what}, got {value:?}");
        match name {
            "rpc.addr" => self.addr = value.parse().map_err(|_| invalid("an IP address"))?,
            "rpc.port" => self.port = value.parse().map_err(|_| invalid("a port"))?,
            "rpc.admin-state" => self.admin_state = Some(PathBuf::from(value)),
            "rpc.timeout" => self.timeout = Duration::from_secs(value.parse().map_err(|_| invalid("seconds"))?),
            "rpc.max-concurrent" => {
                self.max_concurrent = value.parse().ok().filter(|n| *n > 0).ok_or_else(|| invalid("a positive number"))?;
            }
            _ => self.execution_forwarding_endpoint = Some(value),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Result<RpcArgs, String> {
        let mut args = RpcArgs::default();
        let mut rest = argv.iter().map(|s| s.to_string());
        while let Some(flag) = rest.next() {
            assert!(args.parse_flag(&flag, &mut rest)?, "{flag} not an rpc flag");
        }
        Ok(args)
    }

    #[test]
    fn flags_take_base_consensus_names_and_forms() {
        let args = parse(&[
            "--rpc.addr",
            "127.0.0.1",
            "--rpc.port=19545",
            "--rpc.enable-admin",
            "--rpc.timeout",
            "5",
            "--rpc.max-concurrent=8",
            "--rpc.execution-forwarding-endpoint",
            "http://127.0.0.1:8545",
        ])
        .unwrap();
        assert_eq!(args.addr, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!((args.port, args.enable_admin, args.timeout, args.max_concurrent), (19545, true, Duration::from_secs(5), 8));
        assert_eq!(args.execution_forwarding_endpoint.as_deref(), Some("http://127.0.0.1:8545"));
        assert!(parse(&["--rpc.max-concurrent", "0"]).is_err());
        assert!(parse(&["--rpc.ws-enabled"]).is_err());
        assert!(parse(&["--rpc.port"]).is_err());
        let mut args = RpcArgs::default();
        assert!(!args.parse_flag("--port", &mut std::iter::empty()).unwrap());
    }
}
