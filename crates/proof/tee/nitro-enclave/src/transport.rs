//! Length-prefixed bincode codec over `AsyncRead`/`AsyncWrite`.

use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::debug;

/// Result type for proof transport operations.
pub type TransportResult<T> = Result<T, TransportError>;

/// Errors that can occur during proof transport operations.
#[derive(Error, Debug)]
pub enum TransportError {
    /// An I/O error occurred on the underlying stream.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Serialization or deserialization of a message failed.
    #[error("codec error: {0}")]
    Codec(String),

    /// The peer did not deliver a complete frame in time.
    #[error("frame read timed out")]
    Timeout,
}

/// Maximum bytes per individual `write()` syscall on vsock.
///
/// Linux kernel commit `6693731487a8` (Aug 2025) changed `virtio_vsock` to
/// allocate nonlinear SKBs (scattered across multiple pages) for packets
/// larger than `PAGE_ALLOC_COSTLY_ORDER` (typically 32 `KiB` on x86). The
/// hypervisor-side virtio handler may not correctly reassemble these
/// multi-descriptor TX packets, causing silent data corruption.
///
/// By capping each `write()` to 28 `KiB` we force the kernel to use simple,
/// linear (single-page) SKB allocations, sidestepping the bug entirely.
///
/// See: <https://github.com/cloud-hypervisor/cloud-hypervisor/issues/7672>
/// 28 `KiB` — comfortably below the ~32384-byte linear SKB threshold
const MAX_WRITE_SIZE: usize = 28 * 1024;

/// Number of [`MAX_WRITE_SIZE`] chunks written before yielding to the Tokio scheduler.
///
/// Yielding every 32 chunks (`896 KiB`) lets a concurrent reader on the same stream observe an
/// early enclave rejection (`Busy` or `InvalidRequest`) before the host uploads a multi-MiB frame.
const YIELD_EVERY_CHUNKS: usize = 32;

/// Length-prefixed bincode codec over `AsyncRead`/`AsyncWrite`.
///
/// Wire format: `[8B big-endian length][bincode payload]`
///
/// Writes are throttled to [`MAX_WRITE_SIZE`]-byte segments to avoid
/// triggering a Linux kernel vsock corruption bug.
#[derive(Debug, Clone, Copy)]
pub struct Frame;

impl Frame {
    /// Encode a value as a bincode frame payload suitable for [`Self::write_encoded`].
    pub fn encode<T: serde::Serialize>(value: &T) -> TransportResult<Vec<u8>> {
        bincode::serde::encode_to_vec(value, bincode::config::standard())
            .map_err(|e| TransportError::Codec(e.to_string()))
    }

    /// Write a pre-encoded bincode payload as a length-prefixed frame.
    pub async fn write_encoded(
        writer: &mut (impl AsyncWriteExt + Unpin),
        payload: &[u8],
    ) -> TransportResult<()> {
        debug!(payload_bytes = payload.len(), "frame write start");

        writer.write_u64(payload.len() as u64).await?;
        Self::write_throttled(writer, payload).await?;
        writer.flush().await?;

        debug!(payload_bytes = payload.len(), "frame write complete");
        Ok(())
    }

    /// Write a value as a length-prefixed bincode frame.
    pub async fn write<T: serde::Serialize>(
        writer: &mut (impl AsyncWriteExt + Unpin),
        value: &T,
    ) -> TransportResult<()> {
        let payload = Self::encode(value)?;
        Self::write_encoded(writer, &payload).await
    }

    /// Read a value from a length-prefixed bincode frame.
    ///
    /// The peer-supplied length can be up to `u64::MAX`. This is safe because
    /// all transport peers are local (enclave ↔ host over vsock) and witness
    /// bundles can legitimately exceed 4 `GiB`.
    pub async fn read<T: serde::de::DeserializeOwned>(
        reader: &mut (impl AsyncReadExt + Unpin),
    ) -> TransportResult<T> {
        let len = usize::try_from(reader.read_u64().await?)
            .map_err(|_| TransportError::Codec("frame length exceeds u64::MAX".into()))?;

        debug!(payload_bytes = len, "frame read start");

        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).await?;

        let (value, _) = bincode::serde::decode_from_slice(&payload, bincode::config::standard())
            .map_err(|e| TransportError::Codec(e.to_string()))?;

        debug!(payload_bytes = len, "frame read complete");
        Ok(value)
    }

    async fn write_throttled(
        writer: &mut (impl AsyncWriteExt + Unpin),
        data: &[u8],
    ) -> TransportResult<()> {
        let chunks = data.chunks(MAX_WRITE_SIZE);
        let total = chunks.len();
        for (index, chunk) in chunks.enumerate() {
            writer.write_all(chunk).await?;
            if index + 1 < total && (index + 1).is_multiple_of(YIELD_EVERY_CHUNKS) {
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };

    use super::*;

    #[tokio::test]
    async fn multi_segment_frame_round_trips_with_u64_length_prefix() {
        let value = vec![0xAB_u8; 3 * MAX_WRITE_SIZE + 7];
        let mut wire = Vec::new();
        Frame::write(&mut wire, &value).await.unwrap();

        let payload_len = wire.len() - 8;
        assert_eq!(wire[..8], (payload_len as u64).to_be_bytes());
        let decoded: Vec<u8> = Frame::read(&mut wire.as_slice()).await.unwrap();
        assert_eq!(decoded, value);
    }

    #[tokio::test]
    async fn frame_write_yields_mid_upload_and_skips_trailing_yield() {
        let exact_boundary = vec![0xAB_u8; YIELD_EVERY_CHUNKS * MAX_WRITE_SIZE - 16];
        let mut wire = Vec::new();
        {
            let mut write = Box::pin(Frame::write(&mut wire, &exact_boundary));
            let first_poll = poll_fn(|cx| Poll::Ready(write.as_mut().poll(cx))).await;
            assert!(
                matches!(first_poll, Poll::Ready(Ok(()))),
                "a frame with exactly {YIELD_EVERY_CHUNKS} chunks must not yield after its final chunk"
            );
        }
        let decoded: Vec<u8> = Frame::read(&mut wire.as_slice()).await.unwrap();
        assert_eq!(decoded, exact_boundary);

        let multi_window = vec![0xCD_u8; YIELD_EVERY_CHUNKS * MAX_WRITE_SIZE];
        let mut wire = Vec::new();
        {
            let mut write = Box::pin(Frame::write(&mut wire, &multi_window));
            let first_poll = poll_fn(|cx| Poll::Ready(write.as_mut().poll(cx))).await;
            assert!(
                first_poll.is_pending(),
                "a frame spanning more than {YIELD_EVERY_CHUNKS} chunks must yield on an always-ready writer"
            );
            write.await.unwrap();
        }
        let decoded: Vec<u8> = Frame::read(&mut wire.as_slice()).await.unwrap();
        assert_eq!(decoded, multi_window);
    }

    #[tokio::test]
    async fn write_encoded_matches_write_wire_format() {
        let value = vec![0xEF_u8; 2 * MAX_WRITE_SIZE + 13];
        let encoded = Frame::encode(&value).unwrap();
        let mut via_write = Vec::new();
        let mut via_encoded = Vec::new();
        Frame::write(&mut via_write, &value).await.unwrap();
        Frame::write_encoded(&mut via_encoded, &encoded).await.unwrap();
        assert_eq!(via_encoded, via_write);
    }
}
