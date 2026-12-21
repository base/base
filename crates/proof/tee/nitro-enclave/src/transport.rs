//! Length-prefixed bincode codec over `AsyncRead`/`AsyncWrite`.

use std::{sync::LazyLock, time::Duration};

use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};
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

    /// The peer did not accept a complete frame in time.
    #[error("frame write timed out")]
    WriteTimeout,

    /// The declared frame length exceeds the configured maximum.
    #[error("frame length {len} exceeds maximum {max} bytes")]
    FrameTooLarge {
        /// Frame length advertised by the peer.
        len: u64,
        /// Configured maximum frame length in bytes.
        max: usize,
    },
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

/// Cached default maximum frame size derived from `/proc/meminfo`.
static DEFAULT_MAX_FRAME_BYTES: LazyLock<usize> = LazyLock::new(|| {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|contents| Frame::parse_meminfo_max_frame_bytes(&contents))
            .unwrap_or(Frame::MIN_MAX_FRAME_BYTES)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Frame::MIN_MAX_FRAME_BYTES
    }
});

/// Length-prefixed bincode codec over `AsyncRead`/`AsyncWrite`.
///
/// Wire format: `[8B big-endian length][bincode payload]`
///
/// Writes are throttled to [`MAX_WRITE_SIZE`]-byte segments to avoid
/// triggering a Linux kernel vsock corruption bug.
#[derive(Debug, Clone, Copy)]
pub struct Frame;

impl Frame {
    /// Minimum (and fallback) maximum frame size: 256 `MiB`.
    pub const MIN_MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;

    /// Hard upper bound on maximum frame size: 16 `GiB`.
    pub const MAX_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024 * 1024;

    /// Incremental read chunk size used to avoid committing memory for unread headers.
    const READ_CHUNK_BYTES: usize = 64 * 1024;

    /// Yield cadence in chunks during throttled writes (`32 * 28 KiB = 896 KiB`), giving concurrent
    /// readers in `select!` regular opportunities to observe early rejections before filling the
    /// peer's drain cap.
    const WRITE_YIELD_CHUNKS: usize = 32;

    /// Default maximum frame size: 25% of `/proc/meminfo` `MemTotal`, clamped to
    /// [`Self::MIN_MAX_FRAME_BYTES`]..=[`Self::MAX_MAX_FRAME_BYTES`].
    ///
    /// Falls back to [`Self::MIN_MAX_FRAME_BYTES`] when `/proc/meminfo` is unavailable.
    #[must_use]
    pub fn default_max_frame_bytes() -> usize {
        *DEFAULT_MAX_FRAME_BYTES
    }

    /// Derive the default maximum frame size from `/proc/meminfo` contents.
    #[cfg(any(target_os = "linux", test))]
    #[must_use]
    fn parse_meminfo_max_frame_bytes(meminfo: &str) -> Option<usize> {
        let kb = meminfo.lines().find_map(|line| {
            let rest = line.strip_prefix("MemTotal:")?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })?;
        let total_bytes = kb.saturating_mul(1024);
        let quarter = usize::try_from(total_bytes / 4).unwrap_or(usize::MAX);
        Some(quarter.clamp(Self::MIN_MAX_FRAME_BYTES, Self::MAX_MAX_FRAME_BYTES))
    }

    /// Write a value as a length-prefixed bincode frame.
    pub async fn write<T: serde::Serialize>(
        writer: &mut (impl AsyncWriteExt + Unpin),
        value: &T,
    ) -> TransportResult<()> {
        let payload = bincode::serde::encode_to_vec(value, bincode::config::standard())
            .map_err(|e| TransportError::Codec(e.to_string()))?;

        debug!(payload_bytes = payload.len(), "frame write start");

        writer.write_u64(payload.len() as u64).await?;
        Self::write_throttled(writer, &payload).await?;
        writer.flush().await?;

        debug!(payload_bytes = payload.len(), "frame write complete");
        Ok(())
    }

    /// Read a value from a length-prefixed bincode frame bounded by
    /// [`Self::default_max_frame_bytes`].
    pub async fn read<T: serde::de::DeserializeOwned>(
        reader: &mut (impl AsyncReadExt + Unpin),
    ) -> TransportResult<T> {
        Self::read_with_limit(reader, Self::default_max_frame_bytes()).await
    }

    /// Read a value from a length-prefixed bincode frame bounded by `max_bytes`.
    pub async fn read_with_limit<T: serde::de::DeserializeOwned>(
        reader: &mut (impl AsyncReadExt + Unpin),
        max_bytes: usize,
    ) -> TransportResult<T> {
        let len = Self::read_len(reader, max_bytes).await?;
        Self::read_payload(reader, len, None).await
    }

    /// Read and validate the 8-byte big-endian frame length prefix against `max_bytes`.
    pub async fn read_len(
        reader: &mut (impl AsyncReadExt + Unpin),
        max_bytes: usize,
    ) -> TransportResult<usize> {
        let raw_len = reader.read_u64().await?;
        if raw_len > max_bytes as u64 {
            return Err(TransportError::FrameTooLarge { len: raw_len, max: max_bytes });
        }
        Ok(raw_len as usize)
    }

