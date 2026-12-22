use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::{Address, B256, utils::parse_ether};
use alloy_rpc_types_engine::{ExecutionPayloadV1, PayloadStatusEnum};
use alloy_transport::TransportErrorKind;
use async_trait::async_trait;
use base_common_consensus::BaseTxEnvelope;
use base_common_genesis::{BaseUpgradeConfig, ChainGenesis, RollupConfig, UpgradeConfig};
use base_common_rpc_types_engine::{
    BaseExecutionPayload, BaseExecutionPayloadEnvelope, BasePayloadAttributes,
};
use base_consensus_derive::{BuilderError, PipelineErrorKind, test_utils::TestAttributesBuilder};
use base_consensus_engine::{
    BuildTaskError, EngineBuildError, EngineState, InsertTaskError, SealTaskError,
    SynchronizeTaskError,
};
use base_consensus_rpc::SequencerAdminAPIError;
use base_protocol::{AttributesWithParent, BlockInfo, L2BlockInfo};
use jsonrpsee::{core::ClientError, types::ErrorObject};
use mockall::Sequence;
use rstest::rstest;
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    BuildOutcome, Conductor, ConductorError, EngineActorRequest, L1OriginSelectorError, NodeActor,
    NodeOperatingMode, QueuedSequencerEngineClient, QueuedUnsafePayloadGossipClient, ResetReason,
    ScheduledTicker, SealState, SealStepError, SealStepOutcome, SequencerActor,
    SequencerActorError, SequencerAdminQuery, SequencerConfig, ShadowFunding,
    UnsealedPayloadHandle,
    actors::{
        MockConductor, MockOriginSelector, MockSequencerEngineClient,
        MockUnsafePayloadGossipClient,
        engine::EngineClientError,
        sequencer::{
            PayloadSealer,
            tests::test_util::{test_actor, test_actor_with_clients, test_actor_with_conductor},
        },
    },
};

fn dummy_envelope() -> BaseExecutionPayloadEnvelope {
    BaseExecutionPayloadEnvelope {
        parent_beacon_block_root: None,
        execution_payload: BaseExecutionPayload::V1(ExecutionPayloadV1 {
            parent_hash: B256::ZERO,
            fee_recipient: alloy_primitives::Address::ZERO,
            state_root: B256::ZERO,
            receipts_root: B256::ZERO,
            logs_bloom: alloy_primitives::Bloom::ZERO,
            prev_randao: B256::ZERO,
            block_number: 1,
            gas_limit: 0,
            gas_used: 0,
            timestamp: 0,
            extra_data: alloy_primitives::Bytes::new(),
            base_fee_per_gas: alloy_primitives::U256::ZERO,
            block_hash: B256::ZERO,
            transactions: vec![],
        }),
    }
}

fn envelope_on(parent: L2BlockInfo) -> BaseExecutionPayloadEnvelope {
    let mut envelope = dummy_envelope();
    let BaseExecutionPayload::V1(payload) = &mut envelope.execution_payload else {
        unreachable!("dummy envelope is V1");
    };
    payload.parent_hash = parent.block_info.hash;
    payload.block_number = parent.block_info.number + 1;
    payload.block_hash = B256::with_last_byte(parent.block_info.number as u8 + 1);
    envelope
}

fn conductor_rpc_error() -> ConductorError {
    ConductorError::Rpc(ClientError::Custom("test conductor error".to_string()))
}

fn dummy_attributes_with_parent() -> AttributesWithParent {
    AttributesWithParent::new(BasePayloadAttributes::default(), L2BlockInfo::default(), None, false)
}

fn handle_with_parent_number(number: u64) -> UnsealedPayloadHandle {
    handle_with_parent(number, B256::ZERO)
}

fn handle_with_parent(number: u64, hash: B256) -> UnsealedPayloadHandle {
    let parent = L2BlockInfo {
        block_info: BlockInfo { number, hash, ..Default::default() },
        ..Default::default()
    };
    UnsealedPayloadHandle {
        payload_id: Default::default(),
        attributes_with_parent: AttributesWithParent::new(
            BasePayloadAttributes::default(),
            parent,
            None,
            false,
        ),
        frozen: false,
        build_requested_at: SystemTime::now(),
        overhead: Duration::ZERO,
        built_at: tokio::time::Instant::now(),
    }
}

fn head_at(number: u64) -> L2BlockInfo {
    head_at_with_hash(number, B256::ZERO)
}

fn head_at_with_hash(number: u64, hash: B256) -> L2BlockInfo {
    L2BlockInfo {
        block_info: BlockInfo { number, hash, ..Default::default() },
        ..Default::default()
    }
}

fn head_at_timestamp(number: u64, hash: B256, timestamp: u64) -> L2BlockInfo {
    L2BlockInfo {
        block_info: BlockInfo { number, hash, timestamp, ..Default::default() },
        ..Default::default()
    }
}

fn attributes_at(timestamp: u64) -> BasePayloadAttributes {
    let mut attributes = BasePayloadAttributes::default();
    attributes.payload_attributes.timestamp = timestamp;
    attributes
}

#[rstest]
#[case::no_previous_seal(Duration::ZERO)]
#[case::short_previous_seal(Duration::from_millis(5))]
#[case::long_previous_seal(Duration::from_millis(500))]
#[tokio::test]
async fn test_parent_build_target_overrides_variable_seal_schedule(
    #[case] previous_seal_duration: Duration,
) {
    let parent_timestamp = 2_000_000_000;
    let mut ticker = ScheduledTicker::new(Duration::from_secs(2));

    ticker.reset_before_unix_timestamp(parent_timestamp + 2, previous_seal_duration);
    ticker.reset_at_unix_timestamp(parent_timestamp);

    assert_eq!(ticker.target(), Some(UNIX_EPOCH + Duration::from_secs(parent_timestamp)));
}

#[rstest]
#[case::on_time(0)]
#[case::late(1)]
#[tokio::test(start_paused = true)]
async fn test_on_time_or_late_parent_build_target_is_immediately_runnable(
    #[case] seconds_ago: u64,
) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let mut ticker = ScheduledTicker::new(Duration::from_secs(2));

    ticker.reset_at_unix_timestamp(now.saturating_sub(seconds_ago));

    tokio::time::timeout(Duration::from_millis(1), ticker.tick()).await.unwrap();
}

