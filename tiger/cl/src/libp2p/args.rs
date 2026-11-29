//! The libp2p side's command-line flags, with base-consensus's names and defaults
//! (`crates/consensus/cli/src/p2p.rs`), parsed by hand like the rest of tiger's flags.

use std::{
    fs,
    net::{IpAddr, Ipv4Addr, ToSocketAddrs},
    path::PathBuf,
    time::Duration,
};

use secp256k1::SecretKey;

use super::{Libp2pConfig, bootnodes::default_bootnodes};

/// Peer scoring, base-consensus's `--p2p.scoring` (`PeerScoreLevel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScoreLevel {
    /// No peer scoring.
    Off,
    /// base-consensus's light scoring parameters (the default).
    Light,
}

/// The `--p2p.*` flags of the libp2p transport, before they are resolved into a
/// [`Libp2pConfig`].
#[derive(Debug, Clone)]
pub struct Libp2pArgs {
    /// `--p2p.no-discovery`: do not start discv5.
    pub no_discovery: bool,
    /// `--p2p.priv.path`: a file holding the hex node key, created when missing.
    pub priv_path: Option<PathBuf>,
    /// `--p2p.priv.raw`: the node key, 32 bytes of hex (checked when parsed, like base's `B256`).
    pub priv_raw: Option<[u8; 32]>,
    /// `--p2p.advertise.ip`.
    pub advertise_ip: Option<IpAddr>,
    /// `--p2p.advertise.tcp` (0 or unset: the listen port).
    pub advertise_tcp: Option<u16>,
    /// `--p2p.advertise.udp` (0 or unset: the listen port).
    pub advertise_udp: Option<u16>,
    /// `--p2p.listen.ip` (default 0.0.0.0).
    pub listen_ip: IpAddr,
    /// `--p2p.listen.tcp` (default 9222; 0 picks a free port).
    pub listen_tcp: u16,
    /// `--p2p.listen.udp` (default 9223; 0 means the TCP port).
    pub listen_udp: u16,
    /// `--p2p.peers.hi` (default 30): the established connection cap.
    pub peers_hi: u32,
    /// `--p2p.max-pending-outgoing` (default 16).
    pub max_pending_outgoing: u32,
    /// `--p2p.gossip.mesh.d` (default 8).
    pub mesh_d: usize,
    /// `--p2p.gossip.mesh.lo` (default 6).
    pub mesh_dlo: usize,
    /// `--p2p.gossip.mesh.dhi` (default 12).
    pub mesh_dhi: usize,
    /// `--p2p.gossip.mesh.dlazy` (default 6).
    pub mesh_dlazy: usize,
    /// `--p2p.gossip.mesh.floodpublish` (default false).
    pub flood_publish: bool,
    /// `--p2p.scoring` (default light).
    pub scoring: ScoreLevel,
    /// `--p2p.topic-scoring` (default false).
    pub topic_scoring: bool,
    /// `--p2p.ban.peers` (default false).
    pub ban_peers: bool,
    /// `--p2p.ban.threshold` (default -100).
    pub ban_threshold: i64,
    /// `--p2p.ban.duration` in minutes (default 60).
    pub ban_duration_minutes: u64,
    /// `--p2p.bootnodes`: ENRs or enodes, comma separated; the chain's defaults when empty.
    pub bootnodes: Vec<String>,
    /// `--p2p.bootnodes-file`: more bootnodes, separated by newlines or commas.
    pub bootnodes_file: Option<PathBuf>,
    /// `--p2p.trusted-peers`: multiaddrs with `/p2p/<id>`, or ENRs.
    pub trusted_peers: Vec<String>,
}

impl Default for Libp2pArgs {
    fn default() -> Self {
        Self {
            no_discovery: false,
            priv_path: None,
            priv_raw: None,
            advertise_ip: None,
            advertise_tcp: None,
            advertise_udp: None,
            listen_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            listen_tcp: 9222,
            listen_udp: 9223,
            peers_hi: 30,
            max_pending_outgoing: 16,
            mesh_d: 8,
            mesh_dlo: 6,
            mesh_dhi: 12,
            mesh_dlazy: 6,
            flood_publish: false,
            scoring: ScoreLevel::Light,
            topic_scoring: false,
            ban_peers: false,
            ban_threshold: -100,
            ban_duration_minutes: 60,
            bootnodes: Vec::new(),
            bootnodes_file: None,
            trusted_peers: Vec::new(),
        }
    }
}

