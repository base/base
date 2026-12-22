//! Direct Tier-0 invariant tests for currently-untested strategy.md labels.

use alloy_consensus::Header as ConsensusHeader;
use alloy_eips::BlockNumberOrTag;
use alloy_primitives::B256;
use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};
use base_consensus_derive::test_utils::{TestPipeline, TestPollingTraversal};
use base_consensus_safedb::SafeHeadResponse;
use base_protocol::{BlockInfo, L2BlockInfo};
#[cfg(feature = "metrics")]
use metrics_util::debugging::{DebugValue, DebuggingRecorder};

use super::{Driver, EngineClientCall, HarnessBuilder, ScriptedForkchoiceResponse};
use crate::{DerivationState, EngineActorRequest, NodeMode};

fn valid_fcu() -> ScriptedForkchoiceResponse {
    ScriptedForkchoiceResponse::Ok(ForkchoiceUpdated {
        payload_status: PayloadStatus {
            status: PayloadStatusEnum::Valid,
            latest_valid_hash: Some(B256::ZERO),
        },
        payload_id: None,
    })
}

fn invalid_fcu() -> ScriptedForkchoiceResponse {
    ScriptedForkchoiceResponse::Ok(ForkchoiceUpdated {
        payload_status: PayloadStatus {
            status: PayloadStatusEnum::Invalid { validation_error: "test-invalid".into() },
            latest_valid_hash: Some(B256::ZERO),
        },
        payload_id: None,
    })
}

fn syncing_fcu() -> ScriptedForkchoiceResponse {
    ScriptedForkchoiceResponse::Ok(ForkchoiceUpdated {
        payload_status: PayloadStatus {
            status: PayloadStatusEnum::Syncing,
            latest_valid_hash: Some(B256::ZERO),
        },
        payload_id: None,
    })
}

fn hash_for(number: u64) -> B256 {
    debug_assert!(number <= u8::MAX as u64, "fake block hash encoding wraps above 255");
    B256::from([number as u8; 32])
}

fn block(number: u64, parent_hash: B256, hash: B256, timestamp: u64) -> BlockInfo {
    BlockInfo { number, hash, parent_hash, timestamp }
}

#[tokio::test(start_paused = true)]
async fn v2_bootstrap_consistency() {
    // Invariant V2: bootstrap heads consistent; EL sync completion behavior only after derivation progress.
    let mut driver = Driver::new();
    let initial_safe = block(3, hash_for(2), hash_for(3), 3);
    let node_id = driver
        .spawn_node(
            NodeMode::Validator,
            HarnessBuilder::new()
                .with_reset_recovery_support()
                .with_initial_safedb([SafeHeadResponse {
                    l1_block: initial_safe.id(),
                    safe_head: initial_safe.id(),
                }])
                .with_scripted_el_responses([
                    syncing_fcu(),
                    valid_fcu(),
                    valid_fcu(),
                    valid_fcu(),
                    valid_fcu(),
                    valid_fcu(),
                ]),
        )
        .await;

    let (fake_l1, safedb) = {
        let harness = driver.harness(node_id);
        (harness.fake_l1().clone(), harness.fake_safedb_handle().clone())
    };

    let boot_latest = safedb.latest().await.expect("expected pre-populated safedb entry");
    assert_eq!(boot_latest.safe_head.number, 3, "bootstrap must start from seeded safe head");

    for _ in 0..20 {
        driver.tick(1).await;
        let safe_now = driver
            .snapshot()
            .await
            .nodes
            .get(node_id)
            .map(|node| node.safe_head_number)
            .unwrap_or_default();
        assert_eq!(safe_now, 3, "without new L1 activity, bootstrap safe head must remain stable");
    }

    fake_l1.extend(block(4, hash_for(3), hash_for(4), 4)).await;
    driver.tick(20).await;
    fake_l1.extend(block(5, hash_for(4), hash_for(5), 5)).await;

    let mut saw_transition_to_derived_progress = false;
    let mut transition_count = 0_u64;
    let mut last_was_progressed = false;
    for _ in 0..120 {
        let safe_now = driver
            .snapshot()
            .await
            .nodes
            .get(node_id)
            .map(|node| node.safe_head_number)
            .unwrap_or_default();
        let progressed = safe_now > 3;
        if progressed && !last_was_progressed {
            transition_count += 1;
        }
        saw_transition_to_derived_progress |= progressed;
        last_was_progressed = progressed;
        driver.tick(1).await;
    }

    assert!(
        saw_transition_to_derived_progress,
        "expected derivation-driven progress after L1 extension"
    );
    assert_eq!(
        transition_count, 1,
        "V2 violated: expected a single bootstrap->derived progression transition",
    );
}

