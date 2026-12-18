//! Round trip through the flush path. Derivation reads back the batches of the blocks the
//! encoder was given, in order, whatever the wire shape the encoder config produces.

use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{b256, keccak256};
use base_batcher_encoder::{BatchPipeline, BatchSubmission, DaType, EncoderConfig};
use base_common_consensus::BaseTxEnvelope;
use base_common_rpc_types::BaseBlockResponse;
use rstest::rstest;

use crate::common::{BlockFixture, EncoderFixture};

/// The number of blocks every case encodes.
const BLOCK_COUNT: u64 = 4;

/// Derivation reads back one batch per encoded block, in order, whatever the DA type, frame
/// size and channel split. `blob_count` and `channel_count` pin the wire shape each case targets.
#[rstest]
#[case::blobs(EncoderConfig::default(), 1_000, 1, 1)]
#[case::calldata(
    EncoderConfig { da_type: DaType::Calldata, ..EncoderConfig::default() },
    1_000,
    0,
    1
)]
#[case::calldata_small_frames(
    EncoderConfig { da_type: DaType::Calldata, max_frame_size: 64, ..EncoderConfig::default() },
    1_000,
    0,
    1
)]
#[case::blobs_small_frames(
    EncoderConfig { max_frame_size: 64, ..EncoderConfig::default() },
    1_000,
    1,
    1
)]
#[case::channel_across_blobs_and_transactions(
    EncoderConfig { max_blobs_per_tx: 2, ..EncoderConfig::default() },
    200_000,
    7,
    1
)]
// A target of one byte closes every channel on its first block.
#[case::channels_packed_in_one_blob(
    EncoderConfig { compressed_size_target: Some(1), ..EncoderConfig::default() },
    1_000,
    1,
    BLOCK_COUNT as usize
)]
fn derivation_reads_back_the_encoded_blocks(
    #[case] config: EncoderConfig,
    #[case] payload_len: usize,
    #[case] blob_count: usize,
    #[case] channel_count: usize,
) {
    let fixture = EncoderFixture::new(config);
    let mut encoder = fixture.encoder();
    let blocks = BlockFixture::chain(BLOCK_COUNT, payload_len);
    for block in &blocks {
        encoder.add_block(block.clone()).expect("fixture blocks should chain from genesis");
    }

    let submissions = encoder.encode_and_drain().expect("blocks should encode");
    assert_eq!(submissions.iter().map(BatchSubmission::blob_count).sum::<usize>(), blob_count);

    let derived = fixture.derive(&submissions);
    assert_eq!(derived.len(), channel_count);
    assert_eq!(derived.concat(), BlockFixture::batches(&blocks));
}

/// Full `eth_getBlockByNumber` response from the local Zenith builder, block 946.
/// Two deposits precede a leanSPHINCS account transaction and two EIP-1559 transfers.
#[rstest]
#[case::blobs(DaType::Blob)]
#[case::calldata(DaType::Calldata)]
fn zenith_preserves_frame_witness_and_transaction_order(#[case] da_type: DaType) {
    let rpc: BaseBlockResponse =
        serde_json::from_str(include_str!("fixtures/zenith-block.json")).unwrap();
    let block = rpc
        .map_header(|header| header.into_inner())
        .into_consensus()
        .map_transactions(|tx| tx.inner.into_inner());
    // Split the 5,646-byte signature across channel frames.
    let fixture =
        EncoderFixture::new(EncoderConfig { da_type, max_frame_size: 1024, ..Default::default() });
    let mut encoder = fixture.encoder();
    encoder.add_block(block).unwrap();
    let batches = fixture.derive(&encoder.encode_and_drain().unwrap()).concat();
    let [batch] = batches.as_slice() else { panic!("expected one batch") };
    // The wire digest of the originally submitted envelope is not its EIP-8141 transaction ID.
    assert_eq!(
        keccak256(&batch.transactions[0]),
        b256!("f1204d456f0265307ea6024cf18ec9b29af2e9889ee8920f1228fb091e827a5e")
    );
    let hashes: Vec<_> = batch
        .transactions
        .iter()
        .map(|raw| BaseTxEnvelope::decode_2718_exact(raw).unwrap().tx_hash())
        .collect();
    assert_eq!(
        hashes,
        [
            b256!("a1dd34af61d725f5f379f68b98aad8544efce482fa48476c61b00825c1b90b3c"),
            b256!("61454d0ec342cc3a60558ca64e93c7677056d6d913654d5cf14bbba6ee7e7a56"),
            b256!("5863082f20f396a33bceee9b113aed7cc8fa9092efeeefb4511ef8284e8a53b1"),
        ]
    );
}