fn parse<T: std::str::FromStr>(flag: &str, value: &str) -> Result<T, String> {
    value.parse().map_err(|_| format!("{flag}: invalid value {value:?}"))
}

fn parse_bool(flag: &str, value: &str) -> Result<bool, String> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("{flag}: expected true or false, got {value:?}")),
    }
}

/// An IP address or a DNS hostname, resolved now (base-consensus's `resolve_host`).
fn resolve_host(flag: &str, value: &str) -> Result<IpAddr, String> {
    if let Ok(ip) = value.parse() {
        return Ok(ip);
    }
    (value, 0)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .map(|addr| addr.ip())
        .ok_or_else(|| format!("{flag}: cannot resolve {value:?}"))
}

fn list(value: &str) -> Vec<String> {
    value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// Decodes a 32-byte hex key, with or without `0x`.
/// Parses 32 bytes of hex with an optional `0x` prefix, as alloy's `B256::from_str`.
fn parse_b256(text: &str) -> Result<[u8; 32], String> {
    let text = text.strip_prefix("0x").unwrap_or(text);
    if text.len() != 64 {
        return Err("p2p key: expected 32 bytes of hex".into());
    }
    let mut bytes = [0u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16)
            .map_err(|_| "p2p key: invalid hex".to_string())?;
    }
    Ok(bytes)
}

fn parse_secret_key(bytes: [u8; 32]) -> Result<SecretKey, String> {
    SecretKey::from_byte_array(bytes).map_err(|_| "p2p key: not a valid secp256k1 key".into())
}

