//! One derivation channel and its admission / close types.

use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use alloy_primitives::{B256, Bytes};
use alloy_rlp::Encodable;
use base_common_consensus::PqAuth;
use base_common_genesis::RollupConfig;
use base_comp::CompressionStream;
use base_protocol::{
    BLOB_DERIVATION_PREFIX_SIZE, BLOB_MAX_DATA_SIZE, BatchType, ChannelId, Frame, PqBatch,
    SingleBatch,
};

use crate::{BatcherMetrics, CompressionError, EncoderConfig, EncoderConfigError};

/// Result of appending one complete `SingleBatch` to a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelAddOutcome {
    /// The batch was committed and the channel remains below its soft target.
    Accepted,
    /// The batch was committed and reached the optional soft target.
    TargetReached,
    /// The batch was not committed because a hard channel limit would be exceeded.
    Rejected(ChannelLimit),
}

/// Hard derivation limit preventing one batch from joining a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ChannelLimit {
    /// Adding another whole block would exceed the aggregate verification bound.
    #[error("too many compact claims or blocks for one aggregate")]
    Aggregate,
    /// Uncompressed channel RLP bytes exceed the fork-specific decoder limit.
    #[error("channel RLP requires {required} bytes, maximum is {maximum}")]
    RlpBytes {
        /// Required bytes after appending the candidate batch.
        required: u64,
        /// Fork-specific maximum.
        maximum: u64,
    },
    /// The finished channel cannot be represented by sequential `u16` frame numbers.
    #[error("channel requires {required} frames, maximum is {maximum}")]
    FrameCount {
        /// Conservatively required frames.
        required: usize,
        /// Maximum representable frame count.
        maximum: usize,
    },
    /// Compressed bytes and frame storage exceed the assembled-channel limit.
    #[error("assembled channel may require {required} bytes, maximum is {maximum}")]
    AssembledBytes {
        /// Conservative assembled size.
        required: u64,
        /// Fork-specific maximum.
        maximum: u64,
    },
}

/// Why a writable channel stopped accepting batches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelCloseReason {
    /// The optional compressed-size target was reached.
    SoftTarget,
    /// The next batch would exceed a hard derivation limit.
    ProtocolLimit,
    /// The channel reached its operational L1 block timeout.
    Timeout,
    /// The caller explicitly requested an administrative flush.
    Flush,
}

impl ChannelCloseReason {
    /// Returns the bounded metric label for this reason.
    pub const fn metric_label(self) -> &'static str {
        match self {
            Self::SoftTarget => BatcherMetrics::REASON_SOFT_TARGET,
            Self::ProtocolLimit => BatcherMetrics::REASON_PROTOCOL_LIMIT,
            Self::Timeout => BatcherMetrics::REASON_TIMEOUT,
            Self::Flush => BatcherMetrics::REASON_FLUSH,
        }
    }
}

