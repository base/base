//! The L1 watcher: base-consensus's `L1WatcherActor` (crates/consensus/service/src/actors/
//! l1_watcher) on a thread. It polls the L1 head every 4 s and the safe and finalized blocks at
//! the finalized poll interval, reports each change to the driver, delays derivation heads by
//! the verifier confirmations, and reads the system config's logs at each derivation head for
//! unsafe block signer updates.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
    },
    thread,
    time::{Duration, Instant},
};

use alloy_primitives::Address;
use base_common_genesis::{
    BaseFeature, RollupConfig, SystemConfigLog, SystemConfigUpdate, UnsafeBlockSignerUpdate,
};
use base_protocol::BlockInfo;

use crate::{Event, HEAD_POLL_INTERVAL, L1Blocks, L1Label};

/// The first and largest pause between log fetch retries.
const LOG_BACKOFF: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(5));
/// How often a stuck log fetch checks whether its block was reorged out.
const REORG_CHECK_INTERVAL: Duration = Duration::from_secs(12);

/// The watcher's settings.
#[derive(Debug, Clone, Copy)]
pub struct WatcherConfig {
    /// `--l1.verifier-confs`.
    pub verifier_confs: u64,
    /// The safe and finalized poll interval.
    pub finalized_poll_interval: Duration,
}

/// Starts the watcher thread. It sends [`Event`]s to the driver and unsafe block signer updates
/// to `on_signer`, and stops when `stop` is set or the driver hangs up.
pub fn spawn(
    rollup: Arc<RollupConfig>,
    l1: Arc<dyn L1Blocks + Send + Sync>,
    config: WatcherConfig,
    events: SyncSender<Event>,
    on_signer: Box<dyn Fn(Address) + Send>,
    stop: Arc<AtomicBool>,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new().name("cl-l1-watcher".into()).spawn(move || {
        let mut watcher = Watcher { rollup, l1, config, events, on_signer, stop, last: [None; 3] };
        watcher.run();
    })
}

struct Watcher {
    rollup: Arc<RollupConfig>,
    l1: Arc<dyn L1Blocks + Send + Sync>,
    config: WatcherConfig,
    events: SyncSender<Event>,
    on_signer: Box<dyn Fn(Address) + Send>,
    stop: Arc<AtomicBool>,
    /// The last head, safe and finalized blocks reported.
    last: [Option<BlockInfo>; 3],
}

impl Watcher {
    fn run(&mut self) {
        let mut next_head = Instant::now();
        let mut next_finality = Instant::now();
        while !self.stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            if now >= next_finality {
                next_finality = now + self.config.finalized_poll_interval;
                if self.poll(L1Label::Safe).is_err() || self.poll(L1Label::Finalized).is_err() {
                    return;
                }
            }
            if now >= next_head {
                next_head = now + HEAD_POLL_INTERVAL;
                if self.poll(L1Label::Latest).is_err() {
                    return;
                }
            }
            let wake = next_head.min(next_finality);
            thread::sleep(wake.saturating_duration_since(Instant::now()).min(Duration::from_millis(250)));
        }
    }

    /// Polls one label and reports a change. `Err` when the driver is gone.
    fn poll(&mut self, label: L1Label) -> Result<(), ()> {
        let index = label as usize;
        let block = match self.l1.block_by_label(label) {
            Ok(Some(block)) => block,
            Ok(None) => return Ok(()),
            Err(error) => {
                eprintln!("tiger-cl: L1 {label:?} poll failed: {error}");
                return Ok(());
            }
        };
        if self.last[index] == Some(block) {
            return Ok(());
        }
        self.last[index] = Some(block);
        match label {
            L1Label::Safe => self.events.send(Event::L1Safe(block)).map_err(|_| ()),
            L1Label::Finalized => self.events.send(Event::L1Finalized(block)).map_err(|_| ()),
            L1Label::Latest => self.new_head(block),
        }
    }

    fn new_head(&mut self, head: BlockInfo) -> Result<(), ()> {
        let confs = self.config.verifier_confs;
        let derivation = if confs > 0 && head.number >= confs {
            match self.l1.block_by_number(head.number - confs) {
                Ok(Some(block)) => block,
                Ok(None) | Err(_) => {
                    eprintln!("tiger-cl: delayed L1 block {} not found; skipping head", head.number - confs);
                    return Ok(());
                }
            }
        } else {
            head
        };
        self.events.send(Event::L1Head { head, derivation }).map_err(|_| ())?;
        self.signer_updates(derivation);
        Ok(())
    }

    /// Reads the system config's logs at `block` and applies unsafe block signer updates. Retries
    /// with backoff until the logs arrive, the block is reorged out, or the watcher stops.
    fn signer_updates(&mut self, block: BlockInfo) {
        let mut backoff = LOG_BACKOFF.0;
        let mut next_reorg_check = Instant::now() + REORG_CHECK_INTERVAL;
        let logs = loop {
            match self.l1.logs(self.rollup.l1_system_config_address, block.hash) {
                Ok(logs) => break logs,
                Err(error) => eprintln!("tiger-cl: system config logs at {}: {error}", block.number),
            }
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            if Instant::now() >= next_reorg_check {
                if let Ok(Some(canonical)) = self.l1.block_by_number(block.number)
                    && canonical.hash != block.hash
                {
                    return;
                }
                next_reorg_check = Instant::now() + REORG_CHECK_INTERVAL;
            }
            thread::sleep(backoff);
            backoff = (backoff * 2).min(LOG_BACKOFF.1);
        };
        let ecotone = self.rollup.is_feature_active_cascading(BaseFeature::BlobAwareL1Fees, block.timestamp);
        for log in logs {
            if let Ok(SystemConfigUpdate::UnsafeBlockSigner(UnsafeBlockSignerUpdate { unsafe_block_signer })) =
                SystemConfigLog::new(log, ecotone).build()
            {
                (self.on_signer)(unsafe_block_signer);
            }
        }
    }
}