    /// Read and bincode-decode a `len`-byte payload incrementally.
    ///
    /// Waits for the first payload byte before committing any heap allocation so stalled header-only
    /// peers hold zero payload memory. When `idle_timeout` is `Some`, each read call must make
    /// forward progress within that duration or return [`TransportError::Timeout`].
    pub async fn read_payload<T: serde::de::DeserializeOwned>(
        reader: &mut (impl AsyncReadExt + Unpin),
        len: usize,
        idle_timeout: Option<Duration>,
    ) -> TransportResult<T> {
        debug!(payload_bytes = len, "frame read start");

        let mut payload = Vec::new();
        if len > 0 {
            let mut first = [0u8; 1];
            let n = Self::with_idle_timeout(idle_timeout, reader.read(&mut first)).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading frame payload",
                )
                .into());
            }

            let mut target = Self::READ_CHUNK_BYTES.min(len);
            payload.try_reserve_exact(target).map_err(|e| {
                TransportError::Codec(format!("failed to allocate {target}-byte frame buffer: {e}"))
            })?;
            payload.push(first[0]);

            while payload.len() < len {
                if payload.len() == target {
                    let next_target = target.saturating_mul(2).min(len);
                    if payload.capacity() < next_target {
                        payload.try_reserve_exact(next_target - payload.len()).map_err(|e| {
                            TransportError::Codec(format!(
                                "failed to allocate {next_target}-byte frame buffer: {e}"
                            ))
                        })?;
                    }
                    target = next_target;
                }
                let to_read = (target - payload.len()).min(Self::READ_CHUNK_BYTES);
                let n = Self::with_idle_timeout(
                    idle_timeout,
                    (&mut *reader).take(to_read as u64).read_buf(&mut payload),
                )
                .await?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while reading frame payload",
                    )
                    .into());
                }
            }
        }

        let (value, _) = bincode::serde::decode_from_slice(&payload, bincode::config::standard())
            .map_err(|e| TransportError::Codec(e.to_string()))?;

        debug!(payload_bytes = len, "frame read complete");
        Ok(value)
    }

    async fn with_idle_timeout<F>(idle_timeout: Option<Duration>, fut: F) -> TransportResult<usize>
    where
        F: std::future::Future<Output = std::io::Result<usize>>,
    {
        match idle_timeout {
            Some(limit) => {
                timeout(limit, fut).await.map_err(|_| TransportError::Timeout)?.map_err(Into::into)
            }
            None => Ok(fut.await?),
        }
    }

    async fn write_throttled(
        writer: &mut (impl AsyncWriteExt + Unpin),
        data: &[u8],
    ) -> TransportResult<()> {
        for (index, chunk) in data.chunks(MAX_WRITE_SIZE).enumerate() {
            writer.write_all(chunk).await?;
            if (index + 1) % Self::WRITE_YIELD_CHUNKS == 0 {
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
    async fn oversized_frame_is_rejected_before_allocation() {
        let max_bytes = 64;
        for bad_len in [max_bytes as u64 + 1, u64::MAX] {
            let wire = bad_len.to_be_bytes();
            let err = Frame::read_with_limit::<Vec<u8>>(&mut wire.as_slice(), max_bytes)
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                TransportError::FrameTooLarge { len, max } if len == bad_len && max == max_bytes
            ));
        }
    }

    #[tokio::test]
    async fn incremental_read_handles_edge_sizes_and_short_reads() {
        for size in [0usize, 1, Frame::READ_CHUNK_BYTES, 3 * Frame::READ_CHUNK_BYTES + 7] {
            let value = vec![0x5A_u8; size];
            let mut wire = Vec::new();
            Frame::write(&mut wire, &value).await.unwrap();

            let (mut writer, mut reader) = tokio::io::duplex(257);
            let max_bytes = wire.len();
            let write_task = tokio::spawn(async move { writer.write_all(&wire).await.unwrap() });

            let decoded: Vec<u8> = Frame::read_with_limit(&mut reader, max_bytes).await.unwrap();
            write_task.await.unwrap();
            assert_eq!(decoded, value);
        }
    }

    #[tokio::test]
    async fn stalled_payload_triggers_idle_timeout() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_u64(1024).await.unwrap();
        let len = Frame::read_len(&mut reader, 2048).await.unwrap();
        assert_eq!(len, 1024);

        let err = Frame::read_payload::<Vec<u8>>(&mut reader, len, Some(Duration::from_millis(20)))
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Timeout), "{err:?}");
    }

    #[test]
    fn meminfo_max_frame_bytes_scales_and_clamps() {
        // 40000 MiB prod -> 25% = 10000 MiB (fits under 16 GiB clamp).
        let prod = "MemTotal:       40960000 kB\nMemFree:        10000000 kB\n";
        assert_eq!(Frame::parse_meminfo_max_frame_bytes(prod), Some(10_000 * 1024 * 1024));

        // 128 GiB huge -> 25% = 32 GiB -> clamped to 16 GiB.
        let huge = "MemTotal:      134217728 kB\n";
        assert_eq!(Frame::parse_meminfo_max_frame_bytes(huge), Some(Frame::MAX_MAX_FRAME_BYTES));

        // 8192 MiB dev -> 25% = 2 GiB.
        let dev = "MemTotal:        8388608 kB\n";
        assert_eq!(Frame::parse_meminfo_max_frame_bytes(dev), Some(2 * 1024 * 1024 * 1024));

        // 512 MiB tiny -> 25% = 128 MiB -> clamped to 256 MiB.
        let tiny = "MemTotal:         524288 kB\n";
        assert_eq!(Frame::parse_meminfo_max_frame_bytes(tiny), Some(Frame::MIN_MAX_FRAME_BYTES));

        // Malformed or missing MemTotal -> None.
        assert_eq!(Frame::parse_meminfo_max_frame_bytes("MemFree: 1024 kB\n"), None);
        assert_eq!(Frame::parse_meminfo_max_frame_bytes("MemTotal: invalid kB\n"), None);
    }
}
