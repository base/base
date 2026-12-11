//! Versioned, bounds-checked binary wire protocol for the read-only node export server and
//! standalone archive writer.
//!
//! Every message begins with [`WIRE_PROTOCOL_VERSION`] and encodes lengths explicitly in
//! big-endian order. Decoders check element counts and byte lengths against remaining buffer
//! length and protocol caps before allocating, and reject trailing bytes.

use std::{fmt, hint::black_box};

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use bytes::Bytes;

use crate::{
    ArchiveDomain, ArchiveError, BlockCodec, BlockData, ExowareStore, LocalAvailability,
    MAX_ASSEMBLED_VALUE_BYTES,
};

/// Wire protocol version byte prefixed to every request and response body.
pub const WIRE_PROTOCOL_VERSION: u8 = 1;

/// HTTP `Content-Type` for all binary archive export messages.
pub const CONTENT_TYPE_BINARY: &str = "application/octet-stream";

/// Environment variable holding the optional shared Bearer token authenticating the standalone
/// writer against upstream full-node export servers.
///
/// Read from the environment only (never accepted as a CLI flag).
pub const EXPORT_TOKEN_ENV: &str = "BASE_ARCHIVE_EXPORT_TOKEN";

/// Secret Bearer token authenticating the standalone writer against full-node export servers.
///
/// Redacts its contents in [`fmt::Debug`] (T7) and compares candidate headers in constant time.
#[derive(Clone)]
pub struct BearerToken(String);

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken(<redacted>)")
    }
}

impl BearerToken {
    /// Creates a non-empty [`BearerToken`], rejecting empty secrets.
    pub fn new(token: impl Into<String>) -> Result<Self, ArchiveError> {
        let token = token.into();
        if token.is_empty() {
            return Err(ArchiveError::InvalidConfig {
                reason: "Bearer token must not be empty".to_string(),
            });
        }
        Ok(Self(token))
    }

    /// Reads an optional Bearer token from `var_name`, rejecting an explicitly empty or non-UTF-8
    /// value so a misconfigured secret never silently disables authentication.
    pub fn read_env(var_name: &str) -> Result<Option<Self>, ArchiveError> {
        match std::env::var(var_name) {
            Ok(token) => Self::parse_env(var_name, Some(token)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(ArchiveError::InvalidConfig {
                reason: format!("{var_name} must be valid UTF-8"),
            }),
        }
    }

    /// Validates an optional raw environment token string for `var_name`.
    pub fn parse_env(var_name: &str, raw: Option<String>) -> Result<Option<Self>, ArchiveError> {
        match raw {
            None => Ok(None),
            Some(token) if token.is_empty() => {
                Err(ArchiveError::InvalidConfig { reason: format!("{var_name} is set but empty") })
            }
            Some(token) => Ok(Some(Self(token))),
        }
    }

    /// Returns the raw secret string for constructing an `Authorization: Bearer` header.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Constant-time verification of a candidate Bearer token value against this secret.
    pub fn verify(&self, provided: &str) -> bool {
        !self.0.is_empty() && Self::constant_time_eq(provided.as_bytes(), self.0.as_bytes())
    }

    /// Constant-time equality over two byte slices (also masking length differences in the loop).
    pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        let max_len = a.len().max(b.len());
        let mut diff = usize::from(a.len() != b.len());
        for idx in 0..max_len {
            let lhs = a.get(idx).copied().unwrap_or(0);
            let rhs = b.get(idx).copied().unwrap_or(0);
            diff |= usize::from(black_box(lhs) ^ black_box(rhs));
        }
        black_box(diff) == 0
    }
}

/// Liveness probe route (exempt from Bearer auth so health probes need no secrets).
pub const ROUTE_HEALTH: &str = "/v1/health";

/// Chain identity, finality, and local availability route on a full node's export server.
pub const ROUTE_EXPORT_STATUS: &str = "/v1/export/status";

/// Single finalized canonical header route on a full node's export server.
pub const ROUTE_EXPORT_HEADER: &str = "/v1/export/header";

/// Consecutive finalized blocks and changesets route on a full node's export server.
pub const ROUTE_EXPORT_BLOCKS: &str = "/v1/export/blocks";

/// Maximum accepted HTTP request body size on the export server (`1 MiB`).
pub const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