/// Error returned by a channel state transition.
#[derive(Debug, thiserror::Error)]
pub enum ChannelError {
    /// A detached claim must not be published without an aggregate.
    #[error("missing witness or invalid PQ aggregate")]
    PqAggregate,
    /// Compression failed.
    #[error(transparent)]
    Compression(#[from] CompressionError),
    /// A batch was appended after the channel closed.
    #[error("cannot append a batch to a closed channel")]
    Closed,
    /// A frame requests compressed bytes not present in the channel output.
    #[error("frame requires {requested} bytes, but only {available} are available")]
    OutputUnderflow {
        /// Requested compressed bytes.
        requested: usize,
        /// Available compressed bytes.
        available: usize,
    },
    /// The finished channel cannot be represented by sequential `u16` frame numbers.
    #[error("channel requires {frame_count} frames, exceeding the maximum {maximum}")]
    TooManyFrames {
        /// Number of frames required for the channel.
        frame_count: usize,
        /// Maximum representable frame count.
        maximum: usize,
    },
    /// A terminal frame was requested before the closed channel tail was complete.
    #[error("terminal frame does not consume the complete closed channel tail")]
    InvalidTerminalTransition,
}

/// Fetch ordered sidecars for the requested PQ-bearing block hashes on the proof worker.
pub type SidecarSource = Arc<dyn Fn(Vec<B256>) -> Option<Vec<(B256, Bytes)>> + Send + Sync>;

/// In-flight proof for a frozen channel suffix. Dropping the receiver discards stale results.
#[derive(Debug)]
pub struct ChannelProof {
    reason: ChannelCloseReason,
    started: Instant,
    result: mpsc::Receiver<Option<Vec<u8>>>,
}

/// One encoding channel, from first batch until the safe head covers it.
#[derive(derive_more::Debug)]
pub struct Channel {
    /// Unique derivation channel identifier.
    id: ChannelId,
    /// Rollup rules used for timestamp-dependent protocol limits.
    #[debug(skip)]
    rollup_config: Arc<RollupConfig>,
    /// Compressor present only while the channel accepts batches.
    #[debug(skip)]
    compressor: Option<CompressionStream>,
    /// Compressed bytes emitted but not yet assigned to immutable DA artifacts.
    #[debug(skip)]
    output: VecDeque<Bytes>,
    /// Number of bytes currently available in `output`.
    available_output: usize,
    /// Total compressed bytes emitted by this channel.
    compressed_bytes: u64,
    /// Maximum serialized frame size.
    max_frame_size: usize,
    /// Optional soft compressed-size target.
    compressed_size_target: Option<usize>,
    /// Number of accepted uncompressed RLP bytes.
    input_bytes: u64,
    /// Reused buffer for one encoded `SingleBatch` wire value.
    #[debug(skip)]
    candidate_scratch: Vec<u8>,
    /// Ordered suffix starting at the first detached transaction.
    #[debug(skip)]
    group: Vec<SingleBatch>,
    #[debug(skip)]
    sidecars: Option<SidecarSource>,
    hashes: Vec<B256>,
    claims: usize,
    group_bytes: usize,
    #[debug(skip)]
    proving: Option<ChannelProof>,
    /// Index of the first buffered L2 block encoded into the channel.
    block_start: usize,
    /// Number of buffered L2 blocks encoded into the channel.
    blocks_added: usize,
    /// Estimated DA bytes represented by the accepted L2 blocks.
    da_backlog_bytes: u64,
    /// L1 block observed when the channel opened.
    opened_l1_block: u64,
    /// Absolute L1 deadline for closure, then partial-tail release.
    deadline_l1_block: u64,
    /// Next frame number assigned by DA egress.
    next_frame_number: usize,
    /// Whether the terminal frame still needs to be emitted.
    terminal_pending: bool,
    /// Earliest L1 inclusion block among confirmed artifacts.
    first_confirmed_l1_block: Option<u64>,
    /// Latest L1 inclusion block among confirmed artifacts.
    last_confirmed_l1_block: Option<u64>,
}

impl Channel {
    /// Max frames per channel. Derivation cannot reassemble frame number `u16::MAX`.
    pub const MAX_FRAMES: usize = u16::MAX as usize;

    /// Creates an empty writable channel at the tail of the FIFO.
    ///
    /// # Errors
    ///
    /// Returns [`EncoderConfigError`] when `config` violates an encoder limit.
    pub fn new(
        id: ChannelId,
        rollup_config: Arc<RollupConfig>,
        config: &EncoderConfig,
        block_start: usize,
        opened_l1_block: u64,
    ) -> Result<Self, EncoderConfigError> {
        config.validate()?;

        let duration_blocks = config.max_channel_duration.saturating_sub(config.sub_safety_margin);
        Ok(Self {
            id,
            rollup_config,
            compressor: Some(CompressionStream::new(
                config.brotli_level,
                config.compressed_size_target.and_then(Self::flush_interval),
            )),
            output: VecDeque::new(),
            available_output: 0,
            compressed_bytes: 0,
            max_frame_size: config.max_frame_size,
            compressed_size_target: config.compressed_size_target,
            input_bytes: 0,
            candidate_scratch: Vec::new(),
            group: Vec::new(),
            claims: 0,
            hashes: Vec::new(),
            sidecars: None,
            group_bytes: 0,
            proving: None,
            block_start,
            blocks_added: 0,
            da_backlog_bytes: 0,
            opened_l1_block,
            deadline_l1_block: opened_l1_block.saturating_add(duration_blocks),
            next_frame_number: 0,
            terminal_pending: false,
            first_confirmed_l1_block: None,
            last_confirmed_l1_block: None,
        })
    }

