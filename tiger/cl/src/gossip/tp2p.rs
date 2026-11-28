use std::{
    fmt,
    net::{SocketAddr, ToSocketAddrs},
    path::PathBuf,
    str::FromStr,
};

use alloy_primitives::hex;
use base_common_genesis::RollupConfig;
use base_tiger_p2p::{Config, Network};
use secp256k1::{PublicKey, SecretKey};

use crate::MAX_GOSSIP_SIZE;

/// Which transports carry unsafe payloads, as base-consensus's `--p2p.tp2p`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tp2pMode {
    /// libp2p only.
    #[default]
    Off,
    /// libp2p and tp2p, bridged: a payload accepted on one is relayed to the other.
    Both,
    /// tp2p only: libp2p is not started.
    Only,
}

impl Tp2pMode {
    /// Whether libp2p runs in this mode.
    pub const fn libp2p(self) -> bool {
        !matches!(self, Self::Only)
    }

    /// Whether tp2p runs in this mode.
    pub const fn tp2p(self) -> bool {
        !matches!(self, Self::Off)
    }
}

impl FromStr for Tp2pMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "off" => Ok(Self::Off),
            "both" => Ok(Self::Both),
            "only" => Ok(Self::Only),
            other => Err(format!("invalid tp2p mode {other:?}, expected off, both or only")),
        }
    }
}

/// A tp2p peer, written `tp2p://<66 hex digit compressed public key>@host:port`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tp2pPeer {
    /// Its static key, which the Noise XK handshake expects.
    pub key: PublicKey,
    /// Where to dial it.
    pub addr: SocketAddr,
}

impl FromStr for Tp2pPeer {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let format = || format!("expected tp2p://<66 hex digit compressed public key>@host:port, got {s:?}");
        let (key, host) =
            s.strip_prefix("tp2p://").and_then(|rest| rest.split_once('@')).ok_or_else(format)?;
        let key = hex::decode(key)
            .ok()
            .and_then(|bytes| PublicKey::from_slice(&bytes).ok())
            .filter(|_| key.len() == 66)
            .ok_or_else(|| format!("invalid tp2p public key {key:?}"))?;
        let addr = host
            .to_socket_addrs()
            .ok()
            .and_then(|mut addrs| addrs.next())
            .ok_or_else(|| format!("invalid tp2p address {host:?}"))?;
        Ok(Self { key, addr })
    }
}

impl fmt::Display for Tp2pPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tp2p://{}@{}", hex::encode(self.key.serialize()), self.addr)
    }
}

/// A resolved tp2p transport configuration (base-consensus `Tp2pConfig`).
#[derive(Debug, Clone)]
pub struct Tp2pConfig {
    /// The TCP address tp2p listens on.
    pub listen: SocketAddr,
    /// The address advertised in the node's signed record.
    pub advertise: Option<SocketAddr>,
    /// Dialed first and redialed whenever disconnected.
    pub bootnodes: Vec<Tp2pPeer>,
    /// Never penalized, banned or refused; dialed like bootnodes.
    pub trusted: Vec<Tp2pPeer>,
    /// The node's static key.
    pub secret: SecretKey,
    /// Where tp2p keeps its anchors and tried peers across restarts.
    pub peers_file: Option<PathBuf>,
}

impl Tp2pConfig {
    /// The tp2p node configuration on `rollup`'s consensus network, exactly as base-consensus's
    /// tp2p transport builds it: chain id, L2 genesis hash, `CONSENSUS` layer, and
    /// [`MAX_GOSSIP_SIZE`] gossip. Trusted peers are dialed like bootnodes.
    pub fn node_config(&self, rollup: &RollupConfig) -> Config {
        let network = Network {
            chain_id: rollup.l2_chain_id.id(),
            genesis: rollup.genesis.l2.hash.0,
            layer: Network::CONSENSUS,
        };
        let mut config = Config::new(network, self.secret, 0);
        config.advertise = self.advertise;
        config.max_gossip_len = MAX_GOSSIP_SIZE;
        config.bootnodes = self.bootnodes.iter().map(|peer| (peer.key, peer.addr)).collect();
        for peer in &self.trusted {
            if !config.bootnodes.contains(&(peer.key, peer.addr)) {
                config.bootnodes.push((peer.key, peer.addr));
            }
        }
        config.trusted = self.trusted.iter().map(|peer| peer.key).collect();
        config.peers_file = self.peers_file.clone();
        config
    }
}

/// The `--p2p.tp2p*` flags, with base-consensus's names and defaults.
#[derive(Debug, Clone)]
pub struct Tp2pArgs {
    /// `--p2p.tp2p off|both|only` (default off).
    pub mode: Tp2pMode,
    /// `--p2p.tp2p.listen` (default `0.0.0.0:9224`).
    pub listen: SocketAddr,
    /// `--p2p.tp2p.advertise`.
    pub advertise: Option<SocketAddr>,
    /// `--p2p.tp2p.bootnodes`, comma-separated.
    pub bootnodes: Vec<Tp2pPeer>,
    /// `--p2p.tp2p.trusted`, comma-separated.
    pub trusted: Vec<Tp2pPeer>,
    /// `--p2p.tp2p.priv-path`: a hex secret key file, created if missing.
    pub priv_path: Option<PathBuf>,
    /// `--p2p.tp2p.peers-path`.
    pub peers_path: Option<PathBuf>,
}