/// Default cap on any single HTTP export response body (`64 MiB`).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Client-side cap on non-2xx error response bodies (`64 KiB`).
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Maximum UTF-8 bytes accepted for a wire error diagnostic string.
pub const MAX_ERROR_REASON_BYTES: usize = 1_024;

/// Hard protocol cap on consecutive blocks returned by one [`ROUTE_EXPORT_BLOCKS`] call.
pub const MAX_EXPORT_BLOCKS_PER_REQUEST: u64 = 1_024;

/// Default maximum consecutive blocks returned by one [`ROUTE_EXPORT_BLOCKS`] call.
pub const DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST: u64 = 256;

/// Big-endian binary encoder prefixed with [`WIRE_PROTOCOL_VERSION`].
#[derive(Debug, Clone)]
pub struct WireWriter {
    /// Accumulated encoded bytes.
    pub buf: Vec<u8>,
}

impl Default for WireWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl WireWriter {
    /// Creates an encoder starting with [`WIRE_PROTOCOL_VERSION`].
    pub fn new() -> Self {
        Self { buf: vec![WIRE_PROTOCOL_VERSION] }
    }

    /// Creates an encoder with preallocated `capacity` starting with [`WIRE_PROTOCOL_VERSION`].
    pub fn with_capacity(capacity: usize) -> Self {
        let mut buf = Vec::with_capacity(capacity.saturating_add(1));
        buf.push(WIRE_PROTOCOL_VERSION);
        Self { buf }
    }

    /// Appends a single byte.
    pub fn write_u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    /// Appends a big-endian `u32`.
    pub fn write_u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Appends a big-endian `u64`.
    pub fn write_u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Appends an optional `u64` (`0` or `1 ‖ u64be`).
    pub fn write_opt_u64(&mut self, value: Option<u64>) {
        match value {
            Some(v) => {
                self.write_u8(1);
                self.write_u64(v);
            }
            None => self.write_u8(0),
        }
    }

    /// Appends a 32-byte hash.
    pub fn write_b256(&mut self, value: B256) {
        self.buf.extend_from_slice(value.as_slice());
    }

    /// Appends a `u32`-length-prefixed byte slice.
    pub fn write_bytes(&mut self, value: &[u8]) {
        let len = u32::try_from(value.len()).expect("wire byte slice fits in u32");
        self.write_u32(len);
        self.buf.extend_from_slice(value);
    }

    /// Appends a UTF-8 string truncated cleanly at `max_bytes` on a char boundary.
    pub fn write_str_capped(&mut self, value: &str, max_bytes: usize) {
        let mut end = value.len().min(max_bytes);
        while end > 0 && !value.is_char_boundary(end) {
            end -= 1;
        }
        self.write_bytes(&value.as_bytes()[..end]);
    }

    /// Finalizes into [`Bytes`].
    pub fn finish(self) -> Bytes {
        Bytes::from(self.buf)
    }
}

/// Bounds-checked big-endian binary decoder.
#[derive(Debug)]
pub struct WireReader<'a> {
    /// Unconsumed suffix of the input buffer.
    pub rest: &'a [u8],
    /// Domain attached to decode errors.
    pub domain: ArchiveDomain,
}

impl<'a> WireReader<'a> {
    /// Creates a decoder verifying the leading [`WIRE_PROTOCOL_VERSION`] byte.
    pub fn new(raw: &'a [u8], domain: ArchiveDomain) -> Result<Self, ArchiveError> {
        let mut reader = Self { rest: raw, domain };
        let version = reader.read_u8()?;
        if version != WIRE_PROTOCOL_VERSION {
            return Err(ArchiveError::decode(
                domain,
                format!(
                    "unsupported wire protocol version {version} (expected {WIRE_PROTOCOL_VERSION})"
                ),
            ));
        }
        Ok(reader)
    }

    /// Fails with [`ArchiveError::Decode`] in [`Self::domain`].
    pub fn err(&self, reason: &str) -> ArchiveError {
        ArchiveError::decode(self.domain, reason)
    }