#[tokio::test(start_paused = true)]
async fn l4_confirmations_observed_by_derivation() {
    // Invariant L4: applied attributes eventually surface as safe-head confirmations.
    let mut driver = Driver::new();
    let node_id = driver
        .spawn_node(
            NodeMode::Validator,
            HarnessBuilder::new().with_scripted_el_responses((0..32).map(|_| valid_fcu())),
        )
        .await;

    let (fake_l1, fake_engine_handle) = {
        let harness = driver.harness(node_id);
        (harness.fake_l1().clone(), harness.fake_engine_handle().clone())
    };

    // extend() injects one synthetic FCU log entry per call; real
    // engine-originated FCUs appear after that, so skip pre_extend_count+1 entries.
    let pre_extend_count = fake_engine_handle.call_count();
    let safe_1 = fake_l1.extend(block(1, B256::ZERO, hash_for(1), 1)).await;

    driver
        .await_progress(
            |snapshot| {
                snapshot.nodes.get(node_id).map(|node| node.safe_head_number >= 1).unwrap_or(false)
            },
            100,
        )
        .await
        .expect("safe head did not advance for derivation confirmation check");

    let calls = fake_engine_handle.calls();
    let saw_safe_confirmation = calls[pre_extend_count + 1..].iter().any(|call| {
        matches!(
            call,
            EngineClientCall::ForkChoiceUpdatedV3 { fcs, .. }
                if fcs.safe_block_hash == safe_1.block_info.hash
        )
    });
    assert!(
        saw_safe_confirmation,
        "expected engine-originated FCU safe-head confirmation for derived block"
    );
}

#[tokio::test(start_paused = true)]
async fn l5_no_cross_actor_deadlock() {
    // Invariant L5: no wait-for cycle across engine/derivation/network actors.
    let mut driver = Driver::new();
    let node_id = driver
        .spawn_node(
            NodeMode::Validator,
            HarnessBuilder::new().with_reset_recovery_support().with_scripted_el_responses([
                syncing_fcu(),
                valid_fcu(),
                valid_fcu(),
                valid_fcu(),
                valid_fcu(),
                valid_fcu(),
                valid_fcu(),
            ]),
        )
        .await;

    let fake_l1 = driver.harness(node_id).fake_l1().clone();

    fake_l1.extend(block(1, B256::ZERO, hash_for(1), 1)).await;
    fake_l1.extend(block(2, hash_for(1), hash_for(2), 2)).await;
    fake_l1.extend(block(3, hash_for(2), hash_for(3), 3)).await;

    let mut safe_number = 0u64;
    for _ in 0..200 {
        driver.tick(1).await;
        safe_number = driver
            .snapshot()
            .await
            .nodes
            .get(node_id)
            .map(|node| node.safe_head_number)
            .unwrap_or_default();
        if safe_number >= 3 {
            break;
        }
    }

    assert!(safe_number >= 3, "L5 violated: safe-head did not reach block 3 after 200 ticks");
}