#[rstest]
#[case::on_time(0)]
#[case::late(1)]
#[tokio::test(start_paused = true)]
async fn test_on_time_or_late_insert_starts_child_build_immediately(#[case] seconds_ago: u64) {
    let block_time = 2;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let inserted_timestamp = now.saturating_sub(seconds_ago);
    let initial_timestamp = inserted_timestamp.saturating_sub(block_time);
    let initial_head = head_at_timestamp(10, B256::with_last_byte(10), initial_timestamp);
    let inserted_head = head_at_timestamp(11, B256::with_last_byte(11), inserted_timestamp);

    let (build_tx, mut build_rx) = mpsc::unbounded_channel();

    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    client.expect_get_unsafe_head().times(2).returning(move || Ok(initial_head));
    client.expect_start_build_block().times(2).returning(move |attributes| {
        build_tx.send(attributes.parent().block_info.number).unwrap();
        Ok(Default::default())
    });
    client.expect_get_sealed_payload().times(1).return_once(|_, _| Ok(dummy_envelope()));

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(2).returning(|_| Ok(BlockInfo::default()));

    let mut gossip = MockUnsafePayloadGossipClient::new();

    let mut sequence = Sequence::new();
    gossip
        .expect_schedule_execution_payload_gossip()
        .times(1)
        .in_sequence(&mut sequence)
        .return_once(|_| Ok(()));
    client
        .expect_insert_unsafe_payload()
        .times(1)
        .in_sequence(&mut sequence)
        .return_once(move |_| Ok(inserted_head));

    let rollup_config = Arc::new(base_common_genesis::RollupConfig {
        block_time,
        genesis: ChainGenesis {
            l2_time: initial_head
                .block_info
                .timestamp
                .saturating_sub(initial_head.block_info.number.saturating_mul(block_time)),
            ..Default::default()
        },
        ..Default::default()
    });
    let engine_client = Arc::new(client);

    let mut actor = test_actor();
    actor.builder.attributes_builder = TestAttributesBuilder {
        attributes: vec![
            Ok(attributes_at(inserted_timestamp + block_time)),
            Ok(attributes_at(inserted_timestamp)),
        ],
        ..Default::default()
    };
    actor.builder.engine_client = Arc::clone(&engine_client);
    actor.builder.origin_selector = origin_selector;
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine_client;
    actor.rollup_config = rollup_config;
    actor.unsafe_payload_gossip_client = Arc::new(gossip);

    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    assert_eq!(build_rx.recv().await.unwrap(), initial_head.block_info.number);
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(1), build_rx.recv()).await.unwrap().unwrap(),
        inserted_head.block_info.number
    );

    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn shadow_funding_only_applies_to_first_private_block() {
    let block_time = 2;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let initial_head = head_at_timestamp(0, B256::ZERO, now - block_time);
    let inserted_head = head_at_timestamp(1, B256::ZERO, now);
    let funding = ShadowFunding::new(Address::repeat_byte(0x44), parse_ether("12345").unwrap());

    let (build_tx, mut build_rx) = mpsc::unbounded_channel();

    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice_coordinated().times(1).return_once(|_| Ok(()));
    client.expect_get_unsafe_head().times(3).returning(move || Ok(initial_head));
    client.expect_start_build_block().times(2).returning(move |attributes| {
        build_tx
            .send((
                attributes.parent().block_info.number,
                attributes.attributes.transactions.as_ref().is_some_and(|txs| !txs.is_empty()),
            ))
            .unwrap();
        Ok(Default::default())
    });
    client.expect_get_sealed_payload().times(1).return_once(|_, _| Ok(dummy_envelope()));
    client.expect_insert_unsafe_payload().times(1).return_once(move |_| Ok(inserted_head));

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(2).returning(|_| Ok(BlockInfo::default()));

    let rollup_config = Arc::new(RollupConfig {
        block_time,
        genesis: ChainGenesis {
            l2_time: initial_head
                .block_info
                .timestamp
                .saturating_sub(initial_head.block_info.number.saturating_mul(block_time)),
            ..Default::default()
        },
        ..Default::default()
    });
    let engine_client = Arc::new(client);

    let mut actor = test_actor();
    actor.builder.attributes_builder = TestAttributesBuilder {
        attributes: vec![
            Ok(attributes_at(inserted_head.block_info.timestamp + block_time)),
            Ok(attributes_at(inserted_head.block_info.timestamp)),
        ],
        ..Default::default()
    };
    actor.builder.engine_client = Arc::clone(&engine_client);
    actor.builder.origin_selector = origin_selector;
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine_client;
    actor.rollup_config = rollup_config;
    actor.mode =
        NodeOperatingMode::ShadowSequencer { blocks_per_cycle: NonZeroU64::new(2).unwrap() };
    actor.shadow_funding = Some(funding);

    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    assert_eq!(build_rx.recv().await.unwrap(), (initial_head.block_info.number, true));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), build_rx.recv()).await.unwrap().unwrap(),
        (inserted_head.block_info.number, false)
    );

    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn test_early_insert_defers_child_build_until_parent_timestamp() {
    let block_time = 2;
    let initial_timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let initial_head = head_at_timestamp(10, B256::with_last_byte(10), initial_timestamp);
    let inserted_head =
        head_at_timestamp(11, B256::with_last_byte(11), initial_timestamp + block_time);

    let (build_tx, mut build_rx) = mpsc::unbounded_channel();
    let (insert_tx, mut insert_rx) = mpsc::unbounded_channel();

    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    client.expect_get_unsafe_head().times(2).returning(move || Ok(initial_head));
    client.expect_start_build_block().times(2).returning(move |attributes| {
        build_tx.send(attributes.parent().block_info.number).unwrap();
        Ok(Default::default())
    });
    client.expect_get_sealed_payload().times(1).return_once(|_, _| Ok(dummy_envelope()));
    client.expect_insert_unsafe_payload().times(1).return_once(move |_| {
        insert_tx.send(()).unwrap();
        Ok(inserted_head)
    });

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(2).returning(|_| Ok(BlockInfo::default()));

    let mut gossip = MockUnsafePayloadGossipClient::new();

    gossip.expect_schedule_execution_payload_gossip().times(1).return_once(|_| Ok(()));

    let rollup_config = Arc::new(base_common_genesis::RollupConfig {
        block_time,
        genesis: ChainGenesis {
            l2_time: initial_head
                .block_info
                .timestamp
                .saturating_sub(initial_head.block_info.number.saturating_mul(block_time)),
            ..Default::default()
        },
        ..Default::default()
    });
    let engine_client = Arc::new(client);

    let mut actor = test_actor();
    actor.builder.attributes_builder = TestAttributesBuilder {
        attributes: vec![
            Ok(attributes_at(initial_timestamp + 2 * block_time)),
            Ok(attributes_at(initial_timestamp + block_time)),
        ],
        ..Default::default()
    };
    actor.builder.engine_client = Arc::clone(&engine_client);
    actor.builder.origin_selector = origin_selector;
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine_client;
    actor.rollup_config = rollup_config;
    actor.unsafe_payload_gossip_client = Arc::new(gossip);

    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    assert_eq!(build_rx.recv().await.unwrap(), initial_head.block_info.number);

    tokio::time::advance(Duration::from_secs(block_time)).await;
    insert_rx.recv().await.unwrap();
    tokio::task::yield_now().await;

    assert!(build_rx.try_recv().is_err());

    tokio::time::advance(Duration::from_millis(500)).await;
    tokio::task::yield_now().await;
    assert!(build_rx.try_recv().is_err());

    tokio::time::advance(Duration::from_secs(block_time)).await;
    assert_eq!(build_rx.recv().await.unwrap(), inserted_head.block_info.number);

    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

#[rstest]
#[case::production(NodeOperatingMode::Sequencer)]
#[case::isolated(NodeOperatingMode::IsolatedSequencer)]
#[tokio::test(start_paused = true)]
async fn schedule_delay_only_paces_isolated_seal_and_child_build(#[case] mode: NodeOperatingMode) {
    let genesis_time =
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - 3 * 24 * 60 * 60;
    let rollup_config = Arc::new(RollupConfig {
        block_time: 2,
        genesis: ChainGenesis { l2_time: genesis_time, ..Default::default() },
        upgrades: UpgradeConfig {
            base: BaseUpgradeConfig { denim: Some(genesis_time), ..Default::default() },
            ..Default::default()
        },
        ..Default::default()
    });
    let head_at_number = |number| {
        head_at_timestamp(
            number,
            B256::with_last_byte(number as u8),
            rollup_config.l2_block_timestamp(number),
        )
    };
    let (initial_head, inserted_head) = (head_at_number(10), head_at_number(11));

    let mut actor = test_actor();
    actor.mode = mode;
    let cancellation_token = actor.cancellation_token.clone();
    let (build_tx, mut build_rx) = mpsc::unbounded_channel();
    let (seal_tx, mut seal_rx) = mpsc::unbounded_channel();
    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    client.expect_get_unsafe_head().times(2).returning(move || Ok(initial_head));
    client.expect_start_build_block().times(2).returning(move |attributes| {
        build_tx.send(attributes.parent().block_info.number).unwrap();
        if attributes.parent().block_info.number == inserted_head.block_info.number {
            cancellation_token.cancel();
        }
        Ok(Default::default())
    });
    client.expect_get_sealed_payload().times(1).return_once(move |_, _| {
        seal_tx.send(()).unwrap();
        Ok(dummy_envelope())
    });
    client.expect_insert_unsafe_payload().times(1).return_once(move |_| Ok(inserted_head));
    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(2).returning(|_| Ok(BlockInfo::default()));
    let mut gossip = MockUnsafePayloadGossipClient::new();
    if !mode.is_isolated() {
        gossip.expect_schedule_execution_payload_gossip().times(1).return_once(|_| Ok(()));
    }
    let engine_client = Arc::new(client);

    actor.builder.attributes_builder = TestAttributesBuilder {
        attributes: vec![
            Ok(attributes_at(rollup_config.l2_block_timestamp(12))),
            Ok(attributes_at(inserted_head.block_info.timestamp)),
        ],
        ..Default::default()
    };
    actor.builder.engine_client = Arc::clone(&engine_client);
    actor.builder.origin_selector = origin_selector;
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine_client;
    actor.unsafe_payload_gossip_client = Arc::new(gossip);
    // Tokio time is paused but SystemTime is not; leave slack for a busy test runner.
    actor.schedule_delay = SystemTime::now()
        .duration_since(
            UNIX_EPOCH + Duration::from_millis(rollup_config.l2_block_timestamp_millis(10)),
        )
        .unwrap()
        + Duration::from_secs(2);
    actor.rollup_config = rollup_config;

    let actor_task = tokio::spawn(actor.start(()));
    assert_eq!(build_rx.recv().await.unwrap(), initial_head.block_info.number);

    if mode.is_isolated() {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(seal_rx.try_recv().is_err(), "sealed before the delayed seal target");

        tokio::time::advance(Duration::from_millis(1_200)).await;
        seal_rx.recv().await.unwrap();
        tokio::task::yield_now().await;
        assert!(build_rx.try_recv().is_err(), "child built before its parent's delayed deadline");

        tokio::time::advance(Duration::from_millis(2_300)).await;
        assert_eq!(build_rx.recv().await.unwrap(), inserted_head.block_info.number);
    } else {
        tokio::time::timeout(Duration::from_millis(100), async {
            seal_rx.recv().await.unwrap();
            assert_eq!(build_rx.recv().await.unwrap(), inserted_head.block_info.number);
        })
        .await
        .expect("production seal and child build must ignore the scheduling delay");
    }

    actor_task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn test_stop_discards_queued_parent_and_restart_builds_immediately_on_fresh_head() {
    let block_time = 2;
    let initial_timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let initial_head = head_at_timestamp(20, B256::with_last_byte(20), initial_timestamp);
    let inserted_head =
        head_at_timestamp(21, B256::with_last_byte(21), initial_timestamp + block_time);
    let restart_head =
        head_at_timestamp(22, B256::with_last_byte(22), initial_timestamp + 2 * block_time);

    let (build_tx, mut build_rx) = mpsc::unbounded_channel();
    let (insert_tx, mut insert_rx) = mpsc::unbounded_channel();
    let get_head_calls = Arc::new(AtomicUsize::new(0));

    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    client
        .expect_prepare_sequencer_start()
        .with(mockall::predicate::eq(restart_head.block_info.hash))
        .once()
        .return_once(|_| Ok(()));
    client.expect_get_unsafe_head().times(4).returning({
        let get_head_calls = Arc::clone(&get_head_calls);
        move || {
            let call = get_head_calls.fetch_add(1, Ordering::Relaxed);
            Ok(match call {
                0 | 1 => initial_head,
                2 => inserted_head,
                _ => restart_head,
            })
        }
    });
    client.expect_start_build_block().times(2).returning(move |attributes| {
        build_tx.send(attributes.parent().block_info.number).unwrap();
        Ok(Default::default())
    });
    client.expect_get_sealed_payload().times(1).return_once(|_, _| Ok(dummy_envelope()));
    client.expect_insert_unsafe_payload().times(1).return_once(move |_| {
        insert_tx.send(()).unwrap();
        Ok(inserted_head)
    });

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(2).returning(|_| Ok(BlockInfo::default()));

    let mut gossip = MockUnsafePayloadGossipClient::new();

    gossip.expect_schedule_execution_payload_gossip().times(1).return_once(|_| Ok(()));

    let rollup_config = Arc::new(base_common_genesis::RollupConfig {
        block_time,
        genesis: ChainGenesis {
            l2_time: initial_head
                .block_info
                .timestamp
                .saturating_sub(initial_head.block_info.number.saturating_mul(block_time)),
            ..Default::default()
        },
        ..Default::default()
    });
    let engine_client = Arc::new(client);

    let (admin_api_tx, admin_api_rx) = mpsc::channel(4);
    let mut actor = test_actor();
    actor.admin_api_rx = admin_api_rx;
    actor.builder.attributes_builder = TestAttributesBuilder {
        attributes: vec![
            Ok(attributes_at(restart_head.block_info.timestamp + block_time)),
            Ok(attributes_at(inserted_head.block_info.timestamp)),
        ],
        ..Default::default()
    };
    actor.builder.engine_client = Arc::clone(&engine_client);
    actor.builder.origin_selector = origin_selector;
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine_client;
    actor.rollup_config = rollup_config;
    actor.unsafe_payload_gossip_client = Arc::new(gossip);

    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    assert_eq!(build_rx.recv().await.unwrap(), initial_head.block_info.number);
    tokio::time::advance(Duration::from_secs(block_time)).await;
    insert_rx.recv().await.unwrap();
    tokio::task::yield_now().await;

    let (stop_tx, stop_rx) = oneshot::channel();
    admin_api_tx.send(SequencerAdminQuery::StopSequencer(stop_tx)).await.unwrap();
    assert_eq!(stop_rx.await.unwrap().unwrap(), inserted_head.block_info.hash);

    tokio::time::advance(Duration::from_secs(block_time + 1)).await;
    tokio::task::yield_now().await;
    assert!(build_rx.try_recv().is_err());

    let (start_tx, start_rx) = oneshot::channel();
    admin_api_tx
        .send(SequencerAdminQuery::StartSequencer(restart_head.block_info.hash, start_tx))
        .await
        .unwrap();
    start_rx.await.unwrap().unwrap();

    assert_eq!(
        tokio::time::timeout(Duration::from_millis(1), build_rx.recv()).await.unwrap().unwrap(),
        restart_head.block_info.number
    );

    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

/// Builds an actor booted with `--sequencer.stopped` unset, an engine whose unsafe head is `head`,
/// and an engine-side start check that only accepts `head`'s hash. Every build parent is sent to
/// the returned receiver.
fn boot_test_actor(
    head: L2BlockInfo,
    conductor: Option<MockConductor>,
    builds: usize,
) -> (TestSequencerActor, mpsc::Sender<SequencerAdminQuery>, mpsc::UnboundedReceiver<u64>) {
    let block_time = 2;
    let (build_tx, build_rx) = mpsc::unbounded_channel();
    let (admin_api_tx, admin_api_rx) = mpsc::channel(4);

    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    client.expect_get_unsafe_head().returning(move || Ok(head));
    client.expect_prepare_sequencer_start().returning(move |expected| {
        if expected == head.block_info.hash {
            Ok(())
        } else {
            Err(EngineClientError::RequestError("block hash mismatch".to_string()))
        }
    });
    client.expect_start_build_block().times(builds).returning(move |attributes| {
        build_tx.send(attributes.parent().block_info.number).unwrap();
        Ok(Default::default())
    });

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(builds).returning(|_| Ok(BlockInfo::default()));

    let rollup_config = Arc::new(RollupConfig {
        block_time,
        genesis: ChainGenesis {
            l2_time: head.block_info.timestamp - head.block_info.number * block_time,
            ..Default::default()
        },
        ..Default::default()
    });
    let engine_client = Arc::new(client);

    let mut attributes = Vec::with_capacity(builds);
    for _ in 0..builds {
        attributes.push(Ok(attributes_at(head.block_info.timestamp + block_time)));
    }

    let mut actor = test_actor();
    actor.admin_api_rx = admin_api_rx;
    actor.conductor = conductor;
    actor.is_active = true;
    actor.builder.attributes_builder = TestAttributesBuilder { attributes, ..Default::default() };
    actor.builder.engine_client = Arc::clone(&engine_client);
    actor.builder.origin_selector = origin_selector;
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine_client;
    actor.rollup_config = rollup_config;
    (actor, admin_api_tx, build_rx)
}

async fn query_sequencer_active(admin_api_tx: &mpsc::Sender<SequencerAdminQuery>) -> bool {
    let (tx, rx) = oneshot::channel();
    admin_api_tx.send(SequencerAdminQuery::SequencerActive(tx)).await.unwrap();
    rx.await.unwrap().unwrap()
}

async fn request_start(
    admin_api_tx: &mpsc::Sender<SequencerAdminQuery>,
    unsafe_head: B256,
) -> Result<(), SequencerAdminAPIError> {
    let (tx, rx) = oneshot::channel();
    admin_api_tx.send(SequencerAdminQuery::StartSequencer(unsafe_head, tx)).await.unwrap();
    rx.await.unwrap()
}

/// A conductor-managed sequencer must not build on its local head at boot, even without
/// `--sequencer.stopped`: after an unclean stop that head can be behind what the conductor
/// already committed. It builds only once the conductor's admin start succeeds.
#[tokio::test(start_paused = true)]
async fn test_conductor_managed_sequencer_boots_stopped_until_admin_start() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let head = head_at_timestamp(10, B256::with_last_byte(10), now);
    let mut conductor = MockConductor::new();
    conductor.expect_leader().times(1).return_once(|| Ok(true));
    let (actor, admin_api_tx, mut build_rx) = boot_test_actor(head, Some(conductor), 1);
    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(!query_sequencer_active(&admin_api_tx).await);
    assert!(build_rx.try_recv().is_err());

    request_start(&admin_api_tx, head.block_info.hash).await.unwrap();
    assert!(query_sequencer_active(&admin_api_tx).await);
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(1), build_rx.recv()).await.unwrap().unwrap(),
        head.block_info.number
    );

    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

/// An admin start whose expected hash differs from the local unsafe head is refused, and the
/// conductor-managed sequencer stays stopped instead of treating itself as already active.
#[tokio::test(start_paused = true)]
async fn test_conductor_managed_sequencer_rejects_start_on_mismatched_head() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let head = head_at_timestamp(10, B256::with_last_byte(10), now);
    let mut conductor = MockConductor::new();
    conductor.expect_leader().times(1).return_once(|| Ok(true));
    let (actor, admin_api_tx, mut build_rx) = boot_test_actor(head, Some(conductor), 0);
    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    let committed_elsewhere = B256::with_last_byte(11);
    assert!(matches!(
        request_start(&admin_api_tx, committed_elsewhere).await,
        Err(SequencerAdminAPIError::RequestError(_))
    ));
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(!query_sequencer_active(&admin_api_tx).await);
    assert!(build_rx.try_recv().is_err());

    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

#[rstest]
#[case::retry(false)]
#[case::cancel_during_wait(true)]
#[tokio::test(start_paused = true)]
async fn temporary_startup_reset_waits_one_block_before_retrying(#[case] cancel: bool) {
    let mut actor = test_actor();
    actor.rollup_config = Arc::new(RollupConfig { block_time: 2, ..Default::default() });
    let token = actor.cancellation_token.clone();
    let mut client = MockSequencerEngineClient::new();
    client
        .expect_reset_engine_forkchoice()
        .with(mockall::predicate::eq(ResetReason::SequencerStartup))
        .once()
        .return_once(|_| Err(EngineClientError::TemporaryResetForkchoiceError("503".into())));
    if !cancel {
        client
            .expect_reset_engine_forkchoice()
            .with(mockall::predicate::eq(ResetReason::SequencerStartup))
            .once()
            .return_once(|_| Err(EngineClientError::ResetForkchoiceError("unsafe reset".into())));
    }
    actor.engine_client = Arc::new(client);
    let start = tokio::time::Instant::now();
    let task = tokio::spawn(actor.start(()));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!task.is_finished());
    if cancel {
        token.cancel();
        task.await.unwrap().unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    } else {
        assert!(matches!(
            task.await.unwrap(),
            Err(SequencerActorError::EngineError(EngineClientError::ResetForkchoiceError(_)))
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }
}

/// Without a conductor, a sequencer started without `--sequencer.stopped` builds right away.
#[tokio::test(start_paused = true)]
async fn test_sequencer_without_conductor_boots_active() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let head = head_at_timestamp(10, B256::with_last_byte(10), now);
    let (actor, _admin_api_tx, mut build_rx) = boot_test_actor(head, None, 1);
    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    assert_eq!(build_rx.recv().await.unwrap(), head.block_info.number);

    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

#[rstest]
#[case::reset(EngineBuildError::ForkchoiceStateInvalid, false)]
#[case::temporary(EngineBuildError::EngineSyncing, false)]
#[case::flush(EngineBuildError::InvalidPayload(String::new()), true)]
#[case::transport(
    EngineBuildError::AttributesInsertionFailed(TransportErrorKind::custom_str("reset")),
    false
)]
#[case::critical(EngineBuildError::FinalizedAheadOfUnsafe(11, 10), true)]
#[tokio::test(start_paused = true)]
async fn test_child_build_start_error_rebuilds_on_unsafe_head_unless_critical(
    #[case] error: EngineBuildError,
    #[case] fatal: bool,
) {
    let block_time = 2;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let initial_head = head_at_timestamp(10, B256::with_last_byte(10), now - block_time);
    let inserted_head = head_at_timestamp(11, B256::with_last_byte(11), now);
    let reorged_head = head_at_timestamp(9, B256::with_last_byte(9), now - 2 * block_time);
    let builds = if fatal { 2 } else { 3 };

    let mut actor = test_actor();
    let cancellation_token = actor.cancellation_token.clone();
    let (build_tx, mut build_rx) = mpsc::unbounded_channel();
    let get_head_calls = AtomicUsize::new(0);
    let mut error = Some(error);

    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    client.expect_get_unsafe_head().times(builds).returning(move || {
        Ok(if get_head_calls.fetch_add(1, Ordering::Relaxed) < 2 {
            initial_head
        } else {
            reorged_head
        })
    });
    client.expect_start_build_block().times(builds).returning(move |attributes| {
        let parent = attributes.parent().block_info;
        build_tx.send(parent).unwrap();
        if parent == inserted_head.block_info {
            return Err(EngineClientError::StartBuildError(BuildTaskError::EngineBuildError(
                error.take().unwrap(),
            )));
        }
        if parent == reorged_head.block_info {
            cancellation_token.cancel();
        }
        Ok(Default::default())
    });
    client.expect_get_sealed_payload().times(1).return_once(|_, _| Ok(dummy_envelope()));
    client.expect_insert_unsafe_payload().times(1).return_once(move |_| Ok(inserted_head));

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(builds).returning(|_| Ok(BlockInfo::default()));

    let mut gossip = MockUnsafePayloadGossipClient::new();
    gossip.expect_schedule_execution_payload_gossip().times(1).return_once(|_| Ok(()));

    let rollup_config = Arc::new(RollupConfig {
        block_time,
        genesis: ChainGenesis {
            l2_time: initial_head.block_info.timestamp - 10 * block_time,
            ..Default::default()
        },
        ..Default::default()
    });
    let engine_client = Arc::new(client);

    actor.builder.attributes_builder = TestAttributesBuilder {
        attributes: vec![
            Ok(BasePayloadAttributes::default()),
            Ok(BasePayloadAttributes::default()),
            Ok(BasePayloadAttributes::default()),
        ],
        ..Default::default()
    };
    actor.builder.engine_client = Arc::clone(&engine_client);
    actor.builder.origin_selector = origin_selector;
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine_client;
    actor.rollup_config = rollup_config;
    actor.unsafe_payload_gossip_client = Arc::new(gossip);

    let result = tokio::spawn(actor.start(())).await.unwrap();

    let mut expected_parents = vec![initial_head.block_info, inserted_head.block_info];
    if fatal {
        assert!(matches!(
            result,
            Err(SequencerActorError::EngineError(EngineClientError::StartBuildError(_)))
        ));
    } else {
        result.unwrap();
        expected_parents.push(reorged_head.block_info);
    }
    for expected in expected_parents {
        assert_eq!(build_rx.recv().await.unwrap(), expected);
    }
    assert!(build_rx.try_recv().is_err());
}