    /// Reads exactly `len` bytes without copying.
    pub fn read_slice(&mut self, len: usize) -> Result<&'a [u8], ArchiveError> {
        if self.rest.len() < len {
            return Err(self.err("unexpected end of wire message"));
        }
        let (head, tail) = self.rest.split_at(len);
        self.rest = tail;
        Ok(head)
    }

    /// Reads one byte.
    pub fn read_u8(&mut self) -> Result<u8, ArchiveError> {
        Ok(self.read_slice(1)?[0])
    }

    /// Reads a big-endian `u32`.
    pub fn read_u32(&mut self) -> Result<u32, ArchiveError> {
        Ok(u32::from_be_bytes(self.read_slice(4)?.try_into().expect("4 bytes")))
    }

    /// Reads a big-endian `u64`.
    pub fn read_u64(&mut self) -> Result<u64, ArchiveError> {
        Ok(u64::from_be_bytes(self.read_slice(8)?.try_into().expect("8 bytes")))
    }

    /// Reads an optional `u64`.
    pub fn read_opt_u64(&mut self) -> Result<Option<u64>, ArchiveError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u64()?)),
            _ => Err(self.err("invalid option tag")),
        }
    }

    /// Reads a 32-byte hash.
    pub fn read_b256(&mut self) -> Result<B256, ArchiveError> {
        Ok(B256::from_slice(self.read_slice(32)?))
    }

    /// Reads a `u32` item count bounded by both `max_count` and the remaining input size
    /// (`count * min_item_bytes <= rest.len()`), preventing pre-allocation OOM on forged counts.
    pub fn read_count(
        &mut self,
        max_count: usize,
        min_item_bytes: usize,
    ) -> Result<usize, ArchiveError> {
        let count = self.read_u32()? as usize;
        if count > max_count {
            return Err(self.err("sequence count exceeds wire limit"));
        }
        let min_total = count
            .checked_mul(min_item_bytes)
            .ok_or_else(|| self.err("sequence length overflow"))?;
        if min_total > self.rest.len() {
            return Err(self.err("sequence count exceeds remaining message bytes"));
        }
        Ok(count)
    }

    /// Reads a `u32`-length-prefixed byte slice capped at `max_len`.
    pub fn read_bytes(&mut self, max_len: usize) -> Result<Bytes, ArchiveError> {
        let len = self.read_u32()? as usize;
        if len > max_len {
            return Err(self.err("byte field exceeds wire limit"));
        }
        Ok(Bytes::copy_from_slice(self.read_slice(len)?))
    }

    /// Reads a UTF-8 string capped at `max_len`.
    pub fn read_str(&mut self, max_len: usize) -> Result<String, ArchiveError> {
        let len = self.read_u32()? as usize;
        if len > max_len {
            return Err(self.err("string field exceeds wire limit"));
        }
        let slice = self.read_slice(len)?;
        std::str::from_utf8(slice).map(str::to_owned).map_err(|_| self.err("invalid utf-8"))
    }

    /// Rejects any trailing bytes at the end of the message.
    pub fn finish(self) -> Result<(), ArchiveError> {
        if !self.rest.is_empty() {
            return Err(self.err("trailing bytes in wire message"));
        }
        Ok(())
    }
}

/// Request for [`ROUTE_EXPORT_HEADER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRequest {
    /// Block number to fetch.
    pub number: u64,
}

impl BlockRequest {
    /// Encodes this request.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::with_capacity(8);
        w.write_u64(self.number);
        w.finish()
    }

    /// Decodes a request.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Header)?;
        let number = r.read_u64()?;
        r.finish()?;
        Ok(Self { number })
    }
}

/// Request for [`ROUTE_EXPORT_BLOCKS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRangeRequest {
    /// First block number (inclusive).
    pub from: u64,
    /// Last block number (inclusive).
    pub to: u64,
}

impl BlockRangeRequest {
    /// Encodes this request.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::with_capacity(16);
        w.write_u64(self.from);
        w.write_u64(self.to);
        w.finish()
    }

    /// Decodes a request.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Header)?;
        let from = r.read_u64()?;
        let to = r.read_u64()?;
        r.finish()?;
        Ok(Self { from, to })
    }
}

/// Structured wire error returned on non-2xx HTTP responses by the export server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// Transient backend/node failure.
    Store {
        /// Redacted error detail.
        reason: String,
    },
    /// Stored data is corrupt, missing, or failed verification.
    Unavailable {
        /// Data domain that failed.
        domain: ArchiveDomain,
        /// Failure reason.
        reason: String,
    },
    /// Requested block is above the upstream node's finalized head.
    NotArchived {
        /// Requested block.
        block: u64,
        /// Highest finalized block, if any.
        highest: Option<u64>,
    },
    /// Requested block is below the upstream node's local retention floor.
    Pruned {
        /// Requested block.
        block: u64,
        /// Earliest locally retained block.
        earliest: u64,
    },
    /// Request or response exceeded a configured limit or assembly budget.
    LimitExceeded {
        /// Limit description.
        reason: String,
    },
    /// Malformed or invalid request parameters.
    InvalidConfig {
        /// Reason.
        reason: String,
    },
    /// Missing or invalid Bearer token.
    Unauthorized,
}

