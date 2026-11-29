//! The tiger client binary.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
};

use base_tiger::{Genesis, JwtSecret, Node};
use base_tiger_net::{BASE_BOOTNODES, ForkSchedule, NetworkConfig, NodeRecord};
use secp256k1::SecretKey;

const USAGE: &str = "usage:
  tiger node --chain <base|base-sepolia|genesis.json> --datadir <dir>
             [--http] [--http.addr <ip>] [--http.port <port>]
             [--authrpc.addr <ip>] [--authrpc.port <port>] [--authrpc.jwtsecret <file>]
             [--http.api <modules>] [--rpc.eth-proof-window <blocks>] [--rollup.sequencer-http <url>]
             [--rpc.witness-blocks <blocks>] [--rpc.witness-max-lag <seconds>]
             [--proofs-history --proofs-history.storage-path <dir>] [--proofs-history.window <blocks>]
             [--proofs-history.block-cache <MiB>]
             [--stateless.upstream <http-url>] [--stateless.start <block|tag>] [--stateless.witness-window <blocks>]
             [--stateless.commit-blocks <blocks>]
             [--engine.persistence-threshold <blocks>] [--engine.memory-block-buffer-target <blocks>]
             [--engine.persistence-backpressure-threshold <blocks>]
             [--port <port>] [--discovery.port <port>] [--disable-discovery]
             [--bootnodes <enode,...>] [--trusted-peers <enode,...>] [--p2p-secret-key <file>]
             [--max-outbound-peers <n>] [--max-inbound-peers <n>] [--nat extip:<ip>]
             [--tp2p.listen <ip:port>] [--tp2p.advertise <ip:port>] [--tp2p.bootnodes <tp2p://key@host:port,...>]
             [--tp2p.trusted <tp2p://...>] [--tp2p.serve-witness] [--tp2p.only]   (built with --features tp2p)
             [--cl <base-consensus flags: --l1, --l1-beacon, --l2-config-file, --p2p.*, --rpc.*, ...>]
  tiger diff-adapter
  tiger cl-diff-adapter   (built with --features cl-diff-adapter)
  tiger cl-gossip <flags> (see cl/src/gossip)
  tiger bench fetch|replay (see node/src/bench.rs)
  tiger kv seed|follow|witness (built with --features kv; see node/src/kv.rs)
  tiger cl dump --datadir <dir> [--safedb.path <file>]";

/// `tiger node` options, named as base-reth names them.
#[derive(Debug)]
struct NodeArgs {
    chain: String,
    datadir: PathBuf,
    http: SocketAddr,
    auth: SocketAddr,
    jwt_secret: Option<PathBuf>,
    rpc: base_tiger::RpcConfig,
    net: NetArgs,
    /// `--stateless.upstream` and `--stateless.start`.
    stateless: Option<(base_tiger::Upstream, String)>,
    /// `--stateless.witness-window`.
    witness_window: usize,
    /// `--stateless.commit-blocks`.
    commit_blocks: u64,
    /// `--engine.persistence-threshold`, `--engine.memory-block-buffer-target` and
    /// `--engine.persistence-backpressure-threshold`.
    persistence: (u64, u64, Option<u64>),
    /// `--proofs-history.storage-path`, `--proofs-history.window` and
    /// `--proofs-history.block-cache` (bytes), with `--proofs-history`.
    proofs: Option<(PathBuf, u64, usize)>,
    /// `--tp2p.*` (feature `tp2p`).
    #[cfg(feature = "tp2p")]
    tp2p: Tp2pFlags,
    /// `--cl`: the embedded consensus layer, from the flags `tiger node` does not take.
    cl: Option<base_tiger_cl::Config>,
}

/// `--tp2p.*` options as given.
#[cfg(feature = "tp2p")]
#[derive(Debug, Default)]
struct Tp2pFlags {
    listen: Option<SocketAddr>,
    advertise: Option<SocketAddr>,
    bootnodes: Vec<String>,
    trusted: Vec<String>,
    serve_witness: bool,
    /// Sync over tp2p only: devp2p (RLPx and discv5) is not started.
    only: bool,
}

/// Peer-to-peer options, named as base-reth names them.
#[derive(Debug, Default)]
struct NetArgs {
    port: u16,
    discovery_port: Option<u16>,
    disable_discovery: bool,
    bootnodes: Option<Vec<String>>,
    trusted_peers: Vec<String>,
    secret_key: Option<PathBuf>,
    max_outbound: Option<usize>,
    max_inbound: Option<usize>,
    external_ip: Option<IpAddr>,
}

impl NodeArgs {
    /// base-reth flags tiger accepts and ignores: what they configure does not exist in tiger
    /// (metrics, logging, pruning, the transaction pool, peering it does not do yet).
    const IGNORED_WITH_VALUE: &'static [&'static str] = &[
        "--http.corsdomain",
        "--ws.api",
        "--metrics",
        "--log.file.directory",
        "--rpc.gascap",
        "--txpool.max-account-slots",
        "--verbosity",
        "--log.stdout.format",
    ];
    const IGNORED_FLAGS: &'static [&'static str] = &
        ["--ws", "--rollup.disable-tx-pool-gossip", "-v", "--http.disable-compression"];

    fn parse(args: &[String]) -> Result<Self, String> {
        fn number<T: std::str::FromStr<Err: std::fmt::Display>>(flag: &str, text: String) -> Result<T, String> {
            text.parse().map_err(|error| format!("{flag}: {error}"))
        }
        let localhost = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (mut chain, mut datadir, mut jwt_secret) = (None, None, None);
        let (mut upstream, mut start) = (None, "finalized".to_owned());
        let mut witness_window = base_tiger::Node::WITNESS_WINDOW;
        let mut commit_blocks = base_tiger::STATELESS_COMMIT_BLOCKS;
        let mut rpc = base_tiger::RpcConfig::default();
        let mut persistence = (base_tiger::PERSISTENCE_THRESHOLD, base_tiger::MEMORY_BLOCK_BUFFER_TARGET, None);
        let (mut http_addr, mut http_port) = (localhost, 8545u16);
        let (mut auth_addr, mut auth_port) = (localhost, 8551u16);
        let mut net = NetArgs { port: 30303, ..NetArgs::default() };
        let (mut proofs, mut proofs_path, mut proofs_window) = (false, None, base_tiger::PROOFS_HISTORY_WINDOW);
        let mut proofs_cache = base_tiger::PROOFS_BLOCK_CACHE;
        #[cfg(feature = "tp2p")]
        let mut tp2p = Tp2pFlags::default();
        let list = |text: String| -> Vec<String> {
            text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
        };
        // With `--cl`, the flags `tiger node` does not take, with their values, go to the CL.
        let cl = args.iter().any(|arg| arg == "--cl");
        let mut cl_args = Vec::new();
        let mut index = 0;
        while index < args.len() {
            let (flag, inline) = match args[index].split_once('=') {
                Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
                None => (args[index].clone(), None),
            };
            let mut value = || -> Result<String, String> {
                if let Some(value) = inline.clone() {
                    return Ok(value);
                }
                index += 1;
                args.get(index).cloned().ok_or_else(|| format!("{flag} needs a value"))
            };
            let parse_ip = |text: String| text.parse::<IpAddr>().map_err(|error| format!("{text}: {error}"));
            let parse_port = |text: String| text.parse::<u16>().map_err(|error| format!("{text}: {error}"));
            match flag.as_str() {
                "--chain" => chain = Some(value()?),
                "--cl" => {}
                "--datadir" => datadir = Some(PathBuf::from(value()?)),
                "--http" => {}
                "--http.addr" => http_addr = parse_ip(value()?)?,
                "--http.port" => http_port = parse_port(value()?)?,
                "--authrpc.addr" => auth_addr = parse_ip(value()?)?,
                "--authrpc.port" => auth_port = parse_port(value()?)?,
                "--authrpc.jwtsecret" => jwt_secret = Some(PathBuf::from(value()?)),
                "--http.api" => rpc = rpc.with_http_api(&value()?),
                "--rollup.sequencer" | "--rollup.sequencer-http" | "--rollup.sequencer-ws" => {
                    rpc.sequencer = Some(value()?);
                }
                "--rpc.eth-proof-window" => {
                    let text = value()?;
                    let blocks = text.parse::<u64>().map_err(|error| format!("--rpc.eth-proof-window {text}: {error}"))?;
                    rpc = rpc.with_eth_proof_window(blocks)?;
                }
                "--rpc.witness-blocks" => rpc.witness_blocks = number(&flag, value()?)?,
                "--rpc.witness-max-lag" => rpc.witness_max_lag = number(&flag, value()?)?,
                "--engine.persistence-threshold" => persistence.0 = number(&flag, value()?)?,
                "--engine.memory-block-buffer-target" => persistence.1 = number(&flag, value()?)?,
                "--engine.persistence-backpressure-threshold" => persistence.2 = Some(number(&flag, value()?)?),
                "--proofs-history" => proofs = true,
                "--proofs-history.storage-path" => proofs_path = Some(PathBuf::from(value()?)),
                "--proofs-history.window" => proofs_window = number(&flag, value()?)?,
                "--proofs-history.block-cache" => {
                    let mib: usize = number(&flag, value()?)?;
                    if mib == 0 || mib > 1 << 20 {
                        return Err(format!("--proofs-history.block-cache {mib}: expected 1..=1048576 MiB"));
                    }
                    proofs_cache = mib << 20;
                }
                "--proofs-history.db" => {
                    let backend = value()?;
                    if backend != "rocksdb" && backend != "v2" {
                        return Err(format!("--proofs-history.db {backend}: tiger supports only rocksdb"));
                    }
                }
                // base-reth's pruner period and state root re-checks; tiger prunes on its own period.
                "--proofs-history.prune-interval" | "--proofs-history.verification-interval" => {
                    let ignored = value()?;
                    eprintln!("tiger: ignoring {flag} {ignored}");
                }
                "--stateless.witness-window" => {
                    witness_window = number(&flag, value()?)?;
                    if !(1..=base_tiger::WITNESS_WORKERS).contains(&witness_window) {
                        return Err(format!("{flag}: between 1 and {}", base_tiger::WITNESS_WORKERS));
                    }
                }
                "--stateless.commit-blocks" => {
                    commit_blocks = number(&flag, value()?)?;
                    if !(1..=base_tiger::MAX_STATELESS_COMMIT_BLOCKS).contains(&commit_blocks) {
                        return Err(format!("{flag}: between 1 and {}", base_tiger::MAX_STATELESS_COMMIT_BLOCKS));
                    }
                }
                "--stateless.upstream" => upstream = Some(base_tiger::Upstream::new(&value()?)?),
                // A decimal number goes to the upstream as a hex quantity, as the RPC takes it.
                "--stateless.start" => start = value().map(|block| block.parse::<u64>().map_or(block, |n| format!("{n:#x}")))?,
                "--port" => net.port = parse_port(value()?)?,
                "--discovery.port" | "--discovery.v5.port" => net.discovery_port = Some(parse_port(value()?)?),
                "--disable-discovery" => net.disable_discovery = true,
                "--bootnodes" => net.bootnodes = Some(list(value()?)),
                "--trusted-peers" => net.trusted_peers = list(value()?),
                "--p2p-secret-key" => net.secret_key = Some(PathBuf::from(value()?)),
                "--max-outbound-peers" => net.max_outbound = Some(number(&flag, value()?)?),
                "--max-inbound-peers" => net.max_inbound = Some(number(&flag, value()?)?),
                "--nat" => {
                    let text = value()?;
                    let ip = text.strip_prefix("extip:").ok_or_else(|| format!("--nat {text}: only extip:<ip> is supported"))?;
                    net.external_ip = Some(parse_ip(ip.to_owned())?);
                }
                #[cfg(feature = "tp2p")]
                "--tp2p.listen" => tp2p.listen = Some(value()?.parse().map_err(|error| format!("{flag}: {error}"))?),
                #[cfg(feature = "tp2p")]
                "--tp2p.advertise" => tp2p.advertise = Some(value()?.parse().map_err(|error| format!("{flag}: {error}"))?),
                #[cfg(feature = "tp2p")]
                "--tp2p.bootnodes" => tp2p.bootnodes = list(value()?),
                #[cfg(feature = "tp2p")]
                "--tp2p.trusted" => tp2p.trusted = list(value()?),
                #[cfg(feature = "tp2p")]
                "--tp2p.serve-witness" => tp2p.serve_witness = true,
                #[cfg(feature = "tp2p")]
                "--tp2p.only" => tp2p.only = true,
                flag if Self::IGNORED_FLAGS.contains(&flag) => {
                    eprintln!("tiger: ignoring {flag}");
                }
                flag if Self::IGNORED_WITH_VALUE.contains(&flag) => {
                    let ignored = value()?;
                    eprintln!("tiger: ignoring {flag} {ignored}");
                }
                _ if cl => {
                    cl_args.push(args[index].clone());
                    while args.get(index + 1).is_some_and(|next| !next.starts_with("--")) {
                        index += 1;
                        cl_args.push(args[index].clone());
                    }
                }
                flag => return Err(format!("unknown flag {flag}")),
            }
            index += 1;
        }
        let chain = chain.ok_or("--chain is required")?;
        let proofs = match (proofs, proofs_path) {
            (true, Some(path)) if upstream.is_none() => Some((path, proofs_window, proofs_cache)),
            (true, Some(_)) => return Err("--proofs-history needs a full datadir, not --stateless.upstream".into()),
            (true, None) => return Err("--proofs-history requires --proofs-history.storage-path".into()),
            (false, _) => None,
        };
        let cl = if cl { Some(Self::cl_config(&chain, cl_args)?) } else { None };
        #[cfg(feature = "tp2p")]
        if tp2p.listen.is_none() && (tp2p.only || tp2p.serve_witness || !tp2p.bootnodes.is_empty()) {
            return Err("--tp2p.only, --tp2p.serve-witness and --tp2p.bootnodes need --tp2p.listen".into());
        }
        Ok(Self {
            chain,
            datadir: datadir.ok_or("--datadir is required")?,
            http: SocketAddr::new(http_addr, http_port),
            auth: SocketAddr::new(auth_addr, auth_port),
            jwt_secret,
            rpc,
            net,
            stateless: upstream.map(|upstream| (upstream, start)),
            witness_window,
            commit_blocks,
            persistence,
            proofs,
            #[cfg(feature = "tp2p")]
            tp2p,
            cl,
        })
    }

    /// The CL's configuration: its L2 chain follows `--chain` (base-consensus's `--chain` is a
    /// chain id), and a chain from a genesis file needs `--l2-config-file`.
    fn cl_config(chain: &str, mut args: Vec<String>) -> Result<base_tiger_cl::Config, String> {
        let chain_id = match chain {
            "base" | "base-mainnet" => Some("8453"),
            "base-sepolia" => Some("84532"),
            _ => None,
        };
        match chain_id {
            Some(id) => args.splice(0..0, ["--chain".to_owned(), id.to_owned()]).for_each(drop),
            None if args.iter().any(|arg| {
                let flag = arg.split('=').next().unwrap_or(arg);
                flag == "--l2-config-file" || flag == "--rollup-cfg"
            }) => {}
            None => return Err(format!("--cl with --chain {chain} needs --l2-config-file")),
        }
        base_tiger_cl::Config::parse(&args)
    }

    fn run(mut self) -> Result<(), String> {
        // `--upgrade-signal.mode startup-apply`: the L1 schedule moves the EL's fork times first,
        // then the CL's, so a schedule the EL rejects leaves the CL untouched and stops startup.
        let schedule = match &self.cl {
            Some(cl) => cl.read_startup_upgrade_schedule()?,
            None => None,
        };
        let activations: Vec<_> = schedule
            .iter()
            .flat_map(|schedule| &schedule.signals)
            .map(|signal| (signal.upgrade, signal.activation()))
            .collect();
        let genesis = Genesis::load(&self.chain, &activations)?;
        if let (Some(cl), Some(schedule)) = (&mut self.cl, &schedule) {
            cl.apply_upgrade_schedule(schedule);
        }
        eprintln!(
            "tiger: chain {} genesis {} {}",
            genesis.chain.chain_id, genesis.header.number, genesis.hash
        );
        let jwt_path = self.jwt_secret.unwrap_or_else(|| self.datadir.join("jwt.hex"));
        let jwt = JwtSecret::load_or_create(&jwt_path)?;
        let mut node = Node::open(&self.datadir, genesis.clone(), self.stateless)?;
        if let Some((path, _, block_cache)) = &self.proofs {
            node.chain.get_mut().expect("chain lock").open_proofs(path, *block_cache)?;
        }
        // Witnesses of recent blocks, built from what their import read, for
        // `debug_executionWitness` and tp2p peers.
        let witness_blocks = if self.rpc.serves("debug_executionWitness") { self.rpc.witness_blocks } else { 0 };
        #[cfg(feature = "tp2p")]
        let witness_blocks = if self.tp2p.serve_witness { witness_blocks.max(64) } else { witness_blocks };
        if witness_blocks > 0 {
            // Blocks further behind the wall clock are a catch-up: their witnesses are not
            // recorded or built.
            let cache = base_tiger::WitnessCache::new(witness_blocks);
            let lag = self.rpc.witness_max_lag;
            node.witness_cache = Some(if lag == 0 { cache } else { cache.live_only(std::time::Duration::from_secs(lag)) });
        }
        node.rpc_config = self.rpc;
        node.stateless_commit_blocks = self.commit_blocks;
        if let Some(witnesses) = &node.witnesses {
            witnesses.set_window(self.witness_window);
        }
        node.chain.get_mut().expect("chain lock").set_persistence(self.persistence.0, self.persistence.1, self.persistence.2)?;
        let node = Arc::new(node);
        node.start_witness_builder()?;
        {
            let chain = node.chain.read().expect("chain lock");
            let head = chain.head();
            eprintln!("tiger: head {} {}", head.number(), head.hash);
        }
        let secret_path = self.net.secret_key.clone().unwrap_or_else(|| self.datadir.join("discovery-secret"));
        #[cfg(feature = "tp2p")]
        let only_tp2p = self.tp2p.only;
        #[cfg(not(feature = "tp2p"))]
        let only_tp2p = false;
        #[cfg(feature = "tp2p")]
        if let Some(listen) = self.tp2p.listen {
            let parse = |list: &[String]| list.iter().map(|text| base_tiger::parse_peer(text)).collect::<Result<Vec<_>, _>>();
            let tp2p = node.start_tp2p(base_tiger::Tp2pArgs {
                listen,
                advertise: self.tp2p.advertise,
                bootnodes: parse(&self.tp2p.bootnodes)?,
                trusted: parse(&self.tp2p.trusted)?.into_iter().map(|(key, _)| key).collect(),
                serve_witness: self.tp2p.serve_witness,
                secret: NetArgs::secret_key(&secret_path)?,
                peers_file: Some(self.datadir.join("tp2p-peers")),
            })?;
            if only_tp2p {
                eprintln!("tiger: devp2p off, syncing over tp2p only");
                node.start_sync_with(None, base_tiger::Fetcher::Tp2p(tp2p))?;
            }
        }
        if !only_tp2p {
            let config = self.net.config(&node, &self.chain, &secret_path)?;
            eprintln!("tiger: p2p on port {}", self.net.port);
            node.start_sync(config)?;
        }
        node.start_prewarm();
        node.start_persistence()?;
        if let Some((_, window, _)) = self.proofs {
            node.start_proofs_pruner(window)?;
        }
        base_tiger::serve(Arc::clone(&node), self.auth, Some(jwt))?;
        base_tiger::serve(Arc::clone(&node), self.http, None)?;
        eprintln!("tiger: serving http on {} and the Engine API on {}", self.http, self.auth);
        // Kept for the life of the process; SIGTERM exits from the persistence thread.
        let _cl = match self.cl {
            Some(config) => {
                // TIGER_FAULT covers the CL's safe-head appends too.
                let faults = base_tiger_cl::FileFaults {
                    before_write: base_tiger_store::Fault::before_write,
                    after_sync: base_tiger_store::Fault::after_sync,
                };
                eprintln!("tiger: consensus layer on");
                Some(base_tiger_cl::run(config, node as Arc<dyn base_tiger_cl::Engine>, faults)?)
            }
            None => None,
        };
        loop {
            std::thread::park();
        }
    }
}