#[rstest]
#[case::active(true)]
#[case::stopping(false)]
#[tokio::test(start_paused = true)]
async fn test_abandoned_seal_is_dropped_and_rebuilds_on_unsafe_head(#[case] active: bool) {
    let block_time = 2;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let sealed_parent = head_at_timestamp(10, B256::with_last_byte(10), now - block_time);
    let reorged_head = head_at_timestamp(8, B256::with_last_byte(8), now - 3 * block_time);

    let mut actor = test_actor();
    let cancellation_token = actor.cancellation_token.clone();
    let (build_tx, mut build_rx) = mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = oneshot::channel();

    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    client.expect_insert_unsafe_payload().times(1).return_once(|_| {
        Err(EngineClientError::InsertError(InsertTaskError::ForkchoiceUpdateDidNotApply))
    });
    client.expect_get_unsafe_head().times(2).returning(move || Ok(reorged_head));
    client.expect_start_build_block().times(usize::from(active)).returning(move |attributes| {
        build_tx.send(attributes.parent().block_info).unwrap();
        cancellation_token.cancel();
        Ok(Default::default())
    });

    let mut origin_selector = MockOriginSelector::new();
    origin_selector
        .expect_next_l1_origin()
        .times(usize::from(active))
        .returning(|_| Ok(BlockInfo::default()));

    let rollup_config = Arc::new(RollupConfig {
        block_time,
        genesis: ChainGenesis {
            l2_time: sealed_parent.block_info.timestamp - 10 * block_time,
            ..Default::default()
        },
        ..Default::default()
    });
    let engine_client = Arc::new(client);

    let mut sealer = PayloadSealer::new(envelope_on(sealed_parent));
    sealer.state = SealState::Committed;
    actor.sealer = Some(sealer);
    actor.is_active = active;
    actor.pending_stop = (!active).then_some(stop_tx);
    actor.builder.attributes_builder = TestAttributesBuilder {
        attributes: vec![Ok(BasePayloadAttributes::default())],
        ..Default::default()
    };
    actor.builder.engine_client = Arc::clone(&engine_client);
    actor.builder.origin_selector = origin_selector;
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine_client;
    actor.rollup_config = rollup_config;

    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    if active {
        assert_eq!(build_rx.recv().await.unwrap(), reorged_head.block_info);
    } else {
        assert_eq!(stop_rx.await.unwrap().unwrap(), reorged_head.block_info.hash);
        cancellation_token.cancel();
    }
    actor_task.await.unwrap().unwrap();
}