    /// Input bytes between compression-stream flushes for a soft `target`.
    ///
    /// The target is checked against the bytes the stream has emitted, which cover
    /// all but less than one flush interval of the input. A quarter of the target
    /// keeps that lag, and so the overshoot, small relative to the target, at a
    /// constant few flushes per channel whatever the target. Without a target, or
    /// with a zero one, the stream never flushes.
    pub const fn flush_interval(target: usize) -> Option<NonZeroUsize> {
        NonZeroUsize::new(target.div_ceil(4))
    }

    /// Returns the channel identifier.
    pub const fn id(&self) -> ChannelId {
        self.id
    }

    /// Returns whether the channel still accepts batches.
    pub const fn is_open(&self) -> bool {
        self.compressor.is_some()
    }

    /// Returns whether no batch has been accepted.
    pub const fn is_empty(&self) -> bool {
        self.blocks_added == 0
    }

    /// Returns the number of accepted uncompressed RLP bytes.
    pub const fn input_bytes(&self) -> u64 {
        self.input_bytes
    }

    /// Returns the total compressed stream bytes emitted so far.
    pub const fn compressed_bytes(&self) -> u64 {
        self.compressed_bytes
    }

    /// Returns compressed bytes not yet assigned to a DA artifact.
    pub const fn available_output(&self) -> usize {
        self.available_output
    }

    /// Returns the maximum data bytes carried by one frame.
    pub const fn max_frame_data(&self) -> usize {
        self.max_frame_size - Frame::ENCODED_OVERHEAD
    }

    /// Returns the L1 block observed when the channel opened.
    pub const fn opened_l1_block(&self) -> u64 {
        self.opened_l1_block
    }

    /// Whether `l1_head` has reached the channel deadline.
    pub const fn deadline_due(&self, l1_head: u64) -> bool {
        l1_head >= self.deadline_l1_block
    }

    /// Make a closed partial tail eligible at `l1_head` without postponing the deadline.
    pub fn release_at(&mut self, l1_head: u64) {
        self.deadline_l1_block = self.deadline_l1_block.min(l1_head);
    }

    /// Returns the accepted buffered block range.
    pub const fn block_range(&self) -> std::ops::Range<usize> {
        self.block_start..self.block_start + self.blocks_added
    }

    /// Returns the number of accepted L2 blocks.
    pub const fn blocks_added(&self) -> usize {
        self.blocks_added
    }

    /// Returns the estimated DA backlog represented by accepted blocks.
    pub const fn da_backlog_bytes(&self) -> u64 {
        self.da_backlog_bytes
    }

    /// Returns whether the terminal frame has been emitted.
    pub const fn framing_complete(&self) -> bool {
        self.compressor.is_none() && !self.terminal_pending
    }

    /// Returns whether a terminal frame remains after the available output.
    pub const fn terminal_pending(&self) -> bool {
        self.terminal_pending
    }

    /// Returns the number of frames assigned so far.
    pub const fn frame_count(&self) -> usize {
        self.next_frame_number
    }

    /// Use the sequencer RPC (or an injected test source) for detached signatures.
    pub fn set_sidecar_source(&mut self, source: SidecarSource) {
        self.sidecars = Some(source);
    }