impl NetArgs {
    fn config(&self, node: &Node, chain_arg: &str, secret_path: &std::path::Path) -> Result<NetworkConfig, String> {
        let key = Self::secret_key(secret_path)?;
        let spec = &node.spec;
        let upgrades = &spec.upgrades;
        let timestamps: Vec<u64> = [
            upgrades.regolith_time,
            upgrades.canyon_time,
            upgrades.ecotone_time,
            upgrades.fjord_time,
            upgrades.granite_time,
            upgrades.holocene_time,
            upgrades.isthmus_time,
            upgrades.jovian_time,
            upgrades.base.azul,
            upgrades.base.beryl,
            upgrades.base.cobalt,
            upgrades.base.denim,
            upgrades.base.everest,
        ]
        .into_iter()
        .flatten()
        .collect();
        let genesis = node.chain.read().expect("chain lock").genesis.clone();
        let forks = ForkSchedule::base(genesis.hash, genesis.header.timestamp, 0, &timestamps);
        let mut config = NetworkConfig::new(key, spec.chain_id, forks);
        let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        config.listen_addr = Some(SocketAddr::new(any, self.port));
        config.discovery_addr = (!self.disable_discovery)
            .then(|| SocketAddr::new(any, self.discovery_port.unwrap_or(self.port)));
        let built_in = matches!(chain_arg, "base" | "base-mainnet" | "base-sepolia");
        let bootnodes = match &self.bootnodes {
            Some(list) => list.clone(),
            None if built_in => BASE_BOOTNODES.iter().map(|node| (*node).to_owned()).collect(),
            None => Vec::new(),
        };
        let parse = |text: &String| text.parse::<NodeRecord>().map_err(|error| format!("{text}: {error}"));
        config.bootnodes = bootnodes.iter().map(parse).collect::<Result<_, _>>()?;
        config.trusted_peers = self.trusted_peers.iter().map(parse).collect::<Result<_, _>>()?;
        if let Some(max) = self.max_outbound {
            config.max_outbound = max;
        }
        if let Some(max) = self.max_inbound {
            config.max_inbound = max;
        }
        config.external_ip = self.external_ip;
        config.client_id = format!("tiger/v{}", env!("CARGO_PKG_VERSION"));
        Ok(config)
    }

