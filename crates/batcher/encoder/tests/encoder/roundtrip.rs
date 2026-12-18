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

/// Full eth_getBlockByNumber response from the local Zenith builder, block 946.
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