    /// Append `batch` if hard limits hold; otherwise reject without mutating the stream.
    pub fn add_batch(
        &mut self,
        batch: &SingleBatch,
        block_hash: impl FnOnce() -> B256,
        da_backlog_bytes: u64,
    ) -> Result<ChannelAddOutcome, ChannelError> {
        let max_channel_bytes = self.rollup_config.max_rlp_bytes_per_channel(batch.timestamp);
        let max_frame_data = self.max_frame_data();
        let Some(compressor) = self.compressor.as_mut() else {
            return Err(ChannelError::Closed);
        };

        // Reserve the largest possible proof once, without committing any suffix bytes.
        let claims = {
            if self.proving.is_some() {
                return Err(ChannelError::Closed);
            }
            let txs = PqBatch::transactions(batch, &self.rollup_config)
                .map_err(|_| ChannelError::PqAggregate)?;
            let count = PqBatch::count(&txs);
            if self.claims + count > PqAuth::MAX || self.group.len() == PqBatch::MAX_BLOCKS {
                return Ok(ChannelAddOutcome::Rejected(ChannelLimit::Aggregate));
            }
            self.claims + count
        };
        let header = batch.rlp_header();
        let wire_len = header.length() + header.payload_length;
        let next_input_bytes = self.input_bytes.saturating_add(wire_len as u64);
        let next_input_bytes = if claims > 0 {
            self.input_bytes.saturating_add(
                (self.group_bytes + header.payload_length - 1 + PqBatch::MAX_OVERHEAD) as u64,
            )
        } else {
            next_input_bytes
        };
        if next_input_bytes > max_channel_bytes {
            return Ok(ChannelAddOutcome::Rejected(ChannelLimit::RlpBytes {
                required: next_input_bytes,
                maximum: max_channel_bytes,
            }));
        }

        // Worst-case compressed size of the finished channel, including this batch.
        let max_compressed_bytes = compressor.max_output_size(next_input_bytes as usize);
        let max_frame_count = max_compressed_bytes.div_ceil(max_frame_data);

        // Blob packing can split output at blob boundaries, so a channel may
        // need more frames than `max_frame_size` packing alone would suggest.
        let blob_payload_capacity = BLOB_MAX_DATA_SIZE - BLOB_DERIVATION_PREFIX_SIZE;
        let max_blob_boundary_frames = max_compressed_bytes
            .div_ceil(blob_payload_capacity - Frame::ENCODED_OVERHEAD)
            .saturating_add(1);
        let max_total_frames = max_frame_count.saturating_add(max_blob_boundary_frames);
        let max_assembled_bytes = max_compressed_bytes
            .saturating_add(max_total_frames.saturating_mul(Frame::OVERHEAD))
            as u64;

        // Reject against projected limits before mutating the stream.
        if max_total_frames > Self::MAX_FRAMES {
            return Ok(ChannelAddOutcome::Rejected(ChannelLimit::FrameCount {
                required: max_total_frames,
                maximum: Self::MAX_FRAMES,
            }));
        }
        if max_assembled_bytes > max_channel_bytes {
            return Ok(ChannelAddOutcome::Rejected(ChannelLimit::AssembledBytes {
                required: max_assembled_bytes,
                maximum: max_channel_bytes,
            }));
        }

        if claims > 0 {
            let target = Self::TARGET_CLAIMS;
            self.group_bytes += header.payload_length - 1;
            self.group.push(batch.clone());
            if self.claims != claims {
                self.hashes.push(block_hash());
            }
            self.claims = claims;
            self.blocks_added += 1;
            self.da_backlog_bytes += da_backlog_bytes;
            return Ok(
                if claims >= target
                    || self.group.len() == PqBatch::MAX_BLOCKS
                    || self
                        .compressed_size_target
                        .is_some_and(|target| compressor.output_size() + self.group_bytes >= target)
                {
                    ChannelAddOutcome::TargetReached
                } else {
                    ChannelAddOutcome::Accepted
                },
            );
        }

        self.candidate_scratch.clear();
        header.encode(&mut self.candidate_scratch);
        self.candidate_scratch.push(BatchType::Single as u8);
        batch.encode(&mut self.candidate_scratch);
        // Commit once. Newly stable bytes go into the FIFO.
        let output = compressor.append(&self.candidate_scratch)?;
        let total_output = compressor.output_size();

        self.push_output(output);
        self.input_bytes = next_input_bytes;
        self.blocks_added += 1;
        self.da_backlog_bytes += da_backlog_bytes;

        if self.compressed_size_target.is_some_and(|target| total_output >= target) {
            Ok(ChannelAddOutcome::TargetReached)
        } else {
            Ok(ChannelAddOutcome::Accepted)
        }
    }

