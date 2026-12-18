# base-batcher-encoder

Synchronous encoder: L2 blocks → L1 submissions. No async, no I/O.

Produces Single batches. Span decoding stays in protocol/consensus for
historical derivation.

EIP-8141 frame transactions use the same path as other user transactions.
The batcher includes the full signed EIP-2718 envelope, including proof frames
and witnesses, in both blobs and calldata. Derivation checks Zenith activation
when validating the batch. The transaction's internal frames are distinct from
the channel frames used to split compressed data across L1 submissions.

The writable channel is the FIFO tail. Each accepted batch is compressed once;
hard limits are checked before the stream is mutated. `compressed_size_target`
tracks stable output emitted by the compression stream, which a channel with a
target flushes every quarter target of input, and closes after the batch that
reaches it.

`DaEgress` frames compressor output against remaining blob capacity, so a full
blob can emit while the channel is still open. Artifacts are immutable after
creation. A soft-target or protocol-limit close retains the same channel's
partial compressed tail until its L1 deadline or an explicit flush releases it.
A transaction carries consecutive ready blobs up to and including the first one
that holds a channel's last frame, and at most `max_blobs_per_tx`. The safe head
moves only once a channel's last frame is on L1, so the earlier blobs of a
channel wait to go out with it, or until they fill a transaction, instead of
each taking its own. `max_blobs_per_tx` does not close channels.

Channel-close metric `reason` labels: `soft_target`, `protocol_limit`,
`timeout`, `flush`, `discard`.

## Usage

```rust,ignore
use base_batcher_encoder::{
    BatchEncoder, BatchPipeline, DerivationReconciliation, EncoderConfig, StepResult,
    SubmissionPayload,
};

let mut encoder = BatchEncoder::new(rollup_config, EncoderConfig::default())?;

encoder.add_block(block)?;

loop {
    match encoder.step()? {
        StepResult::Idle => break,
        _ => {}
    }
}

while let Some(sub) = encoder.next_submission() {
    match sub.payload() {
        SubmissionPayload::Blobs(blobs) => {
            for blob in blobs {
                let encoded = base_batcher_encoder::FrameEncoder::to_blob(blob.frames())?;
            }
        }
        SubmissionPayload::Calldata(frame) => {
            let _ = base_batcher_encoder::FrameEncoder::to_calldata(&frame);
        }
    }
    // Call encoder.requeue(sub.id) instead if the L1 transaction fails or is dropped.
    encoder.confirm(sub.id, l1_block_number);
    encoder.advance_l1_head(l1_block_number);
}

match encoder.reconcile_derivation(safe_head, current_l1_number) {
    DerivationReconciliation::Consistent => {}
    DerivationReconciliation::SafeHeadMismatch
    | DerivationReconciliation::StalledChannel => {
        encoder.reset();
    }
}
```

## Confirm / requeue

Every `next_submission()` must be followed by `confirm` or `requeue`.
`confirm` records inclusion; blocks stay until `reconcile_derivation`.
`requeue` puts the same immutable artifacts back to ready. Unresolved
submissions remain pending and cannot be leased again.

`FrameEncoder::to_calldata` is `[DERIVATION_VERSION_0] ++ frame.encode()`.
`FrameEncoder::to_blob` packs `[DERIVATION_VERSION_0] ++ frame0.encode() ++ …`
into one blob with `base_common_blobs::BlobEncoder`.