#[tokio::test(start_paused = true)]
async fn sequencer_recovers_when_el_becomes_ready_after_bootstrap_probe() {
    let mut driver = Driver::new();
    let initial_head = L2BlockInfo {
        block_info: block(100, hash_for(99), hash_for(100), 100),
        ..Default::default()
    };
    let node_id = driver
        .spawn_node(
            NodeMode::Sequencer,
            HarnessBuilder::new()
                .with_reset_recovery_support()
                .with_sequencer_stopped(true)
                .with_initial_l2_head(initial_head)
                .with_scripted_el_responses(
                    std::iter::once(syncing_fcu()).chain((0..16).map(|_| valid_fcu())),
                ),
        )
        .await;

    driver.tick(20).await;
    assert!(
        !driver.harness(node_id).latest_engine_state().el_sync_finished,
        "bootstrap Syncing response must leave EL sync incomplete"
    );

    let l1_head = block(1, B256::ZERO, hash_for(1), 1);
    driver
        .harness(node_id)
        .derivation_request_sender()
        .send(crate::DerivationActorRequest::ProcessL1HeadUpdateRequest(Box::new(l1_head)))
        .await
        .expect("derivation actor must accept the L1 head");
    driver.tick(100).await;

    assert_eq!(
        driver.harness(node_id).derivation_state().await,
        crate::DerivationState::AwaitingELSyncCompletion,
        "L1 activity alone must not bypass the EL sync gate"
    );
    assert_eq!(
        driver.harness(node_id).latest_safe_head_number().await,
        0,
        "derivation must not advance before the EL confirms readiness"
    );

    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    for _ in 0..200 {
        if driver.harness(node_id).latest_engine_state().el_sync_finished {
            break;
        }
        driver.tick(1).await;
    }

    assert!(
        driver.harness(node_id).latest_engine_state().el_sync_finished,
        "sequencer did not automatically re-probe after the EL became ready"
    );
    assert_eq!(
        driver.harness(node_id).derivation_state().await,
        crate::DerivationState::AwaitingL1Data,
        "sync completion must automatically unblock derivation and attempt catch-up"
    );
}

#[tokio::test(start_paused = true)]
async fn e2e_invalid_fcu_reset_and_recovery() {
    // Regression: 2026-06-25 mainnet incident.
    //
    // When the EL returns INVALID for a forkchoice update the engine actor must escalate the
    // error to Reset (not Temporary). Before the fix the error was classified Temporary and the
    // actor retried the same invalid FCU forever, wedging the node until manual restart.
    //
    // Observable difference (on the head hash of the FCU that follows the INVALID one):
    //   pre-fix  (Temporary): the engine retries the SAME poisoned head in place — every FCU
    //                         carries derived block 1, never resetting.
    //   post-fix (Reset):     INVALID escalates to Reset, the forkchoice is re-derived from
    //                         genesis, so a subsequent FCU carries the genesis head instead.
    let mut driver = Driver::new();
    let node_id = driver
        .spawn_node(
            NodeMode::Validator,
            HarnessBuilder::new()
                .with_reset_recovery_support()
                .with_pipeline(|pipeline| pipeline.l2_chain_provider.system_config_misses = 2)
                .with_scripted_el_responses([invalid_fcu(), valid_fcu()]),
        )
        .await;

    let (engine_tx, fake_engine_handle, fake_l1) = {
        let harness = driver.harness(node_id);
        (
            harness.engine_request_sender(),
            harness.fake_engine_handle().clone(),
            harness.fake_l1().clone(),
        )
    };

    // Send ProcessDerivedAttributesRequest directly instead of via fake_l1.extend().
    // fake_l1.extend() calls inject_fcu_v3_call() which pops the first scripted response before
    // the engine actor ever calls fork_choice_updated_v3(), defeating the test.
    let (attributes, poisoned) = fake_l1.derive(block(1, B256::ZERO, hash_for(1), 1));
    engine_tx
        .send(EngineActorRequest::ProcessDerivedAttributesRequest(Box::new(attributes)))
        .await
        .expect("engine actor must accept the derived attributes");

    // Two unavailable config reads delay pipeline acceptance by 100 + 200 ms.
    driver.tick(299).await;
    assert!(matches!(
        driver.harness(node_id).derivation_state().await,
        DerivationState::AwaitingSignal | DerivationState::AwaitingSignalAndELSync
    ));
    driver.tick(200).await;
    assert_eq!(driver.harness(node_id).derivation_state().await, DerivationState::AwaitingL1Data);
    // The reset echo is not a locally derived safe head and the harness configures no L1 block
    // zero anchor, so the accepted genesis reset leaves SafeDB empty.
    assert!(driver.harness(node_id).fake_safedb_handle().latest().await.is_none());

    let fcu_heads: Vec<B256> = fake_engine_handle
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            EngineClientCall::ForkChoiceUpdatedV3 { fcs, .. } => Some(fcs.head_block_hash),
            _ => None,
        })
        .collect();

    assert_eq!(
        fcu_heads.first().copied(),
        Some(poisoned.block_info.hash),
        "expected the first FCU to carry the poisoned head {:?}, got {:?}",
        poisoned.block_info.hash,
        fcu_heads.first()
    );

    let genesis_head = ConsensusHeader::default().hash_slow();
    assert_eq!(
        fcu_heads.get(1).copied(),
        Some(genesis_head),
        "expected the FCU following the INVALID one to carry the genesis head {genesis_head:?} \
         (reset re-derived the forkchoice); got {:?}. pre-fix (Temporary) retries the poisoned \
         head {:?} in place instead of resetting. full heads: {fcu_heads:?}",
        fcu_heads.get(1),
        poisoned.block_info.hash
    );
}