    /// Whether the channel tail is frozen pending a proof.
    pub const fn proving(&self) -> bool {
        self.proving.is_some()
    }

    /// Soft target of detached PQ claims per channel before starting aggregate proving.
    pub const TARGET_CLAIMS: usize = 2048;

    /// Whether the channel is open and still accepting new batches.
    pub const fn is_accepting(&self) -> bool {
        self.compressor.is_some() && self.proving.is_none()
    }

    /// Freeze the suffix and move the witness reads and proving off the driver thread.
    /// The result belongs to this channel only: reset/reorg drops its receiver.
    pub fn start_proof(&mut self, reason: ChannelCloseReason) -> Result<bool, ChannelError> {
        if self.group.is_empty() {
            return Ok(false);
        }
        let batches = std::mem::take(&mut self.group);
        let source = self.sidecars.take();
        let hashes = std::mem::take(&mut self.hashes);
        let count = self.claims;
        let cfg = Arc::clone(&self.rollup_config);
        let (tx, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("pq-channel".into())
            .spawn(move || {
                let result = source.and_then(|fetch| fetch(hashes)).and_then(|records| {
                    let transactions = records.len();
                    if transactions > count {
                        return None;
                    }
                    let mut records =
                        records.into_iter().collect::<std::collections::HashMap<_, _>>();
                    if records.len() != transactions {
                        return None;
                    }
                    let mut out = Vec::new();
                    PqBatch::encode_with(&batches, &cfg, &mut out, |hash| {
                        records.remove(&hash).map(|bytes| bytes.to_vec())
                    })
                    .ok()?;
                    records.is_empty().then_some(out)
                });
                let _ = tx.send(result);
            })
            .map_err(|_| ChannelError::PqAggregate)?;
        self.proving = Some(ChannelProof { reason, started: Instant::now(), result: rx });
        Ok(true)
    }

    /// Commit the authenticated suffix once. Only explicit flush waits for the worker.
    pub fn finish_proof(&mut self, wait: bool) -> Result<Option<ChannelCloseReason>, ChannelError> {
        const TIMEOUT: Duration = Duration::from_secs(180);
        let Some(job) = &self.proving else { return Ok(None) };
        let remaining =
            TIMEOUT.checked_sub(job.started.elapsed()).ok_or(ChannelError::PqAggregate)?;
        let entry = if wait {
            job.result.recv_timeout(remaining).map_err(|_| ChannelError::PqAggregate)?
        } else {
            match job.result.try_recv() {
                Ok(entry) => entry,
                Err(mpsc::TryRecvError::Empty) => return Ok(None),
                Err(mpsc::TryRecvError::Disconnected) => return Err(ChannelError::PqAggregate),
            }
        }
        .ok_or(ChannelError::PqAggregate)?;
        let reason = job.reason;
        let output = self.compressor.as_mut().ok_or(ChannelError::Closed)?.append(&entry)?;
        self.push_output(output);
        self.input_bytes += entry.len() as u64;
        self.proving = None;
        Ok(Some(reason))
    }

    /// Stop accepting batches and finish the compressor.
    pub fn close(&mut self) -> Result<(), ChannelError> {
        self.start_proof(ChannelCloseReason::Flush)?;
        self.finish_proof(true)?;
        let Some(compressor) = self.compressor.take() else {
            return Ok(());
        };

        // Marked before finishing: a failed finish loses the compressed tail, and
        // must not leave a channel reporting complete framing without a terminal frame.
        self.terminal_pending = true;
        self.candidate_scratch = Vec::new();
        self.push_output(compressor.finish()?);

        Ok(())
    }

    /// Cut the next numbered frame from the compressed FIFO.
    pub fn take_frame(&mut self, data_len: usize, is_last: bool) -> Result<Frame, ChannelError> {
        if data_len > self.available_output {
            return Err(ChannelError::OutputUnderflow {
                requested: data_len,
                available: self.available_output,
            });
        }
        if self.next_frame_number >= Self::MAX_FRAMES {
            return Err(ChannelError::TooManyFrames {
                frame_count: self.next_frame_number + 1,
                maximum: Self::MAX_FRAMES,
            });
        }

        // `is_last` is valid only after close, on the exact remaining tail.
        if is_last
            && (self.compressor.is_some()
                || data_len != self.available_output
                || !self.terminal_pending)
        {
            return Err(ChannelError::InvalidTerminalTransition);
        }

        let number = self.next_frame_number as u16;
        let data = self.take_output(data_len);

        self.next_frame_number += 1;
        if is_last {
            self.terminal_pending = false;
        }

        Ok(Frame { id: self.id, number, data, is_last })
    }

    /// Drain `len` bytes from the compressed FIFO.
    fn take_output(&mut self, len: usize) -> Vec<u8> {
        debug_assert!(len <= self.available_output);
        debug_assert_eq!(
            self.available_output,
            self.output.iter().map(|chunk| chunk.len()).sum::<usize>()
        );

        let mut remaining = len;
        let mut output = Vec::with_capacity(len);
        while remaining > 0 {
            let chunk = self.output.pop_front().expect("output length validated before mutation");
            let consumed = remaining.min(chunk.len());
            output.extend_from_slice(&chunk[..consumed]);
            remaining -= consumed;

            if consumed < chunk.len() {
                self.output.push_front(chunk.slice(consumed..));
            }
        }

        self.available_output -= len;
        output
    }

    /// Record L1 inclusion for timeout/replay (min/max over artifacts).
    pub fn record_confirmation(&mut self, l1_block: u64) {
        self.first_confirmed_l1_block =
            Some(self.first_confirmed_l1_block.map_or(l1_block, |first| first.min(l1_block)));
        self.last_confirmed_l1_block =
            Some(self.last_confirmed_l1_block.map_or(l1_block, |last| last.max(l1_block)));
    }

    /// Returns the earliest confirmed artifact inclusion block.
    pub const fn first_confirmed_l1_block(&self) -> Option<u64> {
        self.first_confirmed_l1_block
    }

    /// Returns the latest confirmed artifact inclusion block.
    pub const fn last_confirmed_l1_block(&self) -> Option<u64> {
        self.last_confirmed_l1_block
    }

    /// Shifts `block_start` after the encoder drops a safe prefix of `blocks`.
    pub const fn rebase_after_prune(&mut self, prune_count: usize) {
        let old_end = self.block_start + self.blocks_added;
        self.block_start = self.block_start.saturating_sub(prune_count);
        self.blocks_added = old_end.saturating_sub(prune_count).saturating_sub(self.block_start);
    }

    /// Enqueues newly transferred compressor bytes for later framing.
    fn push_output(&mut self, output: Vec<u8>) {
        if output.is_empty() {
            return;
        }
        self.available_output += output.len();
        self.compressed_bytes += output.len() as u64;
        self.output.push_back(Bytes::from(output));
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::B256;
    use base_common_genesis::UpgradeConfig;
    use base_comp::BrotliLevel;
    use base_protocol::Brotli;
    use rstest::rstest;

    use super::*;

    fn batch(transaction_len: usize) -> SingleBatch {
        let mut state = 1u64;
        let transaction = (0..transaction_len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect::<Vec<_>>();
        SingleBatch {
            parent_hash: B256::ZERO,
            epoch_num: 0,
            epoch_hash: B256::ZERO,
            timestamp: 0,
            transactions: vec![Bytes::from(transaction)],
        }
    }

    /// A block of token-transfer-like transactions totalling about `block_len` bytes:
    /// a few selectors and recipients, mostly-zero amounts, random signatures.
    fn transfer_batch(state: &mut u64, block_len: usize) -> SingleBatch {
        let mut next = || {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        };
        let mut transactions = Vec::new();
        let mut len = 0;
        while len < block_len {
            let mut transaction = Vec::with_capacity(160);
            transaction.extend_from_slice(&(next() % 4).to_be_bytes()[4..]);
            transaction.extend_from_slice(&[(next() % 32) as u8; 20]);
            transaction.extend_from_slice(&[0; 24]);
            transaction.extend_from_slice(&next().to_be_bytes());
            transaction.extend_from_slice(&(next() % 1_000).to_be_bytes());
            transaction.extend_from_slice(&[(next() % 8) as u8; 96]);
            transaction.extend((0..9).flat_map(|_| next().to_be_bytes()));
            len += transaction.len();
            transactions.push(Bytes::from(transaction));
        }
        SingleBatch {
            parent_hash: B256::ZERO,
            epoch_num: 0,
            epoch_hash: B256::ZERO,
            timestamp: 0,
            transactions,
        }
    }

    /// A channel on a rollup config with Holocene, hence Fjord's channel size limit, active.
    fn channel(config: EncoderConfig) -> Channel {
        let rollup_config = RollupConfig {
            upgrades: UpgradeConfig { holocene_time: Some(0), ..UpgradeConfig::default() },
            ..RollupConfig::default()
        };
        Channel::new(ChannelId::default(), Arc::new(rollup_config), &config, 0, 0).unwrap()
    }

    /// A batch within the RLP limit whose worst-case assembled channel would exceed it is
    /// rejected without touching the stream, because derivation drops such a channel.
    #[test]
    fn assembled_size_limit_rejects_without_mutating_stream() {
        let mut channel = channel(EncoderConfig::default());
        let maximum = channel.rollup_config.max_rlp_bytes_per_channel(0);
        channel.input_bytes = maximum - 100_000;

        let ChannelAddOutcome::Rejected(ChannelLimit::AssembledBytes { maximum: limit, .. }) =
            channel.add_batch(&batch(1), Default::default, 1).unwrap()
        else {
            panic!("the batch must be rejected on the assembled size limit");
        };
        assert_eq!(limit, maximum);
        assert_eq!(channel.input_bytes, maximum - 100_000);
        assert_eq!(channel.blocks_added(), 0);
        assert_eq!(channel.compressed_bytes(), 0);
    }

    /// Unflushed, Brotli emits nothing until it holds about a window of input, so these
    /// channels would first see output, and close, at about 1.17 MB. The stream's flush
    /// makes them close right after the batch that reaches the target, for small and
    /// large targets and blocks alike, and the closed channel still decodes to the
    /// accepted batches.
    #[rstest]
    fn soft_target_closes_near_the_target(
        #[values(150_000, 700_000)] target: usize,
        #[values(4_600, 60_000)] block_len: usize,
    ) {
        let mut channel = channel(EncoderConfig {
            compressed_size_target: Some(target),
            ..EncoderConfig::default()
        });

        let mut state = 1u64;
        let mut input = Vec::new();
        let mut last_batch_start;
        loop {
            let batch = transfer_batch(&mut state, block_len);
            let outcome = channel.add_batch(&batch, Default::default, 1).unwrap();
            last_batch_start = input.len();
            batch.rlp_header().encode(&mut input);
            input.push(BatchType::Single as u8);
            batch.encode(&mut input);
            if outcome == ChannelAddOutcome::TargetReached {
                break;
            }
            assert_eq!(outcome, ChannelAddOutcome::Accepted);
        }

        // Before the closing batch, the emitted bytes trail the input by less than one
        // flush interval; the closing batch adds at most its own compressed bytes.
        let lagging_input =
            &input[last_batch_start - Channel::flush_interval(target).unwrap().get()..];
        let max_overshoot = BrotliLevel::DEFAULT.compress_channel(lagging_input).unwrap().len();
        let closed_at = channel.compressed_bytes() as usize;
        assert!(
            (target..=target + max_overshoot).contains(&closed_at),
            "closed at {closed_at} bytes, expected {target}..={}",
            target + max_overshoot
        );

        channel.close().unwrap();
        let frame = channel.take_frame(channel.available_output(), true).unwrap();
        let decoded = Brotli
            .decompress(
                &frame.data[1..],
                channel.rollup_config.max_rlp_bytes_per_channel(0) as usize,
            )
            .unwrap();
        assert_eq!(decoded, input);
    }
}