impl WireError {
    /// Converts a server-side [`ArchiveError`] into a wire error, redacting URL userinfo and
    /// suppressing unexpected internal error details so backend paths or credentials never leak
    /// across the wire (T7).
    pub fn from_archive(err: ArchiveError) -> Self {
        match err {
            ArchiveError::Store { reason, .. } => {
                Self::Store { reason: ExowareStore::redact_userinfo(&reason) }
            }
            ArchiveError::Unavailable { domain, reason }
            | ArchiveError::Decode { domain, reason } => {
                Self::Unavailable { domain, reason: ExowareStore::redact_userinfo(&reason) }
            }
            ArchiveError::NotArchived { block, highest } => Self::NotArchived { block, highest },
            ArchiveError::Pruned { block, earliest }
            | ArchiveError::LocalDataPruned { block, earliest, .. } => {
                Self::Pruned { block, earliest }
            }
            ArchiveError::LimitExceeded { reason } => Self::LimitExceeded { reason },
            ArchiveError::InvalidConfig { reason } => {
                Self::InvalidConfig { reason: ExowareStore::redact_userinfo(&reason) }
            }
            _ => Self::Store { reason: "internal archive export error".to_string() },
        }
    }

    /// Converts a decoded wire error back into [`ArchiveError`].
    ///
    /// [`Self::Unauthorized`] maps to a transient [`ArchiveError::Store`] rather than terminal
    /// [`ArchiveError::InvalidConfig`] so a multi-node writer pool can cool down one upstream and
    /// fail over to healthy peers during staggered Bearer token rotation.
    pub fn into_archive(self) -> ArchiveError {
        match self {
            Self::Store { reason } => ArchiveError::Store { op: "export", reason },
            Self::Unavailable { domain, reason } => ArchiveError::Unavailable { domain, reason },
            Self::NotArchived { block, highest } => ArchiveError::NotArchived { block, highest },
            Self::Pruned { block, earliest } => ArchiveError::Pruned { block, earliest },
            Self::LimitExceeded { reason } => ArchiveError::LimitExceeded { reason },
            Self::InvalidConfig { reason } => ArchiveError::InvalidConfig { reason },
            Self::Unauthorized => ArchiveError::Store {
                op: "auth",
                reason: "upstream export server rejected credentials".to_string(),
            },
        }
    }