/// When engine insertion fails with an invalid forkchoice state on an uncommitted seal, the actor
/// must reset the engine before answering a pending stop so callers observe the post-reset head.
#[tokio::test(start_paused = true)]
async fn test_seal_insert_invalid_forkchoice_resets_engine_before_stop_response() {
    let sealed_parent = head_at_with_hash(10, B256::with_last_byte(10));
    let reorged_head = head_at_with_hash(8, B256::with_last_byte(8));
    let mut actor = test_actor();
    let cancellation_token = actor.cancellation_token.clone();
    let (stop_tx, stop_rx) = oneshot::channel();
    let reset_done = Arc::new(AtomicBool::new(false));
    let reset_done_for_reset = Arc::clone(&reset_done);
    let reset_done_for_head = Arc::clone(&reset_done);

    let mut client = MockSequencerEngineClient::new();
    client
        .expect_reset_engine_forkchoice()
        .times(1)
        .with(mockall::predicate::eq(ResetReason::SequencerStartup))
        .return_once(|_| Ok(()));
    client
        .expect_reset_engine_forkchoice()
        .times(1)
        .with(mockall::predicate::eq(ResetReason::InsertForkchoiceInvalid))
        .return_once(move |_| {
            reset_done_for_reset.store(true, Ordering::SeqCst);
            Ok(())
        });
    client.expect_insert_unsafe_payload().times(1).return_once(|_| {
        Err(EngineClientError::InsertError(InsertTaskError::ForkchoiceUpdateFailed(
            SynchronizeTaskError::InvalidForkchoiceState,
        )))
    });
    client.expect_get_unsafe_head().times(2).returning(move || {
        Ok(if reset_done_for_head.load(Ordering::SeqCst) { reorged_head } else { sealed_parent })
    });

    let rollup_config = Arc::new(RollupConfig { block_time: 2, ..Default::default() });
    let mut sealer = PayloadSealer::new(envelope_on(sealed_parent));
    sealer.state = SealState::Committed;
    actor.sealer = Some(sealer);
    actor.is_active = false;
    actor.pending_stop = Some(stop_tx);
    actor.engine_client = Arc::new(client);
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.rollup_config = rollup_config;

    let actor_task = tokio::spawn(actor.start(()));
    assert_eq!(stop_rx.await.unwrap().unwrap(), reorged_head.block_info.hash);
    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

/// `PayloadBuilder::build_on` itself maps non-fatal `StartBuildError`s to `BuildOutcome::Deferred`
/// so eager callers outside `handle_build_tick` also recover instead of failing the actor.
#[tokio::test]
async fn test_build_on_defers_non_fatal_start_build_error() {
    let head = head_at_with_hash(10, B256::with_last_byte(10));
    let mut client = MockSequencerEngineClient::new();
    client.expect_start_build_block().times(1).return_once(|_| {
        Err(EngineClientError::StartBuildError(BuildTaskError::EngineBuildError(
            EngineBuildError::EngineSyncing,
        )))
    });
    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(1).return_once(|_| Ok(BlockInfo::default()));

    let mut actor = test_actor();
    actor.builder.attributes_builder = TestAttributesBuilder {
        attributes: vec![Ok(BasePayloadAttributes::default())],
        ..Default::default()
    };
    actor.builder.engine_client = Arc::new(client);
    actor.builder.origin_selector = origin_selector;

    let outcome = actor.builder.build_on(head, None).await.unwrap();
    assert!(matches!(outcome, BuildOutcome::Deferred));
}

#[tokio::test]
async fn test_shadow_seal_insert_is_retried_after_reorg() {
    let cycle_start = head_at_with_hash(10, B256::with_last_byte(10));
    let reorged_head = head_at_with_hash(8, B256::with_last_byte(8));
    let mut actor = test_actor();
    let cancellation_token = actor.cancellation_token.clone();
    let insert_calls = AtomicUsize::new(0);

    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice_coordinated().times(1).return_once(|_| Ok(()));
    client.expect_get_unsafe_head().returning({
        let get_head_calls = AtomicUsize::new(0);
        move || {
            Ok(if get_head_calls.fetch_add(1, Ordering::Relaxed) == 0 {
                cycle_start
            } else {
                reorged_head
            })
        }
    });
    client.expect_insert_unsafe_payload().times(2).returning(move |_| {
        if insert_calls.fetch_add(1, Ordering::Relaxed) == 1 {
            cancellation_token.cancel();
        }
        Err(EngineClientError::InsertError(InsertTaskError::ForkchoiceUpdateDidNotApply))
    });

    let rollup_config = Arc::new(RollupConfig { block_time: 2, ..Default::default() });
    actor.engine_client = Arc::new(client);
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.rollup_config = rollup_config;
    actor.mode =
        NodeOperatingMode::ShadowSequencer { blocks_per_cycle: NonZeroU64::new(2).unwrap() };
    actor.sealer = Some(PayloadSealer::new_private(envelope_on(cycle_start), "shadow"));

    actor.start(()).await.unwrap();
}

/// A seal already committed to the conductor must not be dropped when engine insertion fails with
/// an uninsertable error; rebuilding would risk producing a conflicting block at the committed
/// height.
#[rstest]
#[case::invalid_payload(invalid_payload_status())]
#[case::parent_no_longer_head(InsertTaskError::ForkchoiceUpdateDidNotApply)]
#[tokio::test]
async fn test_conductor_committed_seal_insert_is_not_dropped(#[case] error: InsertTaskError) {
    let sealed_parent = head_at_with_hash(10, B256::with_last_byte(10));
    let reorged_head = head_at_with_hash(8, B256::with_last_byte(8));
    let mut actor = test_actor();
    let cancellation_token = actor.cancellation_token.clone();
    let insert_calls = AtomicUsize::new(0);

    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    client.expect_get_unsafe_head().returning(move || Ok(reorged_head));
    client.expect_start_build_block().times(0);
    client.expect_insert_unsafe_payload().times(2).returning(move |_| {
        if insert_calls.fetch_add(1, Ordering::Relaxed) == 1 {
            cancellation_token.cancel();
        }
        Err(EngineClientError::InsertError(match &error {
            InsertTaskError::UnexpectedPayloadStatus(status) => {
                InsertTaskError::UnexpectedPayloadStatus(status.clone())
            }
            _ => InsertTaskError::ForkchoiceUpdateDidNotApply,
        }))
    });

    let rollup_config = Arc::new(RollupConfig { block_time: 2, ..Default::default() });
    let mut sealer = PayloadSealer::new(envelope_on(sealed_parent));
    sealer.state = SealState::Committed;
    actor.conductor = Some(MockConductor::new());
    actor.engine_client = Arc::new(client);
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.rollup_config = rollup_config;
    actor.sealer = Some(sealer);

    actor.start(()).await.unwrap();
}

#[tokio::test]
async fn shadow_cycle_reconciles_after_configured_private_block_count() {
    let cycle_start = head_at(0);
    let private_head = head_at(1);
    let cancellation_token = tokio_util::sync::CancellationToken::new();
    let cancel_after_reconciliation = cancellation_token.clone();
    let mut client = MockSequencerEngineClient::new();
    client.expect_reset_engine_forkchoice_coordinated().times(1).return_once(|_| Ok(()));
    client.expect_get_unsafe_head().times(1).return_once(move || Ok(cycle_start));
    client.expect_insert_unsafe_payload().times(1).return_once(move |_| Ok(private_head));
    client
        .expect_reconcile_shadow()
        .withf(move |target| *target == private_head)
        .times(1)
        .return_once(move |_| {
            cancel_after_reconciliation.cancel();
            Ok(None)
        });

    let mut actor = test_actor();
    let rollup_config = Arc::new(RollupConfig { block_time: 2, ..Default::default() });
    actor.cancellation_token = cancellation_token;
    actor.engine_client = Arc::new(client);
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.rollup_config = rollup_config;
    actor.mode = NodeOperatingMode::ShadowSequencer { blocks_per_cycle: NonZeroU64::MIN };
    actor.sealer = Some(PayloadSealer::new_private(dummy_envelope(), "shadow"));

    actor.start(()).await.unwrap();
}

// --- try_seal_handle tests ---

#[tokio::test]
async fn test_try_seal_handle_current_head_equals_parent_seals() {
    // head.number == parent.number AND head.hash == parent.hash → not stale; seal proceeds.
    // Use a distinct non-zero hash so the hash equality check is actually exercised.
    let hash = B256::from([0xcc; 32]);

    let mut client = MockSequencerEngineClient::new();
    client.expect_get_unsafe_head().times(1).return_once(move || Ok(head_at_with_hash(5, hash)));
    client.expect_get_sealed_payload().times(1).return_once(|_, _| Ok(dummy_envelope()));

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);

    let (sealer, dur) = actor.try_seal_handle(handle_with_parent(5, hash)).await.unwrap().unwrap();
    assert_eq!(sealer.state, SealState::Sealed);
    assert!(dur < Duration::from_secs(10));
}

#[tokio::test]
async fn test_try_seal_handle_current_head_ahead_of_parent_discards() {
    // head > parent → stale; seal_payload must NOT be called.
    let mut client = MockSequencerEngineClient::new();
    client.expect_get_unsafe_head().times(1).return_once(|| Ok(head_at(6)));
    client.expect_get_sealed_payload().times(0);

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);

    let result = actor.try_seal_handle(handle_with_parent_number(5)).await;

    assert!(result.unwrap().is_none());
}

#[tokio::test]
async fn test_try_seal_handle_same_height_reorg_discards() {
    // head.number == parent.number but head.hash != parent.hash → same-height reorg; discard.
    let parent_hash = B256::from([0xaa; 32]);
    let reorged_hash = B256::from([0xbb; 32]);

    let mut client = MockSequencerEngineClient::new();
    client
        .expect_get_unsafe_head()
        .times(1)
        .return_once(move || Ok(head_at_with_hash(5, reorged_hash)));
    client.expect_get_sealed_payload().times(0);

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);

    let result = actor.try_seal_handle(handle_with_parent(5, parent_hash)).await;

    assert!(result.unwrap().is_none());
}

#[tokio::test]
async fn test_try_seal_handle_get_unsafe_head_error_propagates() {
    let mut client = MockSequencerEngineClient::new();
    client
        .expect_get_unsafe_head()
        .times(1)
        .return_once(|| Err(EngineClientError::RequestError("channel closed".to_string())));
    client.expect_get_sealed_payload().times(0);

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);

    let result = actor.try_seal_handle(handle_with_parent_number(5)).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_try_seal_handle_fatal_seal_error_cancels_and_propagates() {
    // A fatal seal error must cancel the token and return Err.
    let mut client = MockSequencerEngineClient::new();
    client.expect_get_unsafe_head().times(1).return_once(|| Ok(head_at(5)));
    client.expect_get_sealed_payload().times(1).return_once(|_, _| {
        Err(EngineClientError::SealError(SealTaskError::DepositOnlyPayloadFailed))
    });

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);

    let result = actor.try_seal_handle(handle_with_parent_number(5)).await;

    assert!(result.is_err());
    assert!(actor.cancellation_token.is_cancelled());
}

