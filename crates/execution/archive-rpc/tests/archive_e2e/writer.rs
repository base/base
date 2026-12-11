//! End-to-end verification of the node's read-only `--archive.export-server.listen` serving the
//! standalone `ArchiveWriter` sidecar while the same node serves pruned RPCs directly.

use std::{sync::Arc, time::Duration};

use alloy_primitives::B256;
use base_archive::BlockVerifier;
use base_archive_rpc::{ArchiveArgs, ArchiveExtension, ExportServerArgs};
use base_execution_chainspec::BaseChainSpec;
use base_exoware_archive::{
    ArchiveConfig, ArchiveStore, ArchiveWriter, ExowareArchive, ExowareStore, PublisherOptions,
    RemoteBlockSource, RemoteBlockSourceOptions, SegmentAuditor,
};
use base_node_runner::test_utils::TestHarness;
use base_test_utils::build_test_genesis;
use reth_chainspec::EthChainSpec;
use reth_storage_api::{BlockReader, errors::ProviderError};

use crate::helpers::{
    ACTIVE_BLOCKS, BLOCKS_PER_SEGMENT, E2E_TIMEOUT, NAMESPACE, TIP, archive_args, archive_node,
    build_active_blocks, call, hash_requests, number_requests, short_retention, wait_for_segment,
};

