use base_consensus_rpc::BaseP2PApiClient;

use crate::actors::{
    generator::{block_builder::PayloadVersion, seed::SEED_GENERATOR_BUILDER},
    network::mocks::{ForwardedUnsafeBlock, builder::TestNetworkBuilder},
};

/// Test that we can properly gossip blocks to the sequencer.
#[tokio::test(flavor = "multi_thread")]
async fn test_sequencer_network_conn() -> anyhow::Result<()> {
    let mut builder = TestNetworkBuilder::new().set_sequencer();

    let sequencer_network = builder.build(vec![]).await;
    let enr_1 = sequencer_network.peer_enr().await?;

    let mut validator_network = builder.build(vec![enr_1]).await;

    sequencer_network.is_connected_to_with_retries(&validator_network).await?;

    validator_network.is_connected_to_with_retries(&sequencer_network).await?;

    let mut seed_generator = SEED_GENERATOR_BUILDER.next_generator();

    let envelope = seed_generator.random_valid_payload(PayloadVersion::V1)?;

    sequencer_network.inbound_data.gossip_payload_tx.send(envelope.clone()).await?;

    let forwarded_block = validator_network
        .blocks_rx
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("No block received"))?;
    let block = match forwarded_block {
        ForwardedUnsafeBlock::P2p(block) => block,
        ForwardedUnsafeBlock::Admin(block) => {
            anyhow::bail!("P2P block was forwarded through the admin path: {block:?}")
        }
    };

    assert_eq!(block.parent_beacon_block_root, envelope.parent_beacon_block_root);
    assert_eq!(block.execution_payload, envelope.execution_payload);

    Ok(())
}

/// Test that the network can properly propagate blocks to all connected peers.
///
/// We are setting up a linear network topology, and we check that the block propagates to every
/// block of the network.
#[tokio::test(flavor = "multi_thread")]
async fn test_sequencer_network_propagation() -> anyhow::Result<()> {
    const NETWORKS: usize = 10;

    let mut builder = TestNetworkBuilder::new().set_sequencer();

    let sequencer_network = builder.build(vec![]).await;
    let mut previous_enrs = vec![sequencer_network.peer_enr().await?];

    let mut validator_networks = Vec::new();

    for _ in 0..NETWORKS {
        let network = builder.build(previous_enrs.clone()).await;

        previous_enrs.push(network.peer_enr().await?);
        validator_networks.push(network);
    }

    // Check that all networks are connected to the sequencer.
    for network in &validator_networks {
        network.is_connected_to_with_retries(&sequencer_network).await?;
    }

    // Send a block to the sequencer.
    let mut seed_generator = SEED_GENERATOR_BUILDER.next_generator();

    let envelope = seed_generator.random_valid_payload(PayloadVersion::V1)?;

    sequencer_network.inbound_data.gossip_payload_tx.send(envelope.clone()).await?;

    // Check that the block propagates to all networks.
    for network in &mut validator_networks {
        let forwarded_block =
            network.blocks_rx.recv().await.ok_or_else(|| anyhow::anyhow!("No block received"))?;
        let block = match forwarded_block {
            ForwardedUnsafeBlock::P2p(block) => block,
            ForwardedUnsafeBlock::Admin(block) => {
                anyhow::bail!("P2P block was forwarded through the admin path: {block:?}")
            }
        };

        assert_eq!(block.parent_beacon_block_root, envelope.parent_beacon_block_root);
        assert_eq!(block.execution_payload, envelope.execution_payload);
    }

    Ok(())
}

/// A sequencer with discovery disabled must not dial bootnodes, while still connecting to trusted
/// peers, serving `opp2p_*` RPCs cleanly, and signing/publishing unsafe blocks.
#[tokio::test(flavor = "multi_thread")]
async fn test_sequencer_no_discovery_isolates_bootnode_and_gossips_to_trusted_peer()
-> anyhow::Result<()> {
    let mut builder = TestNetworkBuilder::new();
    let bootnode = builder.build(vec![]).await;
    let bootnode_enr = bootnode.peer_enr().await?;
    let bootnode_peer_id = bootnode.peer_id().await?;

    let mut trusted_validator = builder.build(vec![]).await;
    let trusted_addr = trusted_validator.listen_multiaddr().await?.parse()?;
    let trusted_peer_id = trusted_validator.peer_id().await?;

    builder = builder.set_sequencer();
    trusted_validator.inbound_data.signer.send(builder.unsafe_block_signer()).await?;

    let sequencer = builder
        .with_no_discovery(true)
        .with_trusted_peers(vec![trusted_addr])
        .build(vec![bootnode_enr])
        .await;

    sequencer.is_connected_to_with_retries(&trusted_validator).await?;
    trusted_validator.is_connected_to_with_retries(&sequencer).await?;

    let mut seed_generator = SEED_GENERATOR_BUILDER.next_generator();
    let envelope = seed_generator.random_valid_payload(PayloadVersion::V1)?;
    sequencer.inbound_data.gossip_payload_tx.send(envelope.clone()).await?;

    let forwarded_block = trusted_validator
        .blocks_rx
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("No block received"))?;
    let block = match forwarded_block {
        ForwardedUnsafeBlock::P2p(block) => block,
        ForwardedUnsafeBlock::Admin(block) => {
            anyhow::bail!("P2P block was forwarded through the admin path: {block:?}")
        }
    };
    assert_eq!(block.parent_beacon_block_root, envelope.parent_beacon_block_root);
    assert_eq!(block.execution_payload, envelope.execution_payload);

    let (_server, rpc) = sequencer.spawn_p2p_rpc().await?;
    assert!(rpc.opp2p_discovery_table().await?.is_empty());
    let count = rpc.opp2p_peer_count().await?;
    assert_eq!(count.connected_discovery, None);
    assert_eq!(count.connected_gossip, 1);
    let stats = rpc.opp2p_peer_stats().await?;
    assert_eq!(stats.table, 0);
    assert_eq!(stats.connected, 1);
    let self_info = rpc.opp2p_self().await?;
    assert!(self_info.enr.is_none());
    assert!(!self_info.node_id.is_empty());
    let peers = rpc.opp2p_peers(true).await?;
    assert_eq!(peers.total_connected, 1);
    assert!(peers.peers.contains_key(&trusted_peer_id));
    assert!(!peers.peers.contains_key(&bootnode_peer_id));
    assert_eq!(bootnode.peers().await?.total_connected, 0);

    Ok(())
}