#[tokio::test]
async fn test_try_seal_handle_non_fatal_seal_error_returns_none() {
    // A non-fatal seal error must return Ok(None) and leave the token uncancelled.
    let mut client = MockSequencerEngineClient::new();
    client.expect_get_unsafe_head().times(1).return_once(|| Ok(head_at(5)));
    client
        .expect_get_sealed_payload()
        .times(1)
        .return_once(|_, _| Err(EngineClientError::SealError(SealTaskError::HoloceneInvalidFlush)));

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);

    let result = actor.try_seal_handle(handle_with_parent_number(5)).await;

    assert!(result.unwrap().is_none());
    assert!(!actor.cancellation_token.is_cancelled());
}

#[rstest]
#[case::awaiting_l1_origin(false, false)]
#[case::provider_error(true, false)]
#[case::repeated_orphan_resets(false, true)]
#[tokio::test(start_paused = true)]
async fn test_build_retries_are_paced_after_immediate_budget(
    #[case] provider_error: bool,
    #[case] orphaned: bool,
) {
    let attempts_before_delay = usize::from(ScheduledTicker::MAX_IMMEDIATE_L1_ORIGIN_RETRIES) + 1;
    let expected_attempts = attempts_before_delay + 1;
    let (attempt_tx, mut attempt_rx) = mpsc::unbounded_channel();

    let mut client = MockSequencerEngineClient::new();
    let expected_resets = if orphaned { expected_attempts + 1 } else { 1 };
    client.expect_reset_engine_forkchoice().times(expected_resets).returning(|_| Ok(()));
    client
        .expect_get_unsafe_head()
        .times(expected_attempts)
        .returning(|| Ok(L2BlockInfo::default()));
    client.expect_start_build_block().times(0);

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(expected_attempts).returning(move |_| {
        attempt_tx.send(()).unwrap();
        if orphaned {
            Err(L1OriginSelectorError::NextL1OriginOrphaned {
                current: B256::with_last_byte(1),
                next: B256::with_last_byte(2),
            })
        } else if provider_error {
            Err(L1OriginSelectorError::Provider(TransportErrorKind::custom_str(
                "mock L1 provider failure",
            )))
        } else {
            Err(L1OriginSelectorError::NotEnoughData(BlockInfo::default()))
        }
    });

    let engine_client = Arc::new(client);
    let rollup_config = Arc::new(RollupConfig { block_time: 2, ..Default::default() });
    let mut actor = test_actor();
    actor.builder.engine_client = Arc::clone(&engine_client);
    actor.builder.origin_selector = origin_selector;
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine_client;
    actor.rollup_config = rollup_config;

    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    // The initial attempt and five retries run immediately to absorb a near-complete fetch.
    for _ in 0..attempts_before_delay {
        attempt_rx.recv().await.unwrap();
    }
    tokio::task::yield_now().await;
    assert!(attempt_rx.try_recv().is_err());

    tokio::time::advance(ScheduledTicker::L1_ORIGIN_RETRY_DELAY - Duration::from_millis(50)).await;
    tokio::task::yield_now().await;
    assert!(attempt_rx.try_recv().is_err());

    tokio::time::advance(Duration::from_millis(50)).await;
    attempt_rx.recv().await.unwrap();

    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

// --- build tests ---

#[tokio::test]
async fn shadow_funding_is_included_in_payload_attributes() {
    let unsafe_head = head_at_with_hash(10, B256::repeat_byte(0x22));
    let l1_origin = BlockInfo::default();
    let mut client = MockSequencerEngineClient::new();
    client.expect_get_unsafe_head().times(1).return_once(move || Ok(unsafe_head));
    client.expect_start_build_block().times(1).return_once(|_| Ok(Default::default()));

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(1).return_once(move |_| Ok(l1_origin));

    let address = Address::repeat_byte(0x44);
    let amount = parse_ether("12345").unwrap();
    let mut actor = test_actor();
    actor.builder.origin_selector = origin_selector;
    actor.builder.engine_client = Arc::new(client);
    actor.builder.attributes_builder = TestAttributesBuilder {
        attributes: vec![Ok(BasePayloadAttributes::default())],
        ..Default::default()
    };

    let crate::BuildOutcome::Ready(handle) =
        actor.builder.build(Some(ShadowFunding::new(address, amount))).await.unwrap()
    else {
        panic!("shadow payload build should start");
    };
    let transaction = handle
        .attributes_with_parent
        .attributes
        .decoded_transactions()
        .next()
        .expect("funding transaction should be present")
        .unwrap();
    let BaseTxEnvelope::Deposit(deposit) = transaction else {
        panic!("funding transaction should be a deposit");
    };

    assert_eq!(deposit.from, address);
    assert_eq!(deposit.mint, amount.to::<u128>());
}

#[tokio::test]
async fn test_orphaned_l1_origin_resets_once_without_starting_block_build() {
    let unsafe_head = L2BlockInfo::default();
    let mut client = MockSequencerEngineClient::new();
    client.expect_get_unsafe_head().times(1).return_once(move || Ok(unsafe_head));
    client
        .expect_reset_engine_forkchoice()
        .with(mockall::predicate::eq(ResetReason::L1OriginOrphaned))
        .times(1)
        .return_once(|_| Ok(()));
    client.expect_start_build_block().times(0);

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(1).return_once(|_| {
        Err(L1OriginSelectorError::NextL1OriginOrphaned {
            current: B256::with_last_byte(1),
            next: B256::with_last_byte(2),
        })
    });

    let mut actor = test_actor();
    actor.builder.origin_selector = origin_selector;
    actor.builder.engine_client = Arc::new(client);

    assert!(matches!(actor.builder.build(None).await.unwrap(), crate::BuildOutcome::Deferred));
}

/// The selector keeps an orphaned origin as `current`, so a transiently failed orphan reset
/// must be retried before the next build instead of building on that origin. Once the head's
/// origin changes, such as after an admin takeover, the stale reset is dropped instead.
#[rstest]
#[case::same_head(false)]
#[case::head_changed(true)]
#[tokio::test]
async fn deferred_orphan_reset_is_retried_before_building(#[case] head_changed: bool) {
    let first = L2BlockInfo::default();
    let mut second = first;
    if head_changed {
        second.l1_origin.hash = B256::with_last_byte(9);
    }
    let mut heads = [first, second].into_iter();
    let mut client = MockSequencerEngineClient::new();
    client.expect_get_unsafe_head().times(2).returning(move || Ok(heads.next().unwrap()));
    let mut responses =
        [Err(EngineClientError::TemporaryResetForkchoiceError("503".into())), Ok(())].into_iter();
    client
        .expect_reset_engine_forkchoice()
        .with(mockall::predicate::eq(ResetReason::L1OriginOrphaned))
        .times(if head_changed { 1 } else { 2 })
        .returning(move |_| responses.next().unwrap());
    client.expect_start_build_block().times(0);

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(1).return_once(|_| {
        Err(L1OriginSelectorError::NextL1OriginOrphaned {
            current: B256::with_last_byte(1),
            next: B256::with_last_byte(2),
        })
    });
    if head_changed {
        origin_selector
            .expect_next_l1_origin()
            .times(1)
            .return_once(|_| Err(L1OriginSelectorError::NotEnoughData(BlockInfo::default())));
    }

    let mut actor = test_actor();
    actor.builder.origin_selector = origin_selector;
    actor.builder.engine_client = Arc::new(client);

    assert!(matches!(actor.builder.build(None).await.unwrap(), BuildOutcome::RetryL1OriginReset));
    let outcome = actor.builder.build(None).await.unwrap();
    if head_changed {
        assert!(matches!(outcome, crate::BuildOutcome::AwaitingL1Origin), "{outcome:?}");
    } else {
        assert!(matches!(outcome, crate::BuildOutcome::Deferred), "{outcome:?}");
    }
}

#[tokio::test]
async fn test_orphaned_l1_origin_propagates_engine_reset_failure() {
    let unsafe_head = L2BlockInfo::default();
    let mut client = MockSequencerEngineClient::new();
    client.expect_get_unsafe_head().times(1).return_once(move || Ok(unsafe_head));
    client
        .expect_reset_engine_forkchoice()
        .with(mockall::predicate::eq(ResetReason::L1OriginOrphaned))
        .times(1)
        .return_once(|_| Err(EngineClientError::ResetForkchoiceError("mock reset failure".into())));
    client.expect_start_build_block().times(0);

    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(1).return_once(|_| {
        Err(L1OriginSelectorError::NextL1OriginOrphaned {
            current: B256::with_last_byte(1),
            next: B256::with_last_byte(2),
        })
    });

    let mut actor = test_actor();
    actor.builder.origin_selector = origin_selector;
    actor.builder.engine_client = Arc::new(client);

    assert!(matches!(
        actor.builder.build(None).await,
        Err(SequencerActorError::EngineError(EngineClientError::ResetForkchoiceError(error)))
            if error == "mock reset failure"
    ));
}

#[rstest]
#[case::temp(PipelineErrorKind::Temporary(BuilderError::Custom(String::new()).into()), false)]
#[case::reset(PipelineErrorKind::Reset(BuilderError::Custom(String::new()).into()), false)]
#[case::critical(PipelineErrorKind::Critical(BuilderError::Custom(String::new()).into()), true)]
#[tokio::test]
async fn test_build_unsealed_payload_prepare_payload_attributes_error(
    #[case] forced_error: PipelineErrorKind,
    #[case] expect_err: bool,
) {
    let mut client = MockSequencerEngineClient::new();

    let unsafe_head = L2BlockInfo::default();
    client.expect_get_unsafe_head().times(1).return_once(move || Ok(unsafe_head));
    client.expect_start_build_block().times(0);
    // Reset pipeline errors no longer trigger engine reset — the attributes builder is stateless
    // so resetting the engine would only rewind the unsafe head without aiding recovery.
    client.expect_reset_engine_forkchoice().times(0);

    let l1_origin = BlockInfo::default();
    let mut origin_selector = MockOriginSelector::new();
    origin_selector.expect_next_l1_origin().times(1).return_once(move |_| Ok(l1_origin));

    let attributes_builder =
        TestAttributesBuilder { attributes: vec![Err(forced_error)], ..Default::default() };

    let mut actor = test_actor();
    actor.builder.origin_selector = origin_selector;
    actor.builder.engine_client = Arc::new(client);
    actor.builder.attributes_builder = attributes_builder;

    let result = actor.builder.build(None).await;
    if expect_err {
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            SequencerActorError::AttributesBuilder(PipelineErrorKind::Critical(_))
        ));
    } else {
        assert!(result.is_ok());
    }
}

// --- seal_payload tests ---