impl Default for Tp2pArgs {
    fn default() -> Self {
        Self {
            mode: Tp2pMode::Off,
            listen: SocketAddr::from(([0, 0, 0, 0], 9224)),
            advertise: None,
            bootnodes: Vec::new(),
            trusted: Vec::new(),
            priv_path: None,
            peers_path: None,
        }
    }
}

impl Tp2pArgs {
    /// Parses `flag` (`--flag value` or `--flag=value`) if it is a tp2p flag, taking its value
    /// from `args`; `Ok(false)` for any other flag.
    pub fn parse_flag(
        &mut self,
        flag: &str,
        args: &mut impl Iterator<Item = String>,
    ) -> Result<bool, String> {
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (flag, None),
        };
        if !name.starts_with("--p2p.tp2p") {
            return Ok(false);
        }
        let value = inline.or_else(|| args.next()).ok_or_else(|| format!("{name}: missing value"))?;
        let error = |error: String| format!("{name}: {error}");
        let peers = |value: &str| {
            value.split(',').filter(|peer| !peer.is_empty()).map(str::parse).collect::<Result<Vec<_>, _>>()
        };
        match name {
            "--p2p.tp2p" => self.mode = value.parse().map_err(error)?,
            "--p2p.tp2p.listen" => self.listen = value.parse().map_err(|e| error(format!("{e}")))?,
            "--p2p.tp2p.advertise" => {
                self.advertise = Some(value.parse().map_err(|e| error(format!("{e}")))?);
            }
            "--p2p.tp2p.bootnodes" => self.bootnodes = peers(&value).map_err(error)?,
            "--p2p.tp2p.trusted" => self.trusted = peers(&value).map_err(error)?,
            "--p2p.tp2p.priv-path" => self.priv_path = Some(value.into()),
            "--p2p.tp2p.peers-path" => self.peers_path = Some(value.into()),
            _ => return Err(format!("unknown flag {name}")),
        }
        Ok(true)
    }

    /// The tp2p configuration, or none when tp2p is off. The key comes from
    /// `--p2p.tp2p.priv-path`, else `libp2p_key` (as base-consensus, so both identities share
    /// one key), else a fresh random key.
    pub fn config(&self, libp2p_key: Option<SecretKey>) -> Result<Option<Tp2pConfig>, String> {
        if !self.mode.tp2p() {
            return Ok(None);
        }
        let secret = match &self.priv_path {
            Some(path) => load_or_create_key(path)?,
            None => libp2p_key.unwrap_or_else(base_tiger_p2p::random_secret),
        };
        Ok(Some(Tp2pConfig {
            listen: self.listen,
            advertise: self.advertise,
            bootnodes: self.bootnodes.clone(),
            trusted: self.trusted.clone(),
            secret,
            peers_file: self.peers_path.clone(),
        }))
    }
}

/// Reads a hex secp256k1 secret key, or writes a fresh one if the file does not exist.
fn load_or_create_key(path: &std::path::Path) -> Result<SecretKey, String> {
    let error = |error: String| format!("tp2p key {}: {error}", path.display());
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let bytes: [u8; 32] = hex::decode(text.trim())
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| error("not 32 hex bytes".to_owned()))?;
            SecretKey::from_byte_array(bytes).map_err(|e| error(e.to_string()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let secret = base_tiger_p2p::random_secret();
            std::fs::write(path, hex::encode(secret.secret_bytes())).map_err(|e| error(e.to_string()))?;
            Ok(secret)
        }
        Err(e) => Err(error(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_base_consensus_flags() {
        let peer = "tp2p://0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798@127.0.0.1:9300";
        let mut args = Tp2pArgs::default();
        let mut rest = vec!["both".to_owned(), format!("{peer},{peer}")].into_iter();
        assert!(args.parse_flag("--p2p.tp2p", &mut rest).unwrap());
        assert!(args.parse_flag("--p2p.tp2p.bootnodes", &mut rest).unwrap());
        assert!(args.parse_flag("--p2p.tp2p.listen=127.0.0.1:0", &mut rest).unwrap());
        assert!(!args.parse_flag("--p2p.listen.tcp", &mut rest).unwrap());
        assert_eq!(args.mode, Tp2pMode::Both);
        assert_eq!(args.bootnodes.len(), 2);
        assert_eq!(args.bootnodes[0].to_string(), peer);
        assert!(args.parse_flag("--p2p.tp2p", &mut vec!["sometimes".to_owned()].into_iter()).is_err());
        assert!("tp2p://02@127.0.0.1:1".parse::<Tp2pPeer>().is_err());

        let key = SecretKey::from_byte_array([3; 32]).unwrap();
        assert_eq!(args.config(Some(key)).unwrap().unwrap().secret, key);
        assert!(Tp2pArgs::default().config(Some(key)).unwrap().is_none());
    }
}