fn traversal(pipeline: &mut TestPipeline) -> &mut TestPollingTraversal {
    let channels = pipeline.attributes.prev.prev.as_mut().expect("batch stage not activated");
    &mut channels.prev.prev.prev.as_mut().expect("channel stage not activated").prev.prev
}

async fn spawn_with_derived_block(
    driver: &mut Driver,
    configure: impl FnOnce(&mut TestPipeline),
    responses: Vec<ScriptedForkchoiceResponse>,
) -> usize {
    let builder = HarnessBuilder::new()
        .with_reset_recovery_support()
        .with_pipeline(configure)
        .with_scripted_el_responses(responses);
    let node_id = driver.spawn_node(NodeMode::Validator, builder).await;
    let harness = driver.harness(node_id);
    let (attributes, _) = harness.fake_l1().derive(block(1, B256::ZERO, hash_for(1), 1));
    harness
        .engine_request_sender()
        .send(EngineActorRequest::ProcessDerivedAttributesRequest(Box::new(attributes)))
        .await
        .unwrap();
    node_id
}

#[tokio::test(start_paused = true)]
async fn repeated_step_reorg_backs_off_engine_resets() {
    let mut driver = Driver::new();
    let node_id = spawn_with_derived_block(
        &mut driver,
        // L1 block 1 does not build on the origin, so every replay detects the same reorg.
        |pipeline| {
            traversal(pipeline).data_source.insert_block(1, block(1, hash_for(9), hash_for(1), 1))
        },
        (0..8).map(|_| valid_fcu()).collect(),
    )
    .await;
    // Each engine reset reads the finalized label once.
    let resets = |driver: &Driver| {
        driver
            .harness(node_id)
            .fake_engine_handle()
            .calls()
            .iter()
            .filter(|call| {
                matches!(call, EngineClientCall::L2BlockByLabel(BlockNumberOrTag::Finalized))
            })
            .count()
    };
    // Startup resets the engine once, then each step reorg requests another reset. The first
    // is immediate and replays of the same reorg wait 100, 200 and 400 ms.
    for (expected, delay) in [(2, 0u64), (3, 100), (4, 200), (5, 400)] {
        if delay > 0 {
            driver.tick(delay - 10).await;
            assert_eq!(resets(&driver), expected - 1, "reset before the {delay} ms backoff");
        }
        for _ in 0..20 {
            if resets(&driver) == expected {
                break;
            }
            driver.tick(1).await;
        }
        assert_eq!(resets(&driver), expected, "no reset after the {delay} ms backoff");
    }
    assert_eq!(driver.harness(node_id).derivation_state().await, DerivationState::AwaitingSignal);
}

#[tokio::test(start_paused = true)]
async fn critical_reset_failure_stops_derivation() {
    #[cfg(feature = "metrics")]
    let recorder = DebuggingRecorder::new();
    #[cfg(feature = "metrics")]
    let snapshotter = recorder.snapshotter();
    #[cfg(feature = "metrics")]
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut driver = Driver::new();
    // The batch stage cannot select its active stage without an L1 origin.
    let node_id = spawn_with_derived_block(
        &mut driver,
        |pipeline| traversal(pipeline).block = None,
        vec![invalid_fcu(), valid_fcu()],
    )
    .await;
    driver.tick(200).await;
    assert!(driver.harness(node_id).derivation_request_sender().is_closed());
    // A closed channel alone would also pass on an invalid transition or a send failure.
    #[cfg(feature = "metrics")]
    {
        let critical = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(key, ..)| key.key().name() == "base_node.derivation_critical_errors")
            .map(|(.., value)| value);
        assert_eq!(critical, Some(DebugValue::Counter(1)));
    }
}
