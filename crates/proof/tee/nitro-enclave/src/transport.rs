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

    /// The peer did not deliver or accept a complete frame in time.
    #[error("frame operation timed out")]
    Timeout,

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

/// Length-prefixed bincode codec over `AsyncRead`/`AsyncWrite`.
///
/// Wire format: `[8B big-endian length][bincode payload]`
///
/// Writes are throttled to [`MAX_WRITE_SIZE`]-byte segments to avoid
/// triggering a Linux kernel vsock corruption bug.
#[derive(Debug, Clone, Copy)]
pub struct Frame;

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

impl Frame {
    /// Minimum (and fallback) maximum frame size: 256 `MiB`.
    pub const MIN_MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;

    /// Hard upper bound on maximum frame size and bincode decode size: 8 `GiB`.
    pub const MAX_MAX_FRAME_BYTES: usize = 8 * 1024 * 1024 * 1024;

    /// Default deadline for writing a complete frame to the peer.
    pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

    /// Default maximum frame size: 25% of `/proc/meminfo` `MemTotal`, clamped to
    /// [`Self::MIN_MAX_FRAME_BYTES`]..=[`Self::MAX_MAX_FRAME_BYTES`].
    ///
    /// Falls back to [`Self::MIN_MAX_FRAME_BYTES`] when `/proc/meminfo` is unavailable.
    #[must_use]
    pub fn default_max_frame_bytes() -> usize {
        *DEFAULT_MAX_FRAME_BYTES
    }

    /// Derive the default maximum frame size from `/proc/meminfo` contents.
    #[must_use]
    pub fn parse_meminfo_max_frame_bytes(meminfo: &str) -> Option<usize> {
        let kb = meminfo.lines().find_map(|line| {
            let rest = line.strip_prefix("MemTotal:")?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })?;
        let total_bytes = kb.saturating_mul(1024);
        let quarter = usize::try_from(total_bytes / 4).unwrap_or(usize::MAX);
        Some(quarter.clamp(Self::MIN_MAX_FRAME_BYTES, Self::MAX_MAX_FRAME_BYTES))
    }

    /// Write a value as a length-prefixed bincode frame with [`Self::WRITE_TIMEOUT`].
    pub async fn write<T: serde::Serialize>(
        writer: &mut (impl AsyncWriteExt + Unpin),
        value: &T,
    ) -> TransportResult<()> {
        Self::write_with_timeout(writer, value, Self::WRITE_TIMEOUT).await
    }

    /// Write a value as a length-prefixed bincode frame with an explicit timeout.
    pub async fn write_with_timeout<T: serde::Serialize>(
        writer: &mut (impl AsyncWriteExt + Unpin),
        value: &T,
        write_timeout: Duration,
    ) -> TransportResult<()> {
        let payload = bincode::serde::encode_to_vec(value, bincode::config::standard())
            .map_err(|e| TransportError::Codec(e.to_string()))?;

        debug!(payload_bytes = payload.len(), "frame write start");

        timeout(write_timeout, async {
            writer.write_u64(payload.len() as u64).await?;
            Self::write_throttled(writer, &payload).await?;
            writer.flush().await?;
            Ok::<(), TransportError>(())
        })
        .await
        .map_err(|_| TransportError::Timeout)??;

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
        let raw_len = reader.read_u64().await?;
        if raw_len > max_bytes as u64 {
            return Err(TransportError::FrameTooLarge { len: raw_len, max: max_bytes });
        }
        let len = usize::try_from(raw_len)
            .map_err(|_| TransportError::FrameTooLarge { len: raw_len, max: max_bytes })?;

        debug!(payload_bytes = len, "frame read start");

        let mut payload = Vec::new();
        payload.try_reserve_exact(len).map_err(|e| {
            TransportError::Codec(format!("failed to allocate {len}-byte frame buffer: {e}"))
        })?;
        payload.resize(len, 0);
        reader.read_exact(&mut payload).await?;

        let config = bincode::config::standard().with_limit::<{ Self::MAX_MAX_FRAME_BYTES }>();
        let (value, _) = bincode::serde::decode_from_slice(&payload, config)
            .map_err(|e| TransportError::Codec(e.to_string()))?;

        debug!(payload_bytes = len, "frame read complete");
        Ok(value)
    }

    async fn write_throttled(
        writer: &mut (impl AsyncWriteExt + Unpin),
        data: &[u8],
    ) -> TransportResult<()> {
        for chunk in data.chunks(MAX_WRITE_SIZE) {
            writer.write_all(chunk).await?;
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
    async fn try_reserve_rejects_unallocatable_frame_length() {
        let wire = (usize::MAX as u64).to_be_bytes();
        let err =
            Frame::read_with_limit::<Vec<u8>>(&mut wire.as_slice(), usize::MAX).await.unwrap_err();
        assert!(matches!(err, TransportError::Codec(_)));
    }

    #[tokio::test]
    async fn bincode_limit_rejects_oversized_container_claim() {
        // Craft a tiny valid-length frame whose bincode payload claims a Vec<u8> larger than
        // MAX_MAX_FRAME_BYTES (encoded as a u64 varint: 0xFD/0xFE/0xFF marker + value).
        let huge_len = (Frame::MAX_MAX_FRAME_BYTES as u64) + 1;
        let mut payload = vec![253u8]; // bincode v2 u64 varint marker
        payload.extend_from_slice(&huge_len.to_le_bytes());
        let mut wire = Vec::new();
        wire.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        wire.extend_from_slice(&payload);

        let err = Frame::read_with_limit::<Vec<u8>>(&mut wire.as_slice(), 1024).await.unwrap_err();
        assert!(matches!(err, TransportError::Codec(_)));
    }

    #[tokio::test]
    async fn write_times_out_when_peer_stalls() {
        let (mut writer, _stalled_reader) = tokio::io::duplex(16);
        let payload = vec![0xCD_u8; 4096];
        let err = Frame::write_with_timeout(&mut writer, &payload, Duration::from_millis(25))
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Timeout));
    }

    #[test]
    fn meminfo_max_frame_bytes_scales_and_clamps() {
        // 40000 MiB prod -> 25% = 10000 MiB -> clamped to 8 GiB.
        let prod = "MemTotal:       40960000 kB\nMemFree:        10000000 kB\n";
        assert_eq!(Frame::parse_meminfo_max_frame_bytes(prod), Some(Frame::MAX_MAX_FRAME_BYTES));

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