impl Libp2pArgs {
    /// Parses one flag if it is a libp2p flag: `--flag value` (the value taken from `args`),
    /// `--flag=value`, or a bare boolean flag. Returns `Ok(false)` for any other flag.
    pub fn parse_flag(
        &mut self,
        flag: &str,
        args: &mut impl Iterator<Item = String>,
    ) -> Result<bool, String> {
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (flag, None),
        };
        let Some(name) = name.strip_prefix("--") else { return Ok(false) };
        let boolean = matches!(
            name,
            "p2p.no-discovery"
                | "p2p.gossip.mesh.floodpublish"
                | "p2p.topic-scoring"
                | "p2p.ban.peers"
        );
        let known = boolean
            || matches!(
                name,
                "p2p.priv.path"
                    | "p2p.priv.raw"
                    | "p2p.advertise.ip"
                    | "p2p.advertise.tcp"
                    | "p2p.advertise.udp"
                    | "p2p.listen.ip"
                    | "p2p.listen.tcp"
                    | "p2p.listen.udp"
                    | "p2p.peers.hi"
                    | "p2p.max-pending-outgoing"
                    | "p2p.gossip.mesh.d"
                    | "p2p.gossip.mesh.lo"
                    | "p2p.gossip.mesh.dhi"
                    | "p2p.gossip.mesh.dlazy"
                    | "p2p.scoring"
                    | "p2p.ban.threshold"
                    | "p2p.ban.duration"
                    | "p2p.bootnodes"
                    | "p2p.bootnodes-file"
                    | "p2p.trusted-peers"
            );
        if !known {
            return Ok(false);
        }
        if boolean {
            let value = match inline {
                Some(value) => parse_bool(name, &value)?,
                None => true,
            };
            match name {
                "p2p.no-discovery" => self.no_discovery = value,
                "p2p.gossip.mesh.floodpublish" => self.flood_publish = value,
                "p2p.topic-scoring" => self.topic_scoring = value,
                _ => self.ban_peers = value,
            }
            return Ok(true);
        }
        let value = match inline {
            Some(value) => value,
            None => args.next().ok_or_else(|| format!("--{name}: missing value"))?,
        };
        match name {
            "p2p.priv.path" => self.priv_path = Some(PathBuf::from(value)),
            "p2p.priv.raw" => {
                self.priv_raw = Some(parse_b256(&value).map_err(|e| format!("--{name}: {e}"))?)
            }
            "p2p.advertise.ip" => self.advertise_ip = Some(resolve_host(name, &value)?),
            "p2p.advertise.tcp" => self.advertise_tcp = Some(parse(name, &value)?),
            "p2p.advertise.udp" => self.advertise_udp = Some(parse(name, &value)?),
            "p2p.listen.ip" => self.listen_ip = resolve_host(name, &value)?,
            "p2p.listen.tcp" => self.listen_tcp = parse(name, &value)?,
            "p2p.listen.udp" => self.listen_udp = parse(name, &value)?,
            "p2p.peers.hi" => self.peers_hi = parse(name, &value)?,
            "p2p.max-pending-outgoing" => self.max_pending_outgoing = parse(name, &value)?,
            "p2p.gossip.mesh.d" => self.mesh_d = parse(name, &value)?,
            "p2p.gossip.mesh.lo" => self.mesh_dlo = parse(name, &value)?,
            "p2p.gossip.mesh.dhi" => self.mesh_dhi = parse(name, &value)?,
            "p2p.gossip.mesh.dlazy" => self.mesh_dlazy = parse(name, &value)?,
            "p2p.scoring" => {
                self.scoring = match value.to_ascii_lowercase().as_str() {
                    "off" | "none" => ScoreLevel::Off,
                    "light" => ScoreLevel::Light,
                    _ => return Err(format!("--{name}: expected off or light, got {value:?}")),
                }
            }
            "p2p.ban.threshold" => self.ban_threshold = parse(name, &value)?,
            "p2p.ban.duration" => self.ban_duration_minutes = parse(name, &value)?,
            "p2p.bootnodes" => self.bootnodes.extend(list(&value)),
            "p2p.bootnodes-file" => self.bootnodes_file = Some(PathBuf::from(value)),
            _ => self.trusted_peers.extend(list(&value)),
        }
        Ok(true)
    }

    /// The node key, as base-consensus's `P2PArgs::keypair`: `--p2p.priv.raw`, else the file at
    /// `--p2p.priv.path` (written with a new random key, and its directory created, when
    /// missing). Like base, when neither is set or the key cannot be loaded (a raw value that is
    /// not a valid secp256k1 key, an unreadable or malformed file, a failed write), it warns
    /// and uses an ephemeral key. A raw value that is not 32 bytes of hex fails flag parsing.
    fn secret_key(&self) -> SecretKey {
        self.load_secret_key().unwrap_or_else(|error| {
            eprintln!(
                "tiger-cl: libp2p: Failed to load P2P keypair from configuration, generated \
                 ephemeral keypair. Set --p2p.priv.path or --p2p.priv.raw for a persistent peer \
                 ID. ({error})"
            );
            random_secret_key()
        })
    }

    fn load_secret_key(&self) -> Result<SecretKey, String> {
        if let Some(raw) = self.priv_raw {
            return parse_secret_key(raw);
        }
        let Some(path) = &self.priv_path else {
            return Err("neither a raw private key nor a private key file path was provided".into());
        };
        let io = |e: std::io::Error| format!("--p2p.priv.path {}: {e}", path.display());
        if path.try_exists().map_err(io)? {
            return parse_secret_key(parse_b256(fs::read_to_string(path).map_err(io)?.trim())?);
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(io)?;
        }
        let key = random_secret_key();
        let hex: String = key.secret_bytes().iter().map(|b| format!("{b:02x}")).collect();
        fs::write(path, hex).map_err(io)?;
        Ok(key)
    }

    /// Resolves the flags for the chain `chain_id` with L2 block time `block_time` seconds
    /// (the peer score decay interval).
    pub fn config(&self, chain_id: u64, block_time: u64) -> Result<Libp2pConfig, String> {
        if !(self.mesh_dlo <= self.mesh_d && self.mesh_d <= self.mesh_dhi) {
            return Err("--p2p.gossip.mesh: expected lo <= d <= dhi".into());
        }
        let listen_udp = if self.listen_udp == 0 { self.listen_tcp } else { self.listen_udp };
        let mut bootnodes = self.bootnodes.clone();
        if let Some(path) = &self.bootnodes_file {
            let text = fs::read_to_string(path)
                .map_err(|e| format!("--p2p.bootnodes-file {}: {e}", path.display()))?;
            bootnodes.extend(
                text.split([',', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(String::from),
            );
        }
        if bootnodes.is_empty() {
            bootnodes = default_bootnodes(chain_id).iter().map(|s| s.to_string()).collect();
        }
        Ok(Libp2pConfig {
            secret_key: self.secret_key(),
            chain_id,
            block_time: block_time.max(1),
            listen_ip: self.listen_ip,
            listen_tcp: self.listen_tcp,
            listen_udp,
            advertise_ip: self.advertise_ip,
            advertise_tcp: self.advertise_tcp.filter(|p| *p != 0),
            advertise_udp: self.advertise_udp.filter(|p| *p != 0),
            discovery: !self.no_discovery,
            bootnodes,
            trusted_peers: self.trusted_peers.clone(),
            peers_hi: self.peers_hi,
            max_pending_outgoing: self.max_pending_outgoing,
            mesh_d: self.mesh_d,
            mesh_dlo: self.mesh_dlo,
            mesh_dhi: self.mesh_dhi,
            mesh_dlazy: self.mesh_dlazy,
            flood_publish: self.flood_publish,
            scoring: self.scoring,
            topic_scoring: self.topic_scoring,
            ban: self.ban_peers.then(|| {
                (self.ban_threshold as f64, Duration::from_secs(self.ban_duration_minutes * 60))
            }),
        })
    }
}

/// A random secp256k1 key from the OS.
pub(super) fn random_secret_key() -> SecretKey {
    loop {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("OS randomness");
        if let Ok(key) = SecretKey::from_byte_array(bytes) {
            return key;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(argv: &[&str]) -> Result<Libp2pArgs, String> {
        let mut args = Libp2pArgs::default();
        let mut iter = argv.iter().map(|s| s.to_string());
        while let Some(flag) = iter.next() {
            assert!(args.parse_flag(&flag, &mut iter)?, "{flag} not a libp2p flag");
        }
        Ok(args)
    }

    /// Like base-consensus: a `--p2p.priv.raw` that is not 32 bytes of hex fails flag parsing,
    /// and one that is hex but not a secp256k1 key (zero) falls back to an ephemeral key.
    #[test]
    fn malformed_raw_key_is_rejected_or_falls_back_like_base() {
        assert!(parse_all(&["--p2p.priv.raw", "0x1234"]).is_err());
        assert!(parse_all(&["--p2p.priv.raw", &"zz".repeat(32)]).is_err());
        let zero = parse_all(&["--p2p.priv.raw", &"00".repeat(32)]).unwrap();
        let (a, b) = (zero.config(8453, 2).unwrap(), zero.config(8453, 2).unwrap());
        assert_ne!(a.secret_key, b.secret_key, "expected a fresh ephemeral key each time");
        let one = parse_all(&["--p2p.priv.raw", &format!("0x{}", "01".repeat(32))]).unwrap();
        assert_eq!(one.config(8453, 2).unwrap().secret_key.secret_bytes(), [1; 32]);
    }

    #[test]
    fn parses_base_consensus_flag_forms() {
        let args = parse_all(&[
            "--p2p.listen.tcp",
            "0",
            "--p2p.priv.raw=0x0101010101010101010101010101010101010101010101010101010101010101",
            "--p2p.no-discovery",
            "--p2p.ban.peers=false",
            "--p2p.bootnodes",
            "enr:a,enr:b",
            "--p2p.scoring",
            "off",
        ])
        .unwrap();
        assert_eq!(args.listen_tcp, 0);
        assert!(args.no_discovery);
        assert!(!args.ban_peers);
        assert_eq!(args.bootnodes, ["enr:a", "enr:b"]);
        let path = std::env::temp_dir().join(format!("tiger-bootnodes-{}", std::process::id()));
        fs::write(&path, "enode://c\n enr:d,\n\n").unwrap();
        let mut iter = std::iter::empty();
        let mut with_file = args.clone();
        assert!(
            with_file
                .parse_flag(&format!("--p2p.bootnodes-file={}", path.display()), &mut iter)
                .unwrap()
        );
        assert_eq!(
            with_file.config(8453, 2).unwrap().bootnodes,
            ["enr:a", "enr:b", "enode://c", "enr:d"]
        );
        fs::remove_file(path).unwrap();
        assert_eq!(args.scoring, ScoreLevel::Off);
        let config = args.config(8453, 2).unwrap();
        assert_eq!(config.secret_key.secret_bytes(), [1; 32]);
        // UDP stays at its own default; only an explicit 0 follows the TCP port.
        assert_eq!(config.listen_udp, 9223);
        let mut other = Libp2pArgs::default();
        assert!(!other.parse_flag("--p2p.tp2p", &mut std::iter::empty()).unwrap());
        assert!(other.parse_flag("--p2p.peers.hi", &mut std::iter::empty()).is_err());
    }

    #[test]
    fn defaults_to_the_chain_bootnodes() {
        let config = Libp2pArgs::default().config(8453, 2).unwrap();
        assert_eq!(config.bootnodes.len(), 5);
        assert!(Libp2pArgs::default().config(1, 2).unwrap().bootnodes.is_empty());
    }
}
