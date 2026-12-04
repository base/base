//! The mempool's metrics, read by a recorder installed for this test binary alone: the actor
//! records them on its own thread.

use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use alloy_primitives::U256;
use base_common_genesis::BaseUpgrade;
use base_mempool_actor::{
    ChainSource, Mempool, MempoolConfig, Verdict,
    test_utils::{CHAIN_ID, GWEI, MemoryChain, signer, transfer},
};
use base_mempool_check::test_utils::MemoryState;
use metrics_util::{
    CompositeKey, MetricKind,
    debugging::{DebugValue, DebuggingRecorder},
};

type Snapshot =
    Vec<(CompositeKey, Option<metrics::Unit>, Option<metrics::SharedString>, DebugValue)>;

/// The value of the metric `name` of `kind`, with a label equal to `label` when given; for a
/// histogram, its number of samples.
fn value(snapshot: &Snapshot, kind: MetricKind, name: &str, label: Option<&str>) -> f64 {
    let found = snapshot.iter().find(|(key, _, _, _)| {
        key.kind() == kind
            && key.key().name() == name
            && label.is_none_or(|label| key.key().labels().any(|l| l.value() == label))
    });
    match found.map(|(_, _, _, value)| value) {
        Some(DebugValue::Counter(value)) => *value as f64,
        Some(DebugValue::Gauge(value)) => value.into_inner(),
        Some(DebugValue::Histogram(samples)) => samples.len() as f64,
        other => panic!("{name}: {other:?}"),
    }
}

/// A Ready admission shows in the size gauges and in the latency to Ready, a Parked one or a
/// duplicate only in the gauges, a build's round trip is timed, and a build on a parent the
/// node dropped is counted.
#[tokio::test]
async fn a_recorder_sees_admissions_and_a_build_on_a_dropped_parent() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    recorder.install().expect("the only recorder of this binary");

    let mut state = MemoryState::default();
    state.fund(signer(0).address(), U256::from(10u128.pow(24)));
    state.fund(signer(1).address(), U256::from(10u128.pow(24)));
    let chain = Arc::new(MemoryChain::new(state, BaseUpgrade::Jovian, &[]));
    let config =
        MempoolConfig { workers: NonZeroUsize::new(1).unwrap(), ..MempoolConfig::new(CHAIN_ID) };
    let (mempool, threads) =
        Mempool::start(config, Arc::clone(&chain) as Arc<dyn ChainSource>).unwrap();
    // The second transaction leaves a nonce gap, so it is Parked.
    let txs =
        vec![transfer(&signer(0), 0, 2 * GWEI, GWEI), transfer(&signer(1), 1, 2 * GWEI, GWEI)];
    assert_eq!(mempool.submit(txs.clone()).await, vec![Verdict::Held, Verdict::Held]);
    assert_eq!(mempool.submit(txs).await, vec![Verdict::Held, Verdict::Held], "duplicates");

    let dropped = chain.tip_hash();
    let head = chain.extend_empty(dropped, 1);
    chain.set_tip(head);
    mempool.chain_changed();
    while mempool.head().id().hash != head {
        std::thread::sleep(Duration::from_millis(1));
    }
    chain.forget(dropped);
    assert!(mempool.build(dropped, chain.attributes_after(dropped)).is_none());

    // The gauges are set after each message, so the build's answer follows those of the
    // admission and of the new head. A snapshot drains the recorder: take one.
    let snapshot = snapshotter.snapshot().into_vec();
    assert_eq!(value(&snapshot, MetricKind::Gauge, "mempool.txs", Some("ready")), 1.0);
    assert_eq!(value(&snapshot, MetricKind::Gauge, "mempool.txs", Some("parked")), 1.0);
    let latencies = value(&snapshot, MetricKind::Histogram, "mempool.ready_latency", None);
    assert_eq!(latencies, 1.0);
    let unknown = value(&snapshot, MetricKind::Counter, "mempool.build_parent_unknown", None);
    assert_eq!(unknown, 1.0);
    assert_eq!(value(&snapshot, MetricKind::Histogram, "mempool.build_seconds", None), 1.0);
    mempool.stop();
    threads.join().unwrap();
}
