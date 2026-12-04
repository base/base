//! The shadow thread, read by a recorder installed for this test binary alone: it records on
//! its own thread.

use std::{collections::HashMap, num::NonZeroUsize, sync::Arc, thread, time::Duration};

use alloy_primitives::{B256, TxHash, U256};
use base_common_genesis::BaseUpgrade;
use base_execution_payload_builder::ShadowBuilds;
use base_mempool_actor::{
    BuildAttributes, ChainSource, Mempool, MempoolConfig, Verdict,
    test_utils::{CHAIN_ID, GWEI, MemoryChain, hash_of, signer, transfer},
};
use base_mempool_check::test_utils::MemoryState;
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio::{runtime::Runtime, sync::oneshot};

/// Metric values by name and label values, summed over snapshots; a histogram counts its
/// samples.
#[derive(Debug, Default)]
struct Totals(HashMap<(String, Vec<String>), f64>);

impl Totals {
    /// Adds what was recorded since the last snapshot, which a snapshot drains.
    fn add(&mut self, snapshotter: &Snapshotter) {
        for (key, _, _, value) in snapshotter.snapshot().into_vec() {
            let labels = key.key().labels().map(|label| label.value().to_owned()).collect();
            let total = self.0.entry((key.key().name().to_owned(), labels)).or_default();
            *total += match value {
                DebugValue::Counter(value) => value as f64,
                DebugValue::Histogram(samples) => samples.len() as f64,
                DebugValue::Gauge(_) => 0.0,
            };
        }
    }

    fn get(&self, name: &str, labels: &[&str]) -> f64 {
        let labels = labels.iter().map(|label| (*label).to_owned()).collect();
        self.0.get(&(name.to_owned(), labels)).copied().unwrap_or_default()
    }
}

/// Starts a shadow build once the thread waits for one, and returns its sender with the
/// number of builds dropped meanwhile.
fn start_when_idle(
    shadow: &ShadowBuilds,
    parent: B256,
    attributes: BuildAttributes,
) -> (oneshot::Sender<Vec<TxHash>>, u32) {
    let mut dropped = 0;
    loop {
        if let Some(included) = shadow.start(parent, attributes) {
            return (included, dropped);
        }
        dropped += 1;
        thread::sleep(Duration::from_millis(1));
    }
}

/// Each build the thread takes is timed once, and the block's pool transactions are counted
/// by whether the mempool offered them. While the thread waits for a block, it is busy: a
/// build is dropped at once, so a stalled thread never holds up the live block.
#[test]
fn the_shadow_thread_compares_each_build_and_drops_one_while_busy() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    recorder.install().expect("the only recorder of this binary");

    let mut state = MemoryState::default();
    state.fund(signer(0).address(), U256::from(10u128.pow(24)));
    let chain = Arc::new(MemoryChain::new(state, BaseUpgrade::Jovian, &[]));
    let config =
        MempoolConfig { workers: NonZeroUsize::new(1).unwrap(), ..MempoolConfig::new(CHAIN_ID) };
    let (mempool, threads) =
        Mempool::start(config, Arc::clone(&chain) as Arc<dyn ChainSource>).unwrap();
    let tx = transfer(&signer(0), 0, 2 * GWEI, GWEI);
    let offered = hash_of(&tx);
    let verdicts = Runtime::new().unwrap().block_on(mempool.submit(vec![tx]));
    assert_eq!(verdicts, vec![Verdict::Held]);

    let shadow = ShadowBuilds::spawn(mempool.clone()).unwrap();
    let head = chain.tip_hash();
    let attributes = chain.attributes_after(head);
    let (included, mut dropped) = start_when_idle(&shadow, head, attributes);
    assert!(shadow.start(head, attributes).is_none(), "a busy thread drops the build");
    dropped += 1;
    let not_offered = B256::repeat_byte(1);
    included.send(vec![offered, not_offered]).unwrap();

    let mut totals = Totals::default();
    for _ in 0..1_000 {
        totals.add(&snapshotter);
        if totals.get("mempool.shadow_included", &["absent"]) > 0.0 {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(totals.get("mempool.shadow_included", &["offered"]), 1.0);
    assert_eq!(totals.get("mempool.shadow_included", &["absent"]), 1.0);
    assert_eq!(totals.get("mempool.build_seconds", &[]), 1.0);
    assert_eq!(totals.get("mempool.shadow_dropped", &[]), f64::from(dropped));

    drop(shadow);
    mempool.stop();
    threads.join().unwrap();
}