#[tokio::test]
async fn test_seal_payload_success_returns_sealer() {
    let envelope = dummy_envelope();

    let mut client = MockSequencerEngineClient::new();
    client.expect_get_sealed_payload().times(1).return_once(move |_, _| Ok(envelope));

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);

    let handle = UnsealedPayloadHandle {
        payload_id: Default::default(),
        attributes_with_parent: dummy_attributes_with_parent(),
        frozen: false,
        build_requested_at: SystemTime::now(),
        overhead: Duration::ZERO,
        built_at: tokio::time::Instant::now(),
    };
    let sealer = actor.seal_payload(&handle).await;

    assert!(sealer.is_ok());
    assert_eq!(sealer.unwrap().state, SealState::Sealed);
}

#[tokio::test]
async fn test_shadow_seal_payload_returns_private_sealer() {
    let envelope = dummy_envelope();

    let mut client = MockSequencerEngineClient::new();
    client.expect_get_sealed_payload().times(1).return_once(move |_, _| Ok(envelope));

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);
    actor.mode =
        NodeOperatingMode::ShadowSequencer { blocks_per_cycle: NonZeroU64::new(10).unwrap() };

    let handle = UnsealedPayloadHandle {
        payload_id: Default::default(),
        attributes_with_parent: dummy_attributes_with_parent(),
        frozen: false,
        build_requested_at: SystemTime::now(),
        overhead: Duration::ZERO,
        built_at: tokio::time::Instant::now(),
    };
    let sealer = actor.seal_payload(&handle).await.unwrap();

    assert_eq!(sealer.state, SealState::Private);
}

#[tokio::test]
async fn isolated_private_sealing_is_not_capped_by_shadow_cycle_limit() {
    let private_block_count =
        usize::try_from(SequencerConfig::MAX_SHADOW_BLOCKS_PER_CYCLE + 1).unwrap();
    let mut client = MockSequencerEngineClient::new();
    client
        .expect_get_sealed_payload()
        .times(private_block_count)
        .returning(|_, _| Ok(dummy_envelope()));

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);
    actor.mode = NodeOperatingMode::IsolatedSequencer;
    let handle = UnsealedPayloadHandle {
        payload_id: Default::default(),
        attributes_with_parent: dummy_attributes_with_parent(),
        frozen: false,
        build_requested_at: SystemTime::now(),
        overhead: Duration::ZERO,
        built_at: tokio::time::Instant::now(),
    };

    for _ in 0..private_block_count {
        let sealer = actor.seal_payload(&handle).await.unwrap();
        assert_eq!(sealer.state, SealState::Private);
    }
}

#[tokio::test]
async fn test_seal_payload_failure_propagates() {
    let mut client = MockSequencerEngineClient::new();
    client
        .expect_get_sealed_payload()
        .times(1)
        .return_once(|_, _| Err(EngineClientError::RequestError("engine offline".to_string())));

    let mut actor = test_actor();
    actor.engine_client = Arc::new(client);

    let handle = UnsealedPayloadHandle {
        payload_id: Default::default(),
        attributes_with_parent: dummy_attributes_with_parent(),
        frozen: false,
        build_requested_at: SystemTime::now(),
        overhead: Duration::ZERO,
        built_at: tokio::time::Instant::now(),
    };
    let result = actor.seal_payload(&handle).await;

    assert!(result.is_err());
}

fn invalid_payload_status() -> InsertTaskError {
    InsertTaskError::UnexpectedPayloadStatus(PayloadStatusEnum::Invalid {
        validation_error: String::new(),
    })
}

#[rstest]
#[case::invalid_payload(invalid_payload_status(), 10, true)]
#[case::invalid_forkchoice(
    InsertTaskError::ForkchoiceUpdateFailed(SynchronizeTaskError::InvalidForkchoiceState),
    10,
    true
)]
#[case::invalid_forkchoice_status(
    InsertTaskError::ForkchoiceUpdateFailed(SynchronizeTaskError::UnexpectedPayloadStatus(
        PayloadStatusEnum::Invalid { validation_error: String::new() }
    )),
    10,
    true
)]
#[case::parent_no_longer_head(InsertTaskError::ForkchoiceUpdateDidNotApply, 8, true)]
#[case::transient_on_parent(InsertTaskError::ForkchoiceUpdateDidNotApply, 10, false)]
#[case::transient_on_sealed_block(InsertTaskError::ForkchoiceUpdateDidNotApply, 11, false)]
fn test_sealer_is_uninsertable_only_when_insert_can_never_succeed(
    #[case] error: InsertTaskError,
    #[case] unsafe_head_number: u64,
    #[case] uninsertable: bool,
) {
    let parent = head_at_with_hash(10, B256::with_last_byte(10));
    let unsafe_head =
        head_at_with_hash(unsafe_head_number, B256::with_last_byte(unsafe_head_number as u8));
    let sealer = PayloadSealer::new(envelope_on(parent));

    assert_eq!(sealer.is_uninsertable(&error, unsafe_head), uninsertable);
}

// --- PayloadSealer::step tests ---

#[tokio::test]
async fn test_private_sealer_only_inserts() {
    let envelope = dummy_envelope();

    let mut conductor = MockConductor::new();
    conductor.expect_commit_unsafe_payload().times(0);

    let mut engine = MockSequencerEngineClient::new();
    engine.expect_insert_unsafe_payload().times(1).return_once(|_| Ok(L2BlockInfo::default()));

    let mut sealer = PayloadSealer::new_private(envelope, "shadow");
    let result = sealer.step(&Some(conductor), &engine).await;

    assert_eq!(result.unwrap(), SealStepOutcome::Inserted(L2BlockInfo::default()));
    assert_eq!(sealer.state, SealState::Private);
}

#[tokio::test]
async fn test_private_sealer_insert_failure_stays_private() {
    let envelope = dummy_envelope();

    let mut conductor = MockConductor::new();
    conductor.expect_commit_unsafe_payload().times(0);

    let mut engine = MockSequencerEngineClient::new();
    engine
        .expect_insert_unsafe_payload()
        .times(1)
        .return_once(|_| Err(EngineClientError::RequestError("channel closed".to_string())));

    let mut sealer = PayloadSealer::new_private(envelope, "shadow");
    let result = sealer.step(&Some(conductor), &engine).await;

    assert!(matches!(result.unwrap_err(), SealStepError::Insert(_)));
    assert_eq!(sealer.state, SealState::Private);
}

#[tokio::test]
async fn test_sealer_full_pipeline_no_conductor() {
    let envelope = dummy_envelope();

    let mut engine = MockSequencerEngineClient::new();
    engine.expect_insert_unsafe_payload().times(1).return_once(|_| Ok(L2BlockInfo::default()));

    let conductor: Option<MockConductor> = None;
    let mut sealer = PayloadSealer::new(envelope);

    assert_eq!(sealer.state, SealState::Sealed);

    let result = sealer.step(&conductor, &engine).await;
    assert_eq!(result.unwrap(), SealStepOutcome::Committed);
    assert_eq!(sealer.state, SealState::Committed);

    let result = sealer.step(&conductor, &engine).await;
    assert_eq!(result.unwrap(), SealStepOutcome::Inserted(L2BlockInfo::default()));
}

#[tokio::test]
async fn test_sealer_full_pipeline_with_conductor() {
    let envelope = dummy_envelope();

    let mut conductor = MockConductor::new();
    conductor.expect_commit_unsafe_payload().times(1).return_once(|_| Ok(()));

    let mut engine = MockSequencerEngineClient::new();
    engine.expect_insert_unsafe_payload().times(1).return_once(|_| Ok(L2BlockInfo::default()));

    let conductor = Some(conductor);
    let mut sealer = PayloadSealer::new(envelope);

    let result = sealer.step(&conductor, &engine).await;
    assert_eq!(result.unwrap(), SealStepOutcome::Committed);
    assert_eq!(sealer.state, SealState::Committed);

    let result = sealer.step(&conductor, &engine).await;
    assert_eq!(result.unwrap(), SealStepOutcome::Inserted(L2BlockInfo::default()));
}

#[tokio::test]
async fn test_sealer_conductor_failure_stays_sealed() {
    let envelope = dummy_envelope();

    let mut conductor = MockConductor::new();
    conductor.expect_commit_unsafe_payload().times(1).return_once(|_| Err(conductor_rpc_error()));

    let engine = MockSequencerEngineClient::new();

    let conductor = Some(conductor);
    let mut sealer = PayloadSealer::new(envelope);

    let result = sealer.step(&conductor, &engine).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), SealStepError::Conductor(_)));
    assert_eq!(sealer.state, SealState::Sealed);
}

#[tokio::test]
async fn test_sealer_insert_failure_stays_committed() {
    let envelope = dummy_envelope();

    let mut engine = MockSequencerEngineClient::new();
    engine
        .expect_insert_unsafe_payload()
        .times(1)
        .return_once(|_| Err(EngineClientError::RequestError("channel closed".to_string())));

    let conductor: Option<MockConductor> = None;
    let mut sealer = PayloadSealer::new(envelope);

    let _ = sealer.step(&conductor, &engine).await.unwrap();
    assert_eq!(sealer.state, SealState::Committed);

    let result = sealer.step(&conductor, &engine).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), SealStepError::Insert(_)));
    assert_eq!(sealer.state, SealState::Committed);
}

#[rstest]
#[case::drain_after_insert(false, false)]
#[case::drain_while_inserting(true, false)]
#[case::shutdown(false, true)]
#[tokio::test(start_paused = true)]
async fn test_full_gossip_queue_does_not_block_insert_or_stop(
    #[case] drain_before_ack: bool,
    #[case] shut_down: bool,
) {
    let (gossip_tx, mut gossip_rx) = mpsc::channel(1);
    let mut previous = dummy_envelope();
    let BaseExecutionPayload::V1(payload) = &mut previous.execution_payload else {
        unreachable!("fixture is V1");
    };
    payload.block_number = 0;
    gossip_tx.try_send(previous).unwrap();

    let (admin_tx, admin_rx) = mpsc::channel(1);
    let (stop_tx, stop_rx) = oneshot::channel();
    admin_tx.try_send(SequencerAdminQuery::StopSequencer(stop_tx)).unwrap();
    let (engine_tx, mut engine_rx) = mpsc::channel(1);
    let (head_tx, head_rx) = watch::channel(head_at(0));
    let (_state_tx, state_rx) = watch::channel(EngineState::default());
    let engine = QueuedSequencerEngineClient::new(engine_tx, head_rx, state_rx);

    let mut actor = test_actor_with_clients(
        engine,
        QueuedUnsafePayloadGossipClient::new(gossip_tx),
        RollupConfig { block_time: 2, ..Default::default() },
    );
    actor.admin_api_rx = admin_rx;
    actor.sealer = Some(PayloadSealer::new(dummy_envelope()));
    let cancellation = actor.cancellation_token.clone();
    let task = tokio::spawn(actor.start(()));

    let Some(EngineActorRequest::ResetRequest(reset)) = engine_rx.recv().await else {
        panic!("expected initial reset request");
    };
    reset.result_tx.send(Ok(())).await.unwrap();
    let Some(EngineActorRequest::ProcessLocalUnsafeL2BlockRequest(insert)) =
        tokio::time::timeout(Duration::from_secs(1), engine_rx.recv()).await.unwrap()
    else {
        panic!("expected local insertion before draining the gossip queue");
    };
    assert_eq!(insert.envelope.execution_payload.block_number(), 1);
    let (active_tx, active_rx) = oneshot::channel();
    admin_tx.send(SequencerAdminQuery::SequencerActive(active_tx)).await.unwrap();
    assert!(!active_rx.await.unwrap().unwrap());
    let (conductor_tx, conductor_rx) = oneshot::channel();
    admin_tx.send(SequencerAdminQuery::ConductorEnabled(conductor_tx)).await.unwrap();
    assert!(!conductor_rx.await.unwrap().unwrap());
    let (recovery_tx, recovery_rx) = oneshot::channel();
    admin_tx.send(SequencerAdminQuery::RecoveryMode(recovery_tx)).await.unwrap();
    assert!(!recovery_rx.await.unwrap().unwrap());
    let drain = async |gossip_rx: &mut mpsc::Receiver<BaseExecutionPayloadEnvelope>| {
        assert_eq!(gossip_rx.recv().await.unwrap().execution_payload.block_number(), 0);
        let handed_off =
            tokio::time::timeout(Duration::from_secs(1), gossip_rx.recv()).await.unwrap().unwrap();
        assert_eq!(handed_off.execution_payload.block_number(), 1);
    };
    if drain_before_ack {
        drain(&mut gossip_rx).await;
    }

    let inserted_head = head_at_with_hash(1, B256::with_last_byte(1));
    head_tx.send(inserted_head).unwrap();
    insert.result_tx.unwrap().send(Ok(inserted_head)).await.expect("original insert still pending");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), stop_rx).await.unwrap().unwrap().unwrap(),
        inserted_head.hash()
    );
    assert!(matches!(engine_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));

    if !shut_down && !drain_before_ack {
        drain(&mut gossip_rx).await;
    }
    cancellation.cancel();
    task.await.unwrap().unwrap();
    if shut_down {
        assert_eq!(gossip_rx.recv().await.unwrap().execution_payload.block_number(), 0);
    }
    assert!(gossip_rx.recv().await.is_none(), "unexpected send after shutdown");
}