    /// HTTP status code corresponding to this wire error.
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::Unauthorized => 401,
            Self::LimitExceeded { .. } | Self::InvalidConfig { .. } => 400,
            Self::NotArchived { .. } => 404,
            Self::Pruned { .. } => 410,
            Self::Store { .. } => 503,
            Self::Unavailable { .. } => 500,
        }
    }

    /// Encodes a domain into its canonical wire tag.
    pub const fn domain_tag(domain: ArchiveDomain) -> u8 {
        match domain {
            ArchiveDomain::Config => 0,
            ArchiveDomain::Marker => 1,
            ArchiveDomain::Header => 2,
            ArchiveDomain::Body => 3,
            ArchiveDomain::Receipts => 4,
            ArchiveDomain::Senders => 5,
            ArchiveDomain::AccountChanges => 6,
            ArchiveDomain::StorageChanges => 7,
            ArchiveDomain::BlockHash => 8,
            ArchiveDomain::TxHash => 9,
            ArchiveDomain::StateHistory => 10,
            ArchiveDomain::LogIndex => 11,
        }
    }

    /// Decodes a wire tag into an [`ArchiveDomain`].
    pub const fn domain_from_tag(tag: u8) -> Option<ArchiveDomain> {
        match tag {
            0 => Some(ArchiveDomain::Config),
            1 => Some(ArchiveDomain::Marker),
            2 => Some(ArchiveDomain::Header),
            3 => Some(ArchiveDomain::Body),
            4 => Some(ArchiveDomain::Receipts),
            5 => Some(ArchiveDomain::Senders),
            6 => Some(ArchiveDomain::AccountChanges),
            7 => Some(ArchiveDomain::StorageChanges),
            8 => Some(ArchiveDomain::BlockHash),
            9 => Some(ArchiveDomain::TxHash),
            10 => Some(ArchiveDomain::StateHistory),
            11 => Some(ArchiveDomain::LogIndex),
            _ => None,
        }
    }

    /// Encodes this error.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        match self {
            Self::Store { reason } => {
                w.write_u8(0);
                w.write_str_capped(reason, MAX_ERROR_REASON_BYTES);
            }
            Self::Unavailable { domain, reason } => {
                w.write_u8(2);
                w.write_u8(Self::domain_tag(*domain));
                w.write_str_capped(reason, MAX_ERROR_REASON_BYTES);
            }
            Self::NotArchived { block, highest } => {
                w.write_u8(3);
                w.write_u64(*block);
                w.write_opt_u64(*highest);
            }
            Self::Pruned { block, earliest } => {
                w.write_u8(4);
                w.write_u64(*block);
                w.write_u64(*earliest);
            }
            Self::LimitExceeded { reason } => {
                w.write_u8(5);
                w.write_str_capped(reason, MAX_ERROR_REASON_BYTES);
            }
            Self::InvalidConfig { reason } => {
                w.write_u8(7);
                w.write_str_capped(reason, MAX_ERROR_REASON_BYTES);
            }
            Self::Unauthorized => w.write_u8(8),
        }
        w.finish()
    }

    /// Decodes a wire error.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Config)?;
        let err = match r.read_u8()? {
            0 => Self::Store { reason: r.read_str(MAX_ERROR_REASON_BYTES)? },
            2 => {
                let tag = r.read_u8()?;
                let domain = Self::domain_from_tag(tag)
                    .ok_or_else(|| r.err("unknown archive domain tag"))?;
                let reason = r.read_str(MAX_ERROR_REASON_BYTES)?;
                Self::Unavailable { domain, reason }
            }
            3 => Self::NotArchived { block: r.read_u64()?, highest: r.read_opt_u64()? },
            4 => Self::Pruned { block: r.read_u64()?, earliest: r.read_u64()? },
            5 => Self::LimitExceeded { reason: r.read_str(MAX_ERROR_REASON_BYTES)? },
            7 => Self::InvalidConfig { reason: r.read_str(MAX_ERROR_REASON_BYTES)? },
            8 => Self::Unauthorized,
            _ => return Err(r.err("unknown wire error tag")),
        };
        r.finish()?;
        Ok(err)
    }
}

/// Response for [`ROUTE_EXPORT_STATUS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportStatusResponse {
    /// Chain ID of the upstream full node.
    pub chain_id: u64,
    /// Genesis block hash of the upstream full node.
    pub genesis_hash: B256,
    /// Verified finalized block number and hash, if an exact `LastFinalizedBlock` is known.
    pub finalized: Option<BlockNumHash>,
    /// Earliest locally retained block of each table on the upstream full node.
    pub availability: LocalAvailability,
}

impl ExportStatusResponse {
    /// Encodes this status response.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::with_capacity(130);
        w.write_u64(self.chain_id);
        w.write_b256(self.genesis_hash);
        match self.finalized {
            Some(head) => {
                w.write_u8(1);
                w.write_u64(head.number);
                w.write_b256(head.hash);
            }
            None => w.write_u8(0),
        }
        w.write_u64(self.availability.headers);
        w.write_u64(self.availability.bodies);
        w.write_u64(self.availability.receipts);
        w.write_u64(self.availability.senders);
        w.write_u64(self.availability.account_changes);
        w.write_u64(self.availability.storage_changes);
        w.finish()
    }

    /// Decodes a status response.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Config)?;
        let chain_id = r.read_u64()?;
        let genesis_hash = r.read_b256()?;
        let finalized = match r.read_u8()? {
            0 => None,
            1 => Some(BlockNumHash::new(r.read_u64()?, r.read_b256()?)),
            _ => return Err(r.err("invalid finalized option tag")),
        };
        let availability = LocalAvailability {
            headers: r.read_u64()?,
            bodies: r.read_u64()?,
            receipts: r.read_u64()?,
            senders: r.read_u64()?,
            account_changes: r.read_u64()?,
            storage_changes: r.read_u64()?,
        };
        r.finish()?;
        Ok(Self { chain_id, genesis_hash, finalized, availability })
    }
}