mod compact {
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };

    use alloy_consensus::{Sealable, TxEip8141};
    use alloy_eips::eip8141::PROOF_CLAIM_LENGTH;
    use base_common_consensus::PqAuth;
    use lean_sphincs::{MESSAGE_LEN, SECRET_KEY_LEN};

    use super::*;

    #[test]
    fn pq_target_freezes_the_channel_and_reset_discards_the_worker() {
        let rpc: BaseBlockResponse =
            serde_json::from_str(include_str!("fixtures/zenith-block.json")).unwrap();
        let block = rpc
            .map_header(|header| header.into_inner())
            .into_consensus()
            .map_transactions(|tx| tx.inner.into_inner());
        let BaseTxEnvelope::Eip8141(original) = &block.body.transactions[2] else {
            panic!("expected PQ frame")
        };
        let mut tx = original.inner().clone();
        tx.frames[0].data = tx.frames[0].data.slice(..PROOF_CLAIM_LENGTH);
        // Two distinct detached claims per transaction: the target counts frames.
        let mut second = tx.frames[0].clone();
        let mut claim = second.data.to_vec();
        claim[0] ^= 1;
        second.data = claim.into();
        tx.frames.insert(1, second);
        let mut cfg = base_common_genesis::RollupConfig {
            l2_chain_id: PqAuth::CHAIN.into(),
            ..Default::default()
        };
        cfg.upgrades.base.zenith = Some(0);
        let fixture = EncoderFixture::with_rollup_config(EncoderConfig::default(), cfg);
        let mut encoder = fixture.encoder();
        let mut first = BlockFixture::block(Default::default(), 1, 16);
        let half = base_batcher_encoder::Channel::TARGET_CLAIMS / 2;
        for n in 1..=(half as u64 - 1) {
            tx.nonce = n;
            first.body.transactions.push(BaseTxEnvelope::Eip8141(tx.clone().seal_slow()));
        }
        let mut last = BlockFixture::block(first.header.hash_slow(), 2, 16);
        tx.nonce = half as u64;
        last.body.transactions.push(BaseTxEnvelope::Eip8141(tx.clone().seal_slow()));
        for _ in 0..2 {
            encoder.reset();
            encoder.add_block(first.clone()).unwrap();
            encoder.step().unwrap();
            assert!(!encoder.encoding_pending());
            encoder.add_block(last.clone()).unwrap();
            encoder.step().unwrap();
            assert!(encoder.encoding_pending());
            assert!(encoder.next_submission().is_none());
        }
        // No witnesses were supplied. Do not fall back to a regular channel on error.
        assert!(encoder.flush().is_err());
        assert!(encoder.next_submission().is_none());
        encoder.reset();
        assert!(!encoder.encoding_pending());
        let ordinary = BlockFixture::block(Default::default(), 1, 32);
        encoder.add_block(ordinary.clone()).unwrap();
        let submissions = encoder.encode_and_drain().unwrap();
        assert_eq!(fixture.derive(&submissions).concat(), BlockFixture::batches(&[ordinary]));
    }

    #[test]
    fn pq_pipeline_overlaps_next_channel_while_proving_and_bounds_in_flight() {
        let rpc: BaseBlockResponse =
            serde_json::from_str(include_str!("fixtures/zenith-block.json")).unwrap();
        let block = rpc
            .map_header(|header| header.into_inner())
            .into_consensus()
            .map_transactions(|tx| tx.inner.into_inner());
        let BaseTxEnvelope::Eip8141(original) = &block.body.transactions[2] else {
            panic!("expected PQ frame")
        };
        let mut tx = original.inner().clone();
        tx.frames[0].data = tx.frames[0].data.slice(..PROOF_CLAIM_LENGTH);
        let mut second = tx.frames[0].clone();
        let mut claim = second.data.to_vec();
        claim[0] ^= 1;
        second.data = claim.into();
        tx.frames.insert(1, second);

        let mut cfg = base_common_genesis::RollupConfig {
            l2_chain_id: PqAuth::CHAIN.into(),
            ..Default::default()
        };
        cfg.upgrades.base.zenith = Some(0);
        let fixture = EncoderFixture::with_rollup_config(EncoderConfig::default(), cfg);
        let mut encoder = fixture.encoder();

        let started = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Barrier::new(3));
        let started_cb = Arc::clone(&started);
        let release_cb = Arc::clone(&release);
        encoder.set_sidecar_source(Arc::new(move |_hashes| {
            started_cb.fetch_add(1, Ordering::SeqCst);
            release_cb.wait();
            None
        }));

        let txs_per_channel = base_batcher_encoder::Channel::TARGET_CLAIMS / 2;
        let mut parent = Default::default();
        for ch in 0..3u64 {
            let mut blk = BlockFixture::block(parent, ch + 1, 16);
            for n in 0..txs_per_channel {
                tx.nonce = ch * (txs_per_channel as u64) + (n as u64) + 1;
                blk.body.transactions.push(BaseTxEnvelope::Eip8141(tx.clone().seal_slow()));
            }
            parent = blk.header.hash_slow();
            encoder.add_block(blk).unwrap();
        }

        // Channel 1 starts proving, and step() still accepts and starts channel 2 concurrently.
        assert_eq!(encoder.step().unwrap(), base_batcher_encoder::StepResult::ChannelClosed);
        assert!(encoder.encoding_pending());
        assert_eq!(encoder.step().unwrap(), base_batcher_encoder::StepResult::ChannelClosed);
        // Channel 3 is bounded by MAX_PROVING_CHANNELS = 2 and stays idle until a slot clears.
        assert_eq!(encoder.step().unwrap(), base_batcher_encoder::StepResult::Idle);
        while started.load(Ordering::SeqCst) < 2 {
            std::thread::yield_now();
        }
        assert_eq!(started.load(Ordering::SeqCst), 2);
        release.wait();
        encoder.reset();
        assert!(!encoder.encoding_pending());
    }

    #[test]
    fn zenith_pq_aggregate_derives_exact_transactions_from_blobs() {
        let rpc: BaseBlockResponse =
            serde_json::from_str(include_str!("fixtures/zenith-block.json")).unwrap();
        let mut block = rpc
            .map_header(|header| header.into_inner())
            .into_consensus()
            .map_transactions(|tx| tx.inner.into_inner());
        let BaseTxEnvelope::Eip8141(original) = &block.body.transactions[2] else {
            panic!("expected PQ frame")
        };
        let mut tx: TxEip8141 = original.inner().clone();
        let mut witness = tx.frames[0].data[PROOF_CLAIM_LENGTH..PROOF_CLAIM_LENGTH + 36].to_vec();
        tx.frames[0].data = tx.frames[0].data.slice(..PROOF_CLAIM_LENGTH);
        let mut message = [0; MESSAGE_LEN];
        message[..32].copy_from_slice(tx.signature_hash().as_slice());
        witness.extend(lean_sphincs::sign(&[11; SECRET_KEY_LEN], &message).to_bytes());

        block.body.transactions[2] = BaseTxEnvelope::Eip8141(tx.clone().seal_slow());
        let mut middle = BlockFixture::block(block.header.hash_slow(), block.header.number + 1, 64);
        middle.header.timestamp = block.header.timestamp;
        let mut last = block.clone();
        last.header.parent_hash = middle.header.hash_slow();
        last.header.number += 2;
        let mut next = tx.clone();
        next.nonce += 1;
        message[..32].copy_from_slice(next.signature_hash().as_slice());
        let mut next_witness = witness[..36].to_vec();
        next_witness.extend(lean_sphincs::sign(&[11; SECRET_KEY_LEN], &message).to_bytes());

        last.body.transactions[2] = BaseTxEnvelope::Eip8141(next.clone().seal_slow());
        let blocks = [block, middle, last];
        let expected = BlockFixture::batches(&blocks);
        let mut cfg = base_common_genesis::RollupConfig {
            l2_chain_id: PqAuth::CHAIN.into(),
            ..Default::default()
        };
        cfg.upgrades.base.zenith = Some(0);
        let fixture = EncoderFixture::with_rollup_config(EncoderConfig::default(), cfg);
        let mut encoder = fixture.encoder();
        let expected_hashes = [blocks[0].header.hash_slow(), blocks[2].header.hash_slow()];
        let records = vec![(tx.tx_hash(), witness.into()), (next.tx_hash(), next_witness.into())];
        encoder.set_sidecar_source(Arc::new(move |hashes| {
            assert_eq!(hashes, expected_hashes);
            Some(records.clone())
        }));
        encoder.advance_l1_head(1);
        for block in blocks {
            encoder.add_block(block).unwrap();
            encoder.step().unwrap();
        }
        assert!(encoder.next_submission().is_none());
        encoder.advance_l1_head(3);
        assert!(encoder.encoding_pending());
        let submissions = encoder.encode_and_drain().unwrap();
        assert_eq!(submissions.iter().map(BatchSubmission::blob_count).sum::<usize>(), 1);
        drop(encoder);
        assert!(!PqAuth::permits(&tx));
        assert_eq!(fixture.derive(&submissions), [expected]);
        assert!(PqAuth::permits(&tx));
        assert!(PqAuth::permits(&next));
    }
}