/// A seal the engine can never insert is abandoned. Its handoff, still waiting behind a full
/// gossip queue, is dropped with it instead of being published once the queue has room.
#[tokio::test(start_paused = true)]
async fn test_uninsertable_seal_drops_undelivered_gossip_handoff() {
    let sealed_parent = head_at_with_hash(10, B256::with_last_byte(10));
    let reorged_head = head_at_with_hash(8, B256::with_last_byte(8));

    let (gossip_tx, mut gossip_rx) = mpsc::channel(1);
    let mut previous = dummy_envelope();
    let BaseExecutionPayload::V1(payload) = &mut previous.execution_payload else {
        unreachable!("fixture is V1");
    };
    payload.block_number = 0;
    gossip_tx.try_send(previous).unwrap();

    let mut engine = MockSequencerEngineClient::new();
    engine.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    engine.expect_insert_unsafe_payload().times(1).return_once(|_| {
        Err(EngineClientError::InsertError(InsertTaskError::ForkchoiceUpdateDidNotApply))
    });
    engine.expect_get_unsafe_head().times(2).returning(move || Ok(reorged_head));

    let (admin_tx, admin_rx) = mpsc::channel(1);
    let (stop_tx, stop_rx) = oneshot::channel();
    let mut actor = test_actor_with_clients(
        engine,
        QueuedUnsafePayloadGossipClient::new(gossip_tx),
        RollupConfig { block_time: 2, ..Default::default() },
    );
    actor.admin_api_rx = admin_rx;
    // Without a conductor the first step commits and queues the handoff behind the full queue.
    actor.sealer = Some(PayloadSealer::new(envelope_on(sealed_parent)));
    actor.is_active = false;
    actor.pending_stop = Some(stop_tx);
    let cancellation = actor.cancellation_token.clone();
    let task = tokio::spawn(actor.start(()));

    // The stop resolves on the unsafe head once the rejected seal is abandoned.
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), stop_rx).await.unwrap().unwrap().unwrap(),
        reorged_head.block_info.hash
    );

    // The actor polls a pending handoff before admin queries, so the answered query proves it
    // ran with room in the queue and still published nothing.
    assert_eq!(gossip_rx.recv().await.unwrap().execution_payload.block_number(), 0);
    let (active_tx, active_rx) = oneshot::channel();
    admin_tx.send(SequencerAdminQuery::SequencerActive(active_tx)).await.unwrap();
    assert!(!active_rx.await.unwrap().unwrap());
    assert!(matches!(gossip_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));

    cancellation.cancel();
    task.await.unwrap().unwrap();
    assert!(gossip_rx.recv().await.is_none(), "rejected payload was published");
}

#[tokio::test(start_paused = true)]
async fn test_closed_gossip_queue_reports_failure_after_insert() {
    let (gossip_tx, gossip_rx) = mpsc::channel(1);
    drop(gossip_rx);
    let mut engine = MockSequencerEngineClient::new();
    engine.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    engine.expect_insert_unsafe_payload().times(1).return_once(|_| Ok(head_at(1)));

    let mut actor = test_actor_with_clients(
        engine,
        QueuedUnsafePayloadGossipClient::new(gossip_tx),
        RollupConfig { block_time: 2, ..Default::default() },
    );
    actor.sealer = Some(PayloadSealer::new(dummy_envelope()));

    let result = tokio::time::timeout(Duration::from_secs(1), actor.start(())).await.unwrap();
    assert!(matches!(result, Err(SequencerActorError::PayloadGossip(_))));
}

const SEAL_RETRY_WINDOW: Duration = Duration::from_secs(1);
const MAX_SEAL_ATTEMPTS_PER_WINDOW: usize = 25;
const SPINNING_SEAL_ATTEMPTS: usize = 1_000;

#[derive(Debug, Clone, Copy)]
enum FailingSealStep {
    Commit(fn() -> ConductorError),
    Insert,
}

fn failing_seal_actor(step: FailingSealStep, attempts: Arc<AtomicUsize>) -> TestSequencerActor {
    let mut actor = test_actor();
    let cancellation_token = actor.cancellation_token.clone();
    let record_attempt = move || {
        if attempts.fetch_add(1, Ordering::Relaxed) >= SPINNING_SEAL_ATTEMPTS {
            cancellation_token.cancel();
        }
    };

    let mut engine = MockSequencerEngineClient::new();
    // Starting through the admin API during boot replaces the initial reset.
    engine.expect_reset_engine_forkchoice().times(..=1).returning(|_| Ok(()));
    engine.expect_prepare_sequencer_start().returning(|_| Ok(()));
    engine.expect_get_unsafe_head().returning(|| Ok(head_at_with_hash(1, B256::with_last_byte(1))));
    let mut gossip = MockUnsafePayloadGossipClient::new();
    match step {
        FailingSealStep::Commit(error) => {
            let mut conductor = MockConductor::new();
            conductor.expect_commit_unsafe_payload().returning(move |_| {
                record_attempt();
                Err(error())
            });
            actor.conductor = Some(conductor);
        }
        FailingSealStep::Insert => {
            gossip.expect_schedule_execution_payload_gossip().times(1).return_once(|_| Ok(()));
            engine.expect_insert_unsafe_payload().returning(move |_| {
                record_attempt();
                Err(EngineClientError::RequestError("channel closed".to_string()))
            });
        }
    }

    let engine = Arc::new(engine);
    let rollup_config = Arc::new(RollupConfig { block_time: 2, ..Default::default() });
    actor.builder.engine_client = Arc::clone(&engine);
    actor.builder.rollup_config = Arc::clone(&rollup_config);
    actor.engine_client = engine;
    actor.rollup_config = rollup_config;
    actor.unsafe_payload_gossip_client = Arc::new(gossip);
    actor.sealer = Some(PayloadSealer::new(dummy_envelope()));
    actor
}