/// Response for [`ROUTE_EXPORT_HEADER`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportHeaderResponse {
    /// Canonical RLP-encoded finalized block header.
    pub header: Bytes,
}

impl ExportHeaderResponse {
    /// Encodes this header response.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::with_capacity(4 + self.header.len());
        w.write_bytes(&self.header);
        w.finish()
    }

    /// Decodes a header response.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Header)?;
        let header = r.read_bytes(MAX_ASSEMBLED_VALUE_BYTES)?;
        r.finish()?;
        Ok(Self { header })
    }
}

/// Canonical block-family payloads for one finalized block transferred over
/// [`ROUTE_EXPORT_BLOCKS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawExportBlock {
    /// Canonical RLP header (`0x10`).
    pub header: Bytes,
    /// Canonical EIP-2718 body and optional withdrawals (`0x11`).
    pub body: Bytes,
    /// Canonical EIP-2718 receipts including Regolith deposit nonces (`0x12`).
    pub receipts: Bytes,
    /// Concatenated 20-byte transaction senders (`0x13`).
    pub senders: Bytes,
    /// Sorted fixed-width account before-values (`0x14`).
    pub account_changes: Bytes,
    /// Sorted fixed-width storage before-values (`0x15`).
    pub storage_changes: Bytes,
}

impl RawExportBlock {
    /// Wire framing overhead per block (six `u32` byte-slice length prefixes).
    pub const FRAME_OVERHEAD: usize = 6 * 4;

    /// Encodes `block` into its canonical wire payloads using [`BlockCodec`].
    pub fn encode_block(block: &BlockData) -> Result<Self, ArchiveError> {
        let number = block.number();
        Ok(Self {
            header: Bytes::from(BlockCodec::encode_header(&block.header)),
            body: Bytes::from(BlockCodec::encode_body(&block.body)),
            receipts: Bytes::from(BlockCodec::encode_receipts(&block.receipts)),
            senders: Bytes::from(BlockCodec::encode_senders(&block.senders)),
            account_changes: Bytes::from(BlockCodec::encode_account_changes(
                number,
                &block.account_changes,
            )?),
            storage_changes: Bytes::from(BlockCodec::encode_storage_changes(
                number,
                &block.storage_changes,
            )?),
        })
    }

    /// Decodes canonical wire payloads back into a [`BlockData`] using [`BlockCodec`].
    pub fn decode_block(&self) -> Result<BlockData, ArchiveError> {
        Ok(BlockData {
            header: BlockCodec::decode_header(&self.header)?,
            body: BlockCodec::decode_body(&self.body)?,
            receipts: BlockCodec::decode_receipts(&self.receipts)?,
            senders: BlockCodec::decode_senders(&self.senders)?,
            account_changes: BlockCodec::decode_account_changes(&self.account_changes)?,
            storage_changes: BlockCodec::decode_storage_changes(&self.storage_changes)?,
        })
    }

    /// Exact encoded byte length of this block inside [`ExportBlocksResponse`].
    pub const fn encoded_len(&self) -> usize {
        Self::FRAME_OVERHEAD
            + self.header.len()
            + self.body.len()
            + self.receipts.len()
            + self.senders.len()
            + self.account_changes.len()
            + self.storage_changes.len()
    }

    /// Appends this block's wire fields to `w`.
    pub fn write(&self, w: &mut WireWriter) {
        w.write_bytes(&self.header);
        w.write_bytes(&self.body);
        w.write_bytes(&self.receipts);
        w.write_bytes(&self.senders);
        w.write_bytes(&self.account_changes);
        w.write_bytes(&self.storage_changes);
    }

    /// Reads one block's wire fields from `r`.
    pub fn read(r: &mut WireReader<'_>) -> Result<Self, ArchiveError> {
        let cap = MAX_ASSEMBLED_VALUE_BYTES;
        Ok(Self {
            header: r.read_bytes(cap)?,
            body: r.read_bytes(cap)?,
            receipts: r.read_bytes(cap)?,
            senders: r.read_bytes(cap)?,
            account_changes: r.read_bytes(cap)?,
            storage_changes: r.read_bytes(cap)?,
        })
    }
}

/// Response for [`ROUTE_EXPORT_BLOCKS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportBlocksResponse {
    /// Upstream node's verified finalized block number and hash when the range was read.
    pub finalized: BlockNumHash,
    /// Consecutive finalized blocks in ascending order.
    pub blocks: Vec<RawExportBlock>,
}