    /// The node key in `path` (hex), created at random when missing, as base-reth's
    /// `discovery-secret`.
    fn secret_key(path: &std::path::Path) -> Result<SecretKey, String> {
        let bytes = JwtSecret::key_file(path, "node key")?;
        SecretKey::from_byte_array(bytes).map_err(|error| format!("node key {}: {error}", path.display()))
    }
}

/// `tiger diff-adapter`: the differential fuzz harness's adapter.
#[cfg(feature = "diff-adapter")]
fn diff_adapter() -> Result<(), String> {
    base_tiger::Adapter::run().map_err(|error| error.to_string())
}

/// `tiger diff-adapter` in a build without the harness.
#[cfg(not(feature = "diff-adapter"))]
fn diff_adapter() -> Result<(), String> {
    Err("diff-adapter: build tiger with `--features diff-adapter`".to_owned())
}

/// `tiger cl-diff-adapter`: the consensus-layer fuzz harness's adapter.
#[cfg(feature = "cl-diff-adapter")]
fn cl_diff_adapter() -> Result<(), String> {
    base_tiger_cl::Adapter::run().map_err(|error| error.to_string())
}

/// `tiger cl-diff-adapter` in a build without it.
#[cfg(not(feature = "cl-diff-adapter"))]
fn cl_diff_adapter() -> Result<(), String> {
    Err("cl-diff-adapter: build tiger with `--features cl-diff-adapter`".to_owned())
}

fn main() -> ExitCode {
    base_tiger_evm::install_ecrecover_cache();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("diff-adapter") => diff_adapter(),
        Some("cl-diff-adapter") => cl_diff_adapter(),
        Some("cl-gossip") => base_tiger_cl::GossipNode::run(args[1..].iter().cloned()),
        Some("node") => NodeArgs::parse(&args[1..]).and_then(NodeArgs::run),
        Some("bench") => base_tiger::bench(&args[1..]),
        #[cfg(feature = "kv")]
        Some("kv") => base_tiger::kv(&args[1..]),
        Some("cl") if args.get(1).is_some_and(|command| command == "dump") => {
            base_tiger_cl::dump(&args[2..]).map(|json| println!("{json}"))
        }
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tiger: {error}");
            ExitCode::FAILURE
        }
    }
}