#[rstest]
#[case::commit(FailingSealStep::Commit(conductor_rpc_error))]
#[case::insert(FailingSealStep::Insert)]
#[tokio::test(start_paused = true)]
async fn test_failed_seal_step_retries_are_paced(#[case] step: FailingSealStep) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let actor = failing_seal_actor(step, Arc::clone(&attempts));
    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    tokio::time::sleep(SEAL_RETRY_WINDOW).await;

    let attempts = attempts.load(Ordering::Relaxed);
    assert!(attempts > 1, "failed seal step was not retried");
    assert!(attempts <= MAX_SEAL_ATTEMPTS_PER_WINDOW, "{attempts} seal attempts in the window");
    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

#[rstest]
#[case::not_leader(FailingSealStep::Commit(|| ConductorError::NotLeader), true)]
#[case::rpc_rejected(
    FailingSealStep::Commit(|| ConductorError::Rpc(ClientError::Call(ErrorObject::owned(
        -32000,
        "node is not the leader",
        None::<()>,
    )))),
    true
)]
#[case::binary_rejected(
    FailingSealStep::Commit(|| ConductorError::BinaryRejected {
        status: reqwest::StatusCode::PAYLOAD_TOO_LARGE,
        body: String::new(),
    }),
    true
)]
#[case::rpc_leadership_lost(
    FailingSealStep::Commit(|| ConductorError::Rpc(ClientError::Call(ErrorObject::owned(
        -32000,
        "leadership lost while committing log",
        None::<()>,
    )))),
    false
)]
#[case::binary_not_leader(
    FailingSealStep::Commit(|| ConductorError::BinaryRejected {
        status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        body: "node is not the leader".to_string(),
    }),
    true
)]
#[case::binary_unavailable(
    FailingSealStep::Commit(|| ConductorError::BinaryRejected {
        status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
        body: String::new(),
    }),
    false
)]
#[case::binary_rate_limited(
    FailingSealStep::Commit(|| ConductorError::BinaryRejected {
        status: reqwest::StatusCode::TOO_MANY_REQUESTS,
        body: String::new(),
    }),
    false
)]
#[case::commit_timed_out(FailingSealStep::Commit(|| ConductorError::Rpc(ClientError::RequestTimeout)), false)]
#[case::committed_not_inserted(FailingSealStep::Insert, false)]
#[tokio::test(start_paused = true)]
async fn test_stop_drops_only_uncommitted_failing_seal(
    #[case] step: FailingSealStep,
    #[case] dropped: bool,
) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let (admin_api_tx, admin_api_rx) = mpsc::channel(4);
    let mut actor = failing_seal_actor(step, Arc::clone(&attempts));
    actor.admin_api_rx = admin_api_rx;
    let cancellation_token = actor.cancellation_token.clone();
    let actor_task = tokio::spawn(actor.start(()));

    let (stop_tx, mut stop_rx) = oneshot::channel();
    admin_api_tx.send(SequencerAdminQuery::StopSequencer(stop_tx)).await.unwrap();
    tokio::time::sleep(SEAL_RETRY_WINDOW).await;
    let attempts_after_stop = attempts.load(Ordering::Relaxed);
    tokio::time::sleep(SEAL_RETRY_WINDOW).await;
    let later_attempts = attempts.load(Ordering::Relaxed);

    if dropped {
        assert_eq!(stop_rx.try_recv().unwrap().unwrap(), B256::with_last_byte(1));
        assert_eq!(later_attempts, attempts_after_stop, "dropped seal was retried");
    } else {
        assert!(matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        assert!(later_attempts > attempts_after_stop, "committed seal was not retried");
    }
    cancellation_token.cancel();
    actor_task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn test_stop_during_commit_backoff_waits_for_fresh_refusal() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let mut actor = failing_seal_actor(
        FailingSealStep::Commit(|| ConductorError::NotLeader),
        Arc::clone(&attempts),
    );
    // A conductor-backed sequencer boots stopped, so start it through the admin API first.
    actor.conductor.as_mut().unwrap().expect_leader().times(1).return_once(|| Ok(true));
    let (admin_tx, admin_rx) = mpsc::channel(2);
    actor.admin_api_rx = admin_rx;
    let (start_tx, start_rx) = oneshot::channel();
    admin_tx
        .try_send(SequencerAdminQuery::StartSequencer(B256::with_last_byte(1), start_tx))
        .unwrap();
    let cancellation = actor.cancellation_token.clone();
    let task = tokio::spawn(actor.start(()));
    start_rx.await.unwrap().unwrap();

    // The first refusal has happened while active, but its retry deadline has not elapsed.
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    let (stop_tx, mut stop_rx) = oneshot::channel();
    admin_tx.send(SequencerAdminQuery::StopSequencer(stop_tx)).await.unwrap();
    let (active_tx, active_rx) = oneshot::channel();
    admin_tx.send(SequencerAdminQuery::SequencerActive(active_tx)).await.unwrap();
    assert!(!active_rx.await.unwrap().unwrap());
    assert!(matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    assert_eq!(attempts.load(Ordering::Relaxed), 1);

    assert_eq!(
        tokio::time::timeout(SEAL_RETRY_WINDOW, stop_rx).await.unwrap().unwrap().unwrap(),
        B256::with_last_byte(1)
    );
    tokio::time::sleep(SEAL_RETRY_WINDOW).await;
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    cancellation.cancel();
    task.await.unwrap().unwrap();
}

/// A commit future that can be dropped while pending. `MockConductor` only scripts ready results.
#[derive(Debug)]
struct PendingCommitConductor(Option<mpsc::Sender<oneshot::Sender<()>>>);

#[async_trait]
impl Conductor for PendingCommitConductor {
    async fn leader(&self) -> Result<bool, ConductorError> {
        unreachable!()
    }

    async fn active(&self) -> Result<bool, ConductorError> {
        unreachable!()
    }

    async fn commit_unsafe_payload(
        &self,
        _: &BaseExecutionPayloadEnvelope,
    ) -> Result<(), ConductorError> {
        let Some(started) = &self.0 else {
            return std::future::pending().await;
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        started.send(ack_tx).await.expect("test is waiting for a commit");
        ack_rx.await.expect("original commit should be acknowledged");
        Ok(())
    }

    async fn override_leader(&self) -> Result<(), ConductorError> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn test_status_read_preserves_commit_ack_for_pending_stop() {
    let inserted_head = head_at_with_hash(1, B256::with_last_byte(1));
    let mut engine = MockSequencerEngineClient::new();
    engine.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    engine.expect_insert_unsafe_payload().times(1).return_once(move |_| Ok(inserted_head));
    engine.expect_get_unsafe_head().times(1).return_once(move || Ok(inserted_head));
    let mut gossip = MockUnsafePayloadGossipClient::new();
    gossip.expect_schedule_execution_payload_gossip().times(1).return_once(|_| Ok(()));
    let (commit_tx, mut commit_rx) = mpsc::channel(1);
    let (admin_tx, admin_rx) = mpsc::channel(1);
    let (stop_tx, mut stop_rx) = oneshot::channel();
    admin_tx.try_send(SequencerAdminQuery::StopSequencer(stop_tx)).unwrap();
    let mut actor = test_actor_with_conductor(
        engine,
        gossip,
        RollupConfig { block_time: 2, ..Default::default() },
        Some(PendingCommitConductor(Some(commit_tx))),
    );
    actor.admin_api_rx = admin_rx;
    actor.sealer = Some(PayloadSealer::new(dummy_envelope()));
    let cancellation = actor.cancellation_token.clone();
    let task = tokio::spawn(actor.start(()));
    let ack = tokio::time::timeout(SEAL_RETRY_WINDOW, commit_rx.recv()).await.unwrap().unwrap();
    let (enabled_tx, enabled_rx) = oneshot::channel();
    admin_tx.send(SequencerAdminQuery::ConductorEnabled(enabled_tx)).await.unwrap();
    assert!(enabled_rx.await.unwrap().unwrap());
    assert!(matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    ack.send(()).expect("status read must leave the original commit pending");
    assert_eq!(
        tokio::time::timeout(SEAL_RETRY_WINDOW, stop_rx).await.unwrap().unwrap().unwrap(),
        inserted_head.hash()
    );
    assert!(matches!(commit_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    cancellation.cancel();
    task.await.unwrap().unwrap();
}

#[rstest]
#[case::timeout(false)]
#[case::interrupted(true)]
#[tokio::test(start_paused = true)]
async fn test_stop_waits_for_commit_ack_after_an_uncertain_attempt(#[case] interrupted: bool) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let inserted_head = head_at_with_hash(1, B256::with_last_byte(2));
    let mut engine = MockSequencerEngineClient::new();
    engine.expect_reset_engine_forkchoice().times(1).return_once(|_| Ok(()));
    let resolved = Arc::new(AtomicBool::new(false));
    let inserted = Arc::clone(&resolved);
    engine.expect_insert_unsafe_payload().times(1).return_once(move |_| {
        inserted.store(true, Ordering::Relaxed);
        Ok(inserted_head)
    });
    let head_resolved = Arc::clone(&resolved);
    engine.expect_get_unsafe_head().returning(move || {
        Ok(if head_resolved.load(Ordering::Relaxed) { inserted_head } else { head_at(0) })
    });
    let mut gossip = MockUnsafePayloadGossipClient::new();
    gossip.expect_schedule_execution_payload_gossip().times(1).return_once(|_| Ok(()));
    let mut actor = test_actor_with_clients(
        engine,
        gossip,
        RollupConfig { block_time: 2, ..Default::default() },
    );
    actor.sealer = Some(PayloadSealer::new(dummy_envelope()));
    if interrupted {
        let conductor = Some(PendingCommitConductor(None));
        let step = actor.sealer.as_mut().unwrap().step(&conductor, actor.engine_client.as_ref());
        tokio::pin!(step);
        assert!(futures::poll!(step).is_pending());
    }
    let (allow_commit_tx, allow_commit_rx) = watch::channel(false);
    let mut conductor = MockConductor::new();
    let conductor_attempts = Arc::clone(&attempts);
    conductor.expect_commit_unsafe_payload().returning(move |_| {
        match conductor_attempts.fetch_add(1, Ordering::Relaxed) {
            0 if !interrupted => Err(ConductorError::Rpc(ClientError::RequestTimeout)),
            _ if *allow_commit_rx.borrow() => Ok(()),
            _ => Err(ConductorError::NotLeader),
        }
    });
    actor.conductor = Some(conductor);
    let (admin_tx, admin_rx) = mpsc::channel(1);
    actor.admin_api_rx = admin_rx;
    let (stop_tx, mut stop_rx) = oneshot::channel();
    admin_tx.try_send(SequencerAdminQuery::StopSequencer(stop_tx)).unwrap();
    let cancellation = actor.cancellation_token.clone();
    let task = tokio::spawn(actor.start(()));

    tokio::time::sleep(SEAL_RETRY_WINDOW).await;
    assert!(attempts.load(Ordering::Relaxed) >= if interrupted { 1 } else { 2 });
    assert!(matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));

    allow_commit_tx.send(true).unwrap();
    assert_eq!(
        tokio::time::timeout(SEAL_RETRY_WINDOW, stop_rx).await.unwrap().unwrap().unwrap(),
        inserted_head.hash()
    );
    cancellation.cancel();
    task.await.unwrap().unwrap();
}

/// A [`SequencerActor`] instantiated over the test mocks.
type TestSequencerActor = SequencerActor<
    TestAttributesBuilder,
    MockConductor,
    MockOriginSelector,
    MockSequencerEngineClient,
    MockUnsafePayloadGossipClient,
>;

/// Returns a test actor whose rollup config anchors L2 genesis at 100s with 2s blocks and
/// activates Denim at 102s (block 1) via genesis config. Block timestamps:
/// block 0 → `100_000ms`, block 1 → `102_000ms` (first Denim block), block 2 → `102_200ms`, …
fn denim_seal_target_actor() -> TestSequencerActor {
    let mut actor = test_actor();
    actor.rollup_config = Arc::new(RollupConfig {
        block_time: 2,
        genesis: ChainGenesis { l2_time: 100, ..Default::default() },
        upgrades: UpgradeConfig {
            base: BaseUpgradeConfig { denim: Some(102), ..Default::default() },
            ..Default::default()
        },
        ..Default::default()
    });
    actor
}

#[test]
fn denim_seal_target_is_fixed_offset_into_slot() {
    let actor = denim_seal_target_actor();

    // Block 2's slot starts at T_1 = 102_000ms; the fixed target is T_1 + 150ms
    // (equivalently T_2 − 50ms).
    let expected = UNIX_EPOCH + Duration::from_millis(102_150);
    assert_eq!(actor.block_seal_target(2, Duration::ZERO), expected);
}

#[test]
fn denim_seal_target_ignores_last_seal_duration() {
    let actor = denim_seal_target_actor();

    // Never grant minimum build time when behind: a slow previous seal must not move the
    // target. A target already in the past makes the ticker fire immediately instead.
    let expected = UNIX_EPOCH + Duration::from_millis(102_150);
    assert_eq!(actor.block_seal_target(2, Duration::from_secs(5)), expected);
    assert_eq!(actor.block_seal_target(2, Duration::from_millis(1)), expected);
}

#[test]
fn first_denim_block_seal_target_is_relative_to_own_timestamp() {
    let actor = denim_seal_target_actor();

    // Block 1 is the first Denim-active block; its parent slot spans a full legacy block
    // time, so the target is T_1 − (interval − seal_offset) = 102_000 − 50, not
    // T_0 + 150 = 100_150.
    let expected = UNIX_EPOCH + Duration::from_millis(101_950);
    assert_eq!(actor.block_seal_target(1, Duration::ZERO), expected);
}

#[test]
fn denim_seal_target_uses_configured_offset() {
    let mut actor = denim_seal_target_actor();
    actor.seal_offset = Duration::from_millis(100);

    let expected = UNIX_EPOCH + Duration::from_millis(102_100);
    assert_eq!(actor.block_seal_target(2, Duration::ZERO), expected);
}

#[test]
fn pre_denim_seal_target_keeps_adaptive_compensation() {
    let mut actor = test_actor();
    actor.rollup_config = Arc::new(RollupConfig {
        block_time: 2,
        genesis: ChainGenesis { l2_time: 100, ..Default::default() },
        ..Default::default()
    });

    // Block 5's timestamp is 110s; the target leads it by the previous seal duration.
    let base = UNIX_EPOCH + Duration::from_millis(110_000);
    assert_eq!(
        actor.block_seal_target(5, Duration::from_millis(300)),
        base - Duration::from_millis(300)
    );
    // The compensation is capped at half the block interval.
    assert_eq!(actor.block_seal_target(5, Duration::from_secs(5)), base - Duration::from_secs(1));
}
