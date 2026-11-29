//! Starting the embedded CL: the driver thread, the L1 watcher, gossip, and the forwarding
//! between them, as base-consensus's node service wires its actors.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

use alloy_primitives::{Address, B256, U256, b256};
use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;
use serde_json::json;

use crate::{
    BlockTag, Config, Derivation, Driver, Engine, EngineDriver, Event, FileFaults, Gossip, GossipArgs,
    L1Blocks, L1Client, L1Config, RpcArgs, RpcHandle, SafeDb, WatcherConfig, serve,
};

/// The system config's `unsafeBlockSigner` storage slot.
pub const UNSAFE_BLOCK_SIGNER_SLOT: B256 =
    b256!("0x65a7ed542fb37fe237fdfbdd70b31598523fe5b32879e307bae27a0bd9581c08");

/// Base mainnet's built-in unsafe block signer (base-consensus's chain config).
pub const BASE_MAINNET_SIGNER: Address = alloy_primitives::address!("Af6E19BE0F9cE7f8afd49a1824851023A8249e8a");
/// Base Sepolia's built-in unsafe block signer.
pub const BASE_SEPOLIA_SIGNER: Address = alloy_primitives::address!("b830b99c95Ea32300039624Cb567d324D4b1D83C");
/// The devnet's built-in unsafe block signer (chain config `devnet`, chain id 84538453).
pub const DEVNET_SIGNER: Address = alloy_primitives::address!("cf17274338d3128f6C96d9af54511a17e8b38a08");

/// The L1 slot duration without `--l1-slot-duration-override`.
pub const L1_SLOT_SECONDS: u64 = 12;

/// How often the driver logs its heads.
pub const STATUS_INTERVAL: Duration = Duration::from_secs(10);

/// Events buffered between the inputs (L1 watcher, gossip) and the driver.
pub const EVENT_BUFFER: usize = 1024;