impl ExportBlocksResponse {
    /// Fixed wire framing bytes preceding the first [`RawExportBlock`] (version + finalized
    /// number + finalized hash + `u32` block count).
    pub const HEADER_OVERHEAD: usize = 1 + 8 + 32 + 4;

    /// Begins a [`WireWriter`] initialized with the fixed [`ExportBlocksResponse`] header so
    /// servers can stream each [`RawExportBlock`] directly into one wire buffer without holding
    /// both a `Vec<RawExportBlock>` and a second encoded copy in memory.
    pub fn begin_writer(
        finalized: BlockNumHash,
        block_count: usize,
        capacity: usize,
    ) -> WireWriter {
        let mut w = WireWriter::with_capacity(capacity.max(Self::HEADER_OVERHEAD));
        w.write_u64(finalized.number);
        w.write_b256(finalized.hash);
        let len = u32::try_from(block_count).expect("export blocks fit in u32");
        w.write_u32(len);
        w
    }

    /// Encodes this blocks response.
    pub fn encode(&self) -> Bytes {
        let total: usize = Self::HEADER_OVERHEAD
            + self.blocks.iter().map(RawExportBlock::encoded_len).sum::<usize>();
        let mut w = Self::begin_writer(self.finalized, self.blocks.len(), total);
        for block in &self.blocks {
            block.write(&mut w);
        }
        w.finish()
    }

    /// Decodes a blocks response, validating block count against remaining bytes and protocol caps
    /// before allocating.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Body)?;
        let finalized = BlockNumHash::new(r.read_u64()?, r.read_b256()?);
        let count =
            r.read_count(MAX_EXPORT_BLOCKS_PER_REQUEST as usize, RawExportBlock::FRAME_OVERHEAD)?;
        let mut blocks = Vec::with_capacity(count);
        for _ in 0..count {
            blocks.push(RawExportBlock::read(&mut r)?);
        }
        r.finish()?;
        Ok(Self { finalized, blocks })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::ChainFixture;

