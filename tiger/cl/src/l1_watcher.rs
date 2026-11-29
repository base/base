//! The L1 watcher: base-consensus's `L1WatcherActor` (crates/consensus/service/src/actors/
//! l1_watcher) on a thread. It polls the L1 head every 4 s, phased to the head's timestamp (see
//! [`next_head_poll`]), and the safe and finalized blocks at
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
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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

/// How long after a slot's start a head poll is placed: the new block has usually propagated by
/// then.
pub const HEAD_POLL_OFFSET: Duration = Duration::from_secs(1);

/// The head poll interval while the next L1 block is due but the RPC does not serve it yet.
pub const HEAD_POLL_RETRY: Duration = Duration::from_millis(500);

/// The wait until the next L1 head poll. Polls keep the [`HEAD_POLL_INTERVAL`] cadence but are
/// placed at `head_timestamp + HEAD_POLL_OFFSET + k * HEAD_POLL_INTERVAL`, so one poll lands
/// about a second after each new block instead of at a phase fixed by the start time. From one
/// `slot` after the head until the next phased poll after that, the next block is due and an
/// RPC that serves it late (a load-balanced provider) is polled every [`HEAD_POLL_RETRY`]
/// instead. Without a head yet, the wait is the plain interval. `now` is unix time.
pub fn next_head_poll(now: Duration, head_timestamp: Option<u64>, slot: Duration) -> Duration {
    let Some(head_timestamp) = head_timestamp else { return HEAD_POLL_INTERVAL };
    let anchor = Duration::from_secs(head_timestamp) + HEAD_POLL_OFFSET;
    if now < anchor {
        return (anchor - now).min(HEAD_POLL_INTERVAL);
    }
    let interval = HEAD_POLL_INTERVAL.as_millis();
    let since = (now - anchor).as_millis();
    let phased = Duration::from_millis(u64::try_from(interval - since % interval).expect("below the interval"));
    let due = anchor + slot;
    if now >= due && now < due + HEAD_POLL_INTERVAL { phased.min(HEAD_POLL_RETRY) } else { phased }
}

fn unix_now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// The watcher's settings.
#[derive(Debug, Clone, Copy)]
pub struct WatcherConfig {
    /// `--l1.verifier-confs`.
    pub verifier_confs: u64,
    /// The safe and finalized poll interval.
    pub finalized_poll_interval: Duration,
    /// The L1 slot duration, which sets when the next head is due.
    pub l1_slot: Duration,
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
                if self.poll(L1Label::Latest).is_err() {
                    return;
                }
                let head_timestamp = self.last[L1Label::Latest as usize].map(|head| head.timestamp);
                next_head = Instant::now() + next_head_poll(unix_now(), head_timestamp, self.config.l1_slot);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_polls_are_phased_to_the_head_timestamp() {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        let poll = |now, head| next_head_poll(now, head, s(12));
        assert_eq!(poll(s(1000), None), HEAD_POLL_INTERVAL);
        // Head at 1000: polls at 1001, 1005, 1009, then every 0.5 s from 1013 (the next block is
        // due) until 1017, then 1017, 1021, ...
        assert_eq!(poll(ms(1_000_200), Some(1000)), ms(800));
        assert_eq!(poll(s(1001), Some(1000)), s(4));
        assert_eq!(poll(ms(1_004_900), Some(1000)), ms(100));
        assert_eq!(poll(ms(1_009_500), Some(1000)), ms(3_500));
        assert_eq!(poll(s(1013), Some(1000)), HEAD_POLL_RETRY);
        assert_eq!(poll(ms(1_016_800), Some(1000)), ms(200));
        assert_eq!(poll(s(1017), Some(1000)), s(4));
        // A head timestamp ahead of the local clock never waits longer than the interval.
        assert_eq!(poll(s(990), Some(1000)), HEAD_POLL_INTERVAL);
    }
}