#[tokio::test(flavor = "multi_thread")]
async fn pruned_node_serves_export_endpoint_for_standalone_writer_while_reading_archive() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        // 1. Prune safety: an export-server node refuses Full pruning and short prune distances
        //    at or below --archive.export-server.min-retention-blocks at startup.
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let too_short_args = ArchiveArgs {
            export_server: ExportServerArgs {
                archive_export_server_listen: Some("127.0.0.1:0".parse().unwrap()),
                ..ExportServerArgs::default()
            },
            ..ArchiveArgs::default()
        };
        let short_err = TestHarness::builder()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_retention(short_retention())
            .with_ext::<ArchiveExtension>(too_short_args)
            .build()
            .await
            .expect_err("export-server node with distance <= min-retention-blocks must refuse");
        assert!(
            format!("{short_err:#}").contains("min-retention-blocks"),
            "refusal must name min-retention-blocks: {short_err:#}"
        );

        let mut full_prune = short_retention();
        full_prune.pruning.storage_history_distance = None;
        full_prune.pruning.storage_history_full = true;
        let bad_args = ArchiveArgs {
            export_server: ExportServerArgs {
                archive_export_server_listen: Some("127.0.0.1:0".parse().unwrap()),
                archive_export_server_min_retention_blocks: BLOCKS_PER_SEGMENT + 2,
                ..ExportServerArgs::default()
            },
            ..ArchiveArgs::default()
        };
        let err = TestHarness::builder()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_retention(full_prune)
            .with_ext::<ArchiveExtension>(bad_args)
            .build()
            .await
            .expect_err("export-server node with Full storage pruning must refuse to start");
        assert!(
            format!("{err:#}").contains("StorageHistory"),
            "refusal must name StorageHistory: {err:#}"
        );

        // 2. Stand up Exoware simulator and reserve an ephemeral port for the node's read-only
        //    --archive.export-server.listen.
        let (simulator, sim_url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = Arc::new(
            ExowareStore::connect(&sim_url, NAMESPACE, Duration::from_secs(5)).expect("store"),
        );
        let export_token = "e2e-export-bearer-token";
        let export_probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let export_addr = export_probe.local_addr().expect("addr");
        drop(export_probe);
        let export_url = format!("http://{export_addr}");

        // 3. Launch a pruned full node with BOTH direct in-node archive reader
        //    (--archive.exoware.url) AND read-only export server enabled simultaneously.
        let mut combined_args = archive_args(&sim_url);
        combined_args.export_server = ExportServerArgs {
            archive_export_server_listen: Some(export_addr),
            archive_export_server_min_retention_blocks: BLOCKS_PER_SEGMENT + 2,
            auth_token_override: Some(export_token.to_string()),
            ..ExportServerArgs::default()
        };
        let harness = archive_node(Arc::clone(&chain_spec), short_retention(), combined_args).await;
        let client = harness.rpc_client().expect("rpc client");

        let (contract, tx_hashes) = build_active_blocks(&harness).await;
        harness.advance_chain(BLOCKS_PER_SEGMENT * 2 - (ACTIVE_BLOCKS + 2)).await.expect("advance");

        let provider = harness.blockchain_provider();
        let blocks: Vec<(u64, B256)> = (1..=ACTIVE_BLOCKS)
            .map(|n| {
                let block = provider.block_by_number(n).expect("read").expect("block exists");
                (n, block.header.hash_slow())
            })
            .collect();
        let requests: Vec<_> = number_requests(&blocks, contract, true)
            .into_iter()
            .chain(hash_requests(&blocks, &tx_hashes))
            .collect();
        let mut expected = Vec::with_capacity(requests.len());
        for (method, params) in &requests {
            let val = call(&client, method, params.clone()).await;
            assert!(
                val.get("code").is_none() && val.get("transport").is_none() && !val.is_null(),
                "{method} {params} must succeed before pruning, got {val}"
            );
            expected.push(val);
        }

        // 4. Start standalone ArchiveWriter configured with a multi-node pool containing a dead
        //    primary upstream + the live base-reth-node export endpoint (verifying automatic
        //    failover + Bearer auth + HTTP/2 block/changeset export with zero in-process writer).
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let dead_url = format!("http://{}", dead_listener.local_addr().expect("addr"));
        drop(dead_listener);

        let config = ArchiveConfig::new(
            chain_spec.chain().id(),
            chain_spec.genesis_hash(),
            BLOCKS_PER_SEGMENT,
            0,
            None,
        )
        .expect("config");
        let writer_source = Arc::new(
            RemoteBlockSource::connect(
                &[dead_url, export_url.clone()],
                BlockVerifier::new(Arc::clone(&chain_spec)),
                chain_spec.chain().id(),
                chain_spec.genesis_hash(),
                RemoteBlockSourceOptions {
                    auth_token: Some(base_exoware_archive::BearerToken::new(export_token).unwrap()),
                    cooldown: Duration::from_secs(30),
                    ..RemoteBlockSourceOptions::default()
                },
            )
            .expect("remote block source"),
        );
        let writer = ArchiveWriter {
            store: Arc::clone(&store),
            source: writer_source,
            verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
            config,
            options: PublisherOptions {
                idle_interval: Duration::from_millis(50),
                ..PublisherOptions::default()
            },
            provision: true,
        };
        let (writer_stop_tx, writer_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let writer_task = tokio::spawn(writer.run_until(async move {
            let _ = writer_stop_rx.await;
        }));

        // Advance the node past local retention while the standalone writer archives segments.
        wait_for_segment(&store, 0).await;
        while harness.latest_block().number < TIP {
            harness.advance_chain(BLOCKS_PER_SEGMENT).await.expect("advance");
            let head = harness.latest_block().number;
            wait_for_segment(&store, head / BLOCKS_PER_SEGMENT - 2).await;
        }

        assert!(
            matches!(provider.block_by_number(1), Err(ProviderError::BlockExpired { .. })),
            "block 1 body must be pruned locally"
        );

        // 5. Pruned node serves every covered RPC over standalone-writer-archived data with exact
        //    JSON parity against pre-prune responses.
        for ((method, params), pre_prune) in requests.iter().zip(&expected) {
            let post_prune = call(&client, method, params.clone()).await;
            assert_eq!(
                &post_prune, pre_prune,
                "{method} {params} post-prune response diverged when archived by standalone writer"
            );
        }

        // 6. Stop writer, audit every published segment, and verify idempotent restart does not
        //    corrupt or regress markers.
        let _ = writer_stop_tx.send(());
        writer_task.await.expect("writer joins").expect("writer stops cleanly");
        let highest_before = ExowareArchive::<ExowareStore>::highest_marker(&store.session())
            .await
            .expect("read marker")
            .expect("segments published");
        let auditor = SegmentAuditor::new(
            ExowareArchive::new(Arc::clone(&store)),
            config,
            BlockVerifier::new(Arc::clone(&chain_spec)),
        );
        for seg in 0..=highest_before.segment {
            assert!(auditor.audit_segment(seg).await.expect("audit").is_clean(), "segment {seg}");
        }

        // Restart a fresh standalone writer against the already-populated store; it resumes at
        // highest + 1 without rewriting or altering any committed segment.
        let rerun_src = Arc::new(
            RemoteBlockSource::connect(
                std::slice::from_ref(&export_url),
                BlockVerifier::new(Arc::clone(&chain_spec)),
                chain_spec.chain().id(),
                chain_spec.genesis_hash(),
                RemoteBlockSourceOptions {
                    auth_token: Some(base_exoware_archive::BearerToken::new(export_token).unwrap()),
                    ..RemoteBlockSourceOptions::default()
                },
            )
            .expect("rerun source"),
        );
        let rerun = ArchiveWriter {
            store: Arc::clone(&store),
            source: rerun_src,
            verifier: BlockVerifier::new(Arc::clone(&chain_spec)),
            config,
            options: PublisherOptions {
                idle_interval: Duration::from_millis(50),
                ..PublisherOptions::default()
            },
            provision: true,
        };
        let (rerun_stop_tx, rerun_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let rerun_task = tokio::spawn(rerun.run_until(async move {
            let _ = rerun_stop_rx.await;
        }));
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = rerun_stop_tx.send(());
        rerun_task.await.expect("rerun joins").expect("rerun stops cleanly");
        let highest_after = ExowareArchive::<ExowareStore>::highest_marker(&store.session())
            .await
            .expect("read marker")
            .expect("segments present");
        assert!(highest_after.segment >= highest_before.segment);
        for seg in 0..=highest_after.segment {
            assert!(
                auditor.audit_segment(seg).await.expect("audit after rerun").is_clean(),
                "segment {seg} clean after idempotent rerun"
            );
        }

        simulator.abort();
    })
    .await
    .expect("standalone writer e2e test timed out");
}