    #[test]
    fn wire_requests_and_errors_roundtrip_and_cap_reasons() {
        let block_req = BlockRequest { number: 42 };
        assert_eq!(BlockRequest::decode(&block_req.encode()).unwrap(), block_req);
        let range_req = BlockRangeRequest { from: 10, to: 20 };
        assert_eq!(BlockRangeRequest::decode(&range_req.encode()).unwrap(), range_req);

        let long_reason = "x".repeat(MAX_ERROR_REASON_BYTES * 3);
        let err = WireError::Unavailable { domain: ArchiveDomain::Body, reason: long_reason };
        let decoded = WireError::decode(&err.encode()).unwrap();
        assert_eq!(decoded.status_code(), 500);
        match decoded.into_archive() {
            ArchiveError::Unavailable { domain, reason } => {
                assert_eq!(domain, ArchiveDomain::Body);
                assert_eq!(reason.len(), MAX_ERROR_REASON_BYTES);
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let unauth = WireError::Unauthorized.into_archive();
        assert!(unauth.is_transient());
        assert_eq!(WireError::Unauthorized.status_code(), 401);
        assert_eq!(WireError::LimitExceeded { reason: "cap".to_string() }.status_code(), 400);
        assert_eq!(WireError::Pruned { block: 1, earliest: 2 }.status_code(), 410);
    }

    #[test]
    fn export_wire_messages_roundtrip_across_canyon() {
        let status_none = ExportStatusResponse {
            chain_id: 8453,
            genesis_hash: B256::repeat_byte(0x11),
            finalized: None,
            availability: LocalAvailability {
                headers: 0,
                bodies: 10,
                receipts: 12,
                senders: 20,
                account_changes: 14,
                storage_changes: 16,
            },
        };
        assert_eq!(
            ExportStatusResponse::decode(&status_none.encode()).expect("decode none"),
            status_none
        );

        let status_some = ExportStatusResponse {
            finalized: Some(BlockNumHash::new(999, B256::repeat_byte(0x22))),
            ..status_none
        };
        assert_eq!(
            ExportStatusResponse::decode(&status_some.encode()).expect("decode some"),
            status_some
        );

        let fixture = ChainFixture::standard();
        let raw_header = ExportHeaderResponse {
            header: Bytes::from(BlockCodec::encode_header(&fixture.blocks[5].header)),
        };
        assert_eq!(
            ExportHeaderResponse::decode(&raw_header.encode()).expect("decode header"),
            raw_header
        );

        // Round-trip both Regolith (block 5) and post-Canyon (block 20) blocks.
        let raw_blocks: Vec<RawExportBlock> = [5usize, 20]
            .into_iter()
            .map(|idx| RawExportBlock::encode_block(&fixture.blocks[idx]).expect("encode"))
            .collect();
        let resp = ExportBlocksResponse {
            finalized: BlockNumHash::new(30, fixture.blocks[30].hash()),
            blocks: raw_blocks,
        };
        let encoded = resp.encode();
        let expected_len = ExportBlocksResponse::HEADER_OVERHEAD
            + resp.blocks.iter().map(RawExportBlock::encoded_len).sum::<usize>();
        assert_eq!(encoded.len(), expected_len, "encoded_len matches exact wire length");
        let decoded = ExportBlocksResponse::decode(&encoded).expect("decode blocks");
        assert_eq!(decoded, resp);
        for (raw, idx) in decoded.blocks.iter().zip([5usize, 20]) {
            let mut expected = fixture.blocks[idx].clone();
            expected.account_changes.sort_by_key(|c| c.address);
            expected.storage_changes.sort_by_key(|c| (c.address, c.slot));
            assert_eq!(raw.decode_block().expect("decode block"), expected);
        }
    }

    #[test]
    fn export_decoder_rejects_forged_counts_bad_version_and_trailing_bytes() {
        let mut forged = vec![WIRE_PROTOCOL_VERSION];
        forged.extend_from_slice(&100u64.to_be_bytes());
        forged.extend_from_slice(B256::ZERO.as_slice());
        forged.extend_from_slice(&0x4000_0000u32.to_be_bytes());
        assert!(ExportBlocksResponse::decode(&forged).is_err(), "forged count rejected");

        let mut bad_ver =
            ExportHeaderResponse { header: Bytes::from_static(b"h") }.encode().to_vec();
        bad_ver[0] = WIRE_PROTOCOL_VERSION + 1;
        assert!(ExportHeaderResponse::decode(&bad_ver).is_err(), "bad version rejected");

        let mut trailing =
            ExportHeaderResponse { header: Bytes::from_static(b"h") }.encode().to_vec();
        trailing.push(0);
        assert!(ExportHeaderResponse::decode(&trailing).is_err(), "trailing bytes rejected");

        let mut bad_tag = ExportStatusResponse {
            chain_id: 1,
            genesis_hash: B256::ZERO,
            finalized: None,
            availability: LocalAvailability::default(),
        }
        .encode()
        .to_vec();
        bad_tag[1 + 8 + 32] = 2;
        assert!(ExportStatusResponse::decode(&bad_tag).is_err(), "invalid option tag rejected");
    }

    #[test]
    fn bearer_token_redacts_debug_verifies_constant_time_and_wire_error_redacts_secrets() {
        assert!(BearerToken::new("").is_err());
        assert!(BearerToken::parse_env(EXPORT_TOKEN_ENV, Some(String::new())).is_err());
        let token = BearerToken::new("super-secret-token").expect("non-empty token");
        let debug = format!("{token:?}");
        assert!(!debug.contains("super-secret-token"), "token must be redacted in Debug");
        assert!(debug.contains("<redacted>"));
        assert!(token.verify("super-secret-token"));
        assert!(!token.verify("super-secret-tokeN"));
        assert!(!token.verify("short"));
        assert!(!token.verify(""));

        let leaked = WireError::from_archive(ArchiveError::store(
            "connect",
            "failed https://user:pw@internal.example:8443/v1",
        ));
        assert_eq!(
            leaked,
            WireError::Store {
                reason: "failed https://<redacted>@internal.example:8443/v1".into()
            }
        );
        let internal = WireError::from_archive(ArchiveError::Local {
            reason: "mdbx path /var/lib/secret/db failed".into(),
        });
        assert_eq!(internal, WireError::Store { reason: "internal archive export error".into() });
        let local_pruned = WireError::from_archive(ArchiveError::LocalDataPruned {
            table: "receipts",
            block: 42,
            earliest: 100,
        });
        assert_eq!(local_pruned, WireError::Pruned { block: 42, earliest: 100 });
        assert_eq!(local_pruned.status_code(), 410);
    }
}