/// A running CL.
#[derive(Debug)]
pub struct Cl {
    stop: Arc<AtomicBool>,
    /// The node RPC server, unless `--rpc.disabled`.
    pub rpc: Option<RpcHandle>,
    /// The gossip transports.
    pub gossip: Arc<Gossip>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl Cl {
    /// Stops the CL's threads and waits for them.
    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(rpc) = self.rpc.take() {
            rpc.stop();
        }
        if let Some(gossip) = Arc::get_mut(&mut self.gossip) {
            gossip.shutdown();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// The built-in unsafe block signer for a chain id.
pub const fn genesis_signer(chain_id: u64) -> Option<Address> {
    match chain_id {
        8453 => Some(BASE_MAINNET_SIGNER),
        84532 => Some(BASE_SEPOLIA_SIGNER),
        84_538_453 => Some(DEVNET_SIGNER),
        _ => None,
    }
}

fn retry<T>(what: &str, mut f: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    // base-consensus's bounded retry: 5 attempts, 100 ms doubling to at most 10 s.
    let mut delay = Duration::from_millis(100);
    let mut attempt = 1;
    loop {
        match f() {
            Ok(value) => return Ok(value),
            Err(error) if attempt >= 5 => return Err(format!("{what}: {error}")),
            Err(error) => {
                eprintln!("tiger-cl: retrying {what} in {delay:?}: {error}");
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_secs(10));
                attempt += 1;
            }
        }
    }
}

/// The unsafe block signer as base-consensus resolves it at start: the system config's storage
/// at the latest L1 block (or the one before), else the built-in signer, else the flag.
pub fn resolve_unsafe_signer(config: &Config, l1: &L1Client) -> Result<Address, String> {
    let latest = retry("L1 latest block number", || l1.block_number().map_err(|e| e.to_string()))?;
    let block = match retry("L1 block info", || {
        l1.block_info(BlockTag::Number(latest)).map_err(|e| e.to_string())?.ok_or_else(|| "missing".into())
    }) {
        Ok(block) => block,
        Err(_) => retry("L1 previous block info", || {
            l1.block_info(BlockTag::Number(latest.saturating_sub(1)))
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "missing".into())
        })?,
    };
    let value = retry("SystemConfig unsafe block signer", || {
        let result = l1
            .call(
                "eth_getStorageAt",
                json!([config.rollup.l1_system_config_address, UNSAFE_BLOCK_SIGNER_SLOT, { "blockHash": block.hash }]),
            )
            .map_err(|e| e.to_string())?;
        serde_json::from_value::<U256>(result).map_err(|e| e.to_string())
    })?;
    let signer = Address::from_slice(&value.to_be_bytes::<32>()[12..]);
    if !signer.is_zero() {
        return Ok(signer);
    }
    genesis_signer(config.rollup.l2_chain_id.id()).or(config.unsafe_block_signer).ok_or_else(|| {
        format!(
            "Unsafe block signer not provided for chain ID {}. Provide --p2p.unsafe.block.signer or ensure the chain is supported by the built-in chain config.",
            config.rollup.l2_chain_id.id()
        )
    })
}

/// Starts the CL over `engine` with `config`. Gossip and RPC flags come from [`Config::rest`];
/// any other unknown flag is an error. A fatal driver error stops the process, as it stops base-consensus.
pub fn run(config: Config, engine: Arc<dyn Engine>, faults: FileFaults) -> Result<Cl, String> {
    let mut gossip_args = GossipArgs::default();
    let mut rpc_args = RpcArgs::from_env()?;
    let mut rest = config.rest.clone().into_iter();
    while let Some(flag) = rest.next() {
        if !gossip_args.parse_flag(&flag, &mut rest)? && !rpc_args.parse_flag(&flag, &mut rest)? {
            return Err(format!("unknown CL flag {flag}"));
        }
    }
    let l1 = L1Client::new(&config.l1_rpc, &config.l1_beacon)?;
    let signer = resolve_unsafe_signer(&config, &l1)?;
    let safedb = match &config.safedb_path {
        Some(path) => Some(Arc::new(std::sync::Mutex::new(
            SafeDb::open(path, faults).map_err(|error| format!("safedb {}: {error}", path.display()))?,
        ))),
        None => None,
    };
    let mut l1_config = L1Config::new(Arc::clone(&config.l1_chain));
    l1_config.slot_duration_override = config.l1_slot_duration_override;
    l1_config.verifier_l1_confs = config.verifier_confs;
    let pipeline = Derivation::new(Arc::clone(&config.rollup), l1_config, l1.clone(), Arc::clone(&engine))?;
    let mut driver = Driver::new(
        EngineDriver::new(Arc::clone(&config.rollup), Arc::clone(&engine)),
        pipeline,
        Arc::new(l1.clone()) as Arc<dyn L1Blocks + Send + Sync>,
        safedb.clone(),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let (events, event_rx) = mpsc::sync_channel::<Event>(EVENT_BUFFER);
    let mut threads = Vec::new();

    // Gossip starts first so the RPC can report on it.
    let (gossip, payloads) = Gossip::start(Arc::clone(&config.rollup), signer, &gossip_args)
        .map_err(|error| format!("gossip: {error}"))?;
    let gossip = Arc::new(gossip);

    let rpc = if rpc_args.disabled {
        None
    } else {
        let (admin_payloads, admin_rx) = mpsc::channel::<Box<BaseExecutionPayloadEnvelope>>();
        let rpc = serve(
            &rpc_args,
            Arc::clone(&config.rollup),
            engine,
            Arc::clone(&driver.published),
            safedb,
            Some(admin_payloads),
            Some(Arc::clone(&gossip)),
        )
        .map_err(|error| format!("rpc: {error}"))?;
        eprintln!("tiger-cl: rpc on {}", rpc.local_addr());
        let forward = events.clone();
        threads.push(
            thread::Builder::new()
                .name("cl-rpc-admin".into())
                .spawn(move || {
                    while let Ok(envelope) = admin_rx.recv() {
                        if forward.send(Event::AdminUnsafePayload(envelope)).is_err() {
                            return;
                        }
                    }
                })
                .map_err(|error| error.to_string())?,
        );
        Some(rpc)
    };

    let forward = events.clone();
    threads.push(
        thread::Builder::new()
            .name("cl-gossip-in".into())
            .spawn(move || {
                while let Ok(payload) = payloads.recv() {
                    let envelope: BaseExecutionPayloadEnvelope = payload.into();
                    if forward.send(Event::UnsafePayload(Box::new(envelope))).is_err() {
                        return;
                    }
                }
            })
            .map_err(|error| error.to_string())?,
    );

    let signer_gossip = Arc::clone(&gossip);
    threads.push(
        crate::spawn_l1_watcher(
            Arc::clone(&config.rollup),
            Arc::new(l1) as Arc<dyn L1Blocks + Send + Sync>,
            WatcherConfig {
                verifier_confs: config.verifier_confs,
                finalized_poll_interval: config.finalized_poll_interval,
                l1_slot: Duration::from_secs(config.l1_slot_duration_override.unwrap_or(L1_SLOT_SECONDS)),
            },
            events,
            Box::new(move |signer| signer_gossip.set_unsafe_signer(signer)),
            Arc::clone(&stop),
        )
        .map_err(|error| error.to_string())?,
    );

    let driver_stop = Arc::clone(&stop);
    threads.push(
        thread::Builder::new()
            .name("cl-driver".into())
            .spawn(move || {
                // A panic would leave the node up without its consensus layer: exit for crash
                // recovery instead, as on an error.
                let driven = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drive(&mut driver, &event_rx, &driver_stop)));
                match driven {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        eprintln!("tiger-cl: fatal: {error}");
                        std::process::exit(1);
                    }
                    Err(_) => {
                        eprintln!("tiger-cl: fatal: the driver panicked; exiting for crash recovery");
                        std::process::exit(101);
                    }
                }
            })
            .map_err(|error| error.to_string())?,
    );
    Ok(Cl { stop, rpc, gossip, threads })
}

fn apply(driver: &mut Driver<Derivation>, event: Event) -> Result<(), String> {
    if let Event::L1Head { head, .. } = &event {
        driver.derivation.pipeline.set_l1_head(*head);
    }
    driver.handle(event)
}

/// The driver loop: takes every pending input between steps, so gossip and L1 heads are not
/// held up by a long derivation run, and sleeps when idle.
fn drive(
    driver: &mut Driver<Derivation>,
    events: &mpsc::Receiver<Event>,
    stop: &AtomicBool,
) -> Result<(), String> {
    driver.bootstrap();
    let mut next_status = std::time::Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if std::time::Instant::now() >= next_status {
            next_status = std::time::Instant::now() + STATUS_INTERVAL;
            let heads = driver.heads;
            eprintln!(
                "tiger-cl: unsafe {} safe {} finalized {} l1 origin {} l1 head {} el synced {} queue {}",
                heads.sync.unsafe_head.block_info.number,
                heads.sync.safe_head.block_info.number,
                heads.sync.finalized_head.block_info.number,
                heads.derivation_origin.map_or(0, |b| b.number),
                heads.l1_head.map_or(0, |b| b.number),
                heads.el_sync_finished,
                heads.engine_queue,
            );
        }
        while let Ok(event) = events.try_recv() {
            apply(driver, event)?;
        }
        if driver.step()? {
            continue;
        }
        match events.recv_timeout(Duration::from_millis(500)) {
            Ok(event) => apply(driver, event)?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
    Ok(())
}
