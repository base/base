//! Versioned, bounds-checked binary wire protocol for the standalone Exoware archive reader.
//!
//! Every message begins with [`WIRE_PROTOCOL_VERSION`] and encodes lengths explicitly in
//! big-endian order. Decoders check element counts and byte lengths against remaining buffer
//! length and protocol caps before allocating, and reject trailing bytes.

use alloy_primitives::{Address, B256, U256};
use bytes::Bytes;

use crate::{
    AccountInfo, ArchiveDomain, ArchiveError, DEFAULT_MAX_LOG_ALTERNATIVES, LogFilter,
    MAX_ASSEMBLED_VALUE_BYTES, RawBlockRows, RawBlockWithReceiptsRows, RawLogBlockRows,
    StateChangeLookup,
};

/// Wire protocol version byte prefixed to every request and response body.
pub const WIRE_PROTOCOL_VERSION: u8 = 1;

/// HTTP `Content-Type` for all binary archive reader messages.
pub const CONTENT_TYPE_BINARY: &str = "application/octet-stream";

/// Environment variable holding the optional shared Bearer token for standalone reader auth.
///
/// Read from the environment only (never accepted as a CLI flag).
pub const READER_TOKEN_ENV: &str = "BASE_ARCHIVE_READER_TOKEN";

/// Environment-variable loader and validator for optional archive Bearer tokens.
#[derive(Debug, Clone, Copy)]
pub struct BearerToken;

impl BearerToken {
    /// Reads an optional Bearer token from `var_name`, rejecting an explicitly empty or non-UTF-8
    /// value so a misconfigured secret never silently disables authentication.
    pub fn read_env(var_name: &str) -> Result<Option<String>, ArchiveError> {
        match std::env::var(var_name) {
            Ok(token) => Self::parse_env(var_name, Some(token)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(ArchiveError::InvalidConfig {
                reason: format!("{var_name} must be valid UTF-8"),
            }),
        }
    }

    /// Validates an optional raw environment token string for `var_name`.
    pub fn parse_env(var_name: &str, raw: Option<String>) -> Result<Option<String>, ArchiveError> {
        match raw {
            None => Ok(None),
            Some(token) if token.is_empty() => {
                Err(ArchiveError::InvalidConfig { reason: format!("{var_name} is set but empty") })
            }
            Some(token) => Ok(Some(token)),
        }
    }
}

/// Liveness probe route (exempt from Bearer auth so health probes need no secrets).
pub const ROUTE_HEALTH: &str = "/v1/health";

/// Archive config (`0x00`) handshake route.
pub const ROUTE_CONFIG: &str = "/v1/config";

/// Single block (`RawBlockRows`) route.
pub const ROUTE_BLOCK: &str = "/v1/block";

/// Consecutive block headers, bodies, and receipts route (`eth_feeHistory`).
pub const ROUTE_BLOCKS_WITH_RECEIPTS: &str = "/v1/blocks-with-receipts";

/// Transaction-by-hash locator + full block route.
pub const ROUTE_TX_BY_HASH: &str = "/v1/tx-by-hash";

/// Transaction-by-hash locator + header/body route (no receipts/senders I/O).
pub const ROUTE_TX_LOCATION: &str = "/v1/tx-location";

/// Indexed and wildcard log query route.
pub const ROUTE_LOGS: &str = "/v1/logs";

/// Open pinned historical state execution session + changeset window prefetch route.
pub const ROUTE_STATE_OPEN: &str = "/v1/state/open";

/// Point and batched state change lookup route (`Changed` vs `UnchangedAt`).
pub const ROUTE_STATE_RESOLVE: &str = "/v1/state/resolve";

/// Retention prune-race check route on execution session conclusion.
pub const ROUTE_STATE_CONCLUDE: &str = "/v1/state/conclude";

/// Maximum accepted HTTP request body size on the standalone server (`1 MiB`).
pub const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

/// Default client-side cap on any single HTTP response body (`64 MiB`).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Client-side cap on non-2xx error response bodies (`64 KiB`).
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Maximum UTF-8 bytes accepted for a wire error diagnostic string.
pub const MAX_ERROR_REASON_BYTES: usize = 1_024;

/// Maximum consecutive blocks accepted in one [`BlockRangeRequest`].
pub const MAX_BLOCKS_WITH_RECEIPTS: u64 = 1_024;

/// Maximum state keys accepted in one [`ResolveStateRequest`] batch.
pub const MAX_STATE_BATCH_KEYS: usize = 128;

/// Maximum changeset prefetch window bytes accepted by the standalone server (`16 MiB`).
pub const MAX_PREFETCH_WINDOW_BYTES: usize = 16 * 1024 * 1024;

/// Maximum changeset prefetch window blocks accepted by the standalone server.
pub const MAX_PREFETCH_WINDOW_BLOCKS: u64 = 64;

/// Maximum block span accepted for one wildcard log scan on the standalone server.
pub const MAX_WILDCARD_LOG_BLOCKS: u64 = 100_000;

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

    /// Appends a boolean (`0` or `1`).
    pub fn write_bool(&mut self, value: bool) {
        self.buf.push(u8::from(value));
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

    /// Appends a 20-byte address.
    pub fn write_address(&mut self, value: Address) {
        self.buf.extend_from_slice(value.as_slice());
    }

    /// Appends a 32-byte hash.
    pub fn write_b256(&mut self, value: B256) {
        self.buf.extend_from_slice(value.as_slice());
    }

    /// Appends a big-endian 32-byte `U256`.
    pub fn write_u256(&mut self, value: U256) {
        self.buf.extend_from_slice(&value.to_be_bytes::<32>());
    }

    /// Appends a `u32`-length-prefixed byte slice.
    pub fn write_bytes(&mut self, value: &[u8]) {
        let len = u32::try_from(value.len()).expect("wire byte slice fits in u32");
        self.write_u32(len);
        self.buf.extend_from_slice(value);
    }

    /// Appends an optional byte slice (`0` or `1 ‖ bytes`).
    pub fn write_opt_bytes(&mut self, value: Option<&[u8]>) {
        match value {
            Some(bytes) => {
                self.write_u8(1);
                self.write_bytes(bytes);
            }
            None => self.write_u8(0),
        }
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

    /// Reads a canonical boolean (`0` or `1`).
    pub fn read_bool(&mut self) -> Result<bool, ArchiveError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(self.err("invalid boolean tag")),
        }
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

    /// Reads a 20-byte address.
    pub fn read_address(&mut self) -> Result<Address, ArchiveError> {
        Ok(Address::from_slice(self.read_slice(20)?))
    }

    /// Reads a 32-byte hash.
    pub fn read_b256(&mut self) -> Result<B256, ArchiveError> {
        Ok(B256::from_slice(self.read_slice(32)?))
    }

    /// Reads a big-endian 32-byte `U256`.
    pub fn read_u256(&mut self) -> Result<U256, ArchiveError> {
        Ok(U256::from_be_slice(self.read_slice(32)?))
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

    /// Reads an optional byte slice capped at `max_len`.
    pub fn read_opt_bytes(&mut self, max_len: usize) -> Result<Option<Bytes>, ArchiveError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_bytes(max_len)?)),
            _ => Err(self.err("invalid option tag")),
        }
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

/// Request for [`ROUTE_BLOCK`].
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

/// Response for [`ROUTE_BLOCK`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockResponse {
    /// Raw canonical block rows for local verification.
    pub block: RawBlockRows,
}

impl BlockResponse {
    /// Writes `block` into `w`.
    pub fn write_raw_block(w: &mut WireWriter, block: &RawBlockRows) {
        w.write_bytes(&block.header);
        w.write_bytes(&block.body);
        w.write_bytes(&block.receipts);
        w.write_bytes(&block.senders);
        w.write_opt_bytes(block.regolith_account_changes.as_deref());
    }

    /// Reads a [`RawBlockRows`] from `r`.
    pub fn read_raw_block(r: &mut WireReader<'_>) -> Result<RawBlockRows, ArchiveError> {
        let cap = MAX_ASSEMBLED_VALUE_BYTES;
        let header = r.read_bytes(cap)?;
        let body = r.read_bytes(cap)?;
        let receipts = r.read_bytes(cap)?;
        let senders = r.read_bytes(cap)?;
        let regolith_account_changes = r.read_opt_bytes(cap)?;
        Ok(RawBlockRows { header, body, receipts, senders, regolith_account_changes })
    }

    /// Encodes this response.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        Self::write_raw_block(&mut w, &self.block);
        w.finish()
    }

    /// Decodes a response.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Body)?;
        let block = Self::read_raw_block(&mut r)?;
        r.finish()?;
        Ok(Self { block })
    }
}

/// Request for [`ROUTE_BLOCKS_WITH_RECEIPTS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRangeRequest {
    /// First block (inclusive).
    pub from: u64,
    /// Last block (inclusive).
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

/// Response for [`ROUTE_BLOCKS_WITH_RECEIPTS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlocksWithReceiptsResponse {
    /// Consecutive raw block rows for `from..=to`.
    pub blocks: Vec<RawBlockWithReceiptsRows>,
}

impl BlocksWithReceiptsResponse {
    /// Encodes this response.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        let len = u32::try_from(self.blocks.len()).expect("block range fits in u32");
        w.write_u32(len);
        for block in &self.blocks {
            w.write_u64(block.number);
            w.write_bytes(&block.header);
            w.write_bytes(&block.body);
            w.write_bytes(&block.receipts);
            match &block.regolith_proof {
                Some((senders, changes)) => {
                    w.write_u8(1);
                    w.write_bytes(senders);
                    w.write_bytes(changes);
                }
                None => w.write_u8(0),
            }
        }
        w.finish()
    }

    /// Decodes a response.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Receipts)?;
        let count = r.read_count(MAX_BLOCKS_WITH_RECEIPTS as usize, 8 + 12 + 1)?;
        let cap = MAX_ASSEMBLED_VALUE_BYTES;
        let mut blocks = Vec::with_capacity(count);
        for _ in 0..count {
            let number = r.read_u64()?;
            let header = r.read_bytes(cap)?;
            let body = r.read_bytes(cap)?;
            let receipts = r.read_bytes(cap)?;
            let regolith_proof = match r.read_u8()? {
                0 => None,
                1 => Some((r.read_bytes(cap)?, r.read_bytes(cap)?)),
                _ => return Err(r.err("invalid regolith proof tag")),
            };
            blocks.push(RawBlockWithReceiptsRows {
                number,
                header,
                body,
                receipts,
                regolith_proof,
            });
        }
        r.finish()?;
        Ok(Self { blocks })
    }
}

/// Request for [`ROUTE_TX_BY_HASH`] and [`ROUTE_TX_LOCATION`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashRequest {
    /// Hash to locate.
    pub hash: B256,
}

impl HashRequest {
    /// Encodes this request.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::with_capacity(32);
        w.write_b256(self.hash);
        w.finish()
    }

    /// Decodes a request.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::TxHash)?;
        let hash = r.read_b256()?;
        r.finish()?;
        Ok(Self { hash })
    }
}

/// Response for [`ROUTE_TX_BY_HASH`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxByHashResponse {
    /// The transaction hash was not found in the archive.
    Miss,
    /// The transaction hash resolved to `(number, index)` inside `block`.
    Found {
        /// Block number containing the transaction.
        number: u64,
        /// Transaction index within the block.
        index: u32,
        /// Raw canonical rows of the containing block.
        block: RawBlockRows,
    },
}

impl TxByHashResponse {
    /// Encodes this response.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        match self {
            Self::Miss => w.write_u8(0),
            Self::Found { number, index, block } => {
                w.write_u8(1);
                w.write_u64(*number);
                w.write_u32(*index);
                BlockResponse::write_raw_block(&mut w, block);
            }
        }
        w.finish()
    }

    /// Decodes a response.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::TxHash)?;
        let resp = match r.read_u8()? {
            0 => Self::Miss,
            1 => {
                let number = r.read_u64()?;
                let index = r.read_u32()?;
                let block = BlockResponse::read_raw_block(&mut r)?;
                Self::Found { number, index, block }
            }
            _ => return Err(r.err("invalid tx-by-hash tag")),
        };
        r.finish()?;
        Ok(resp)
    }
}

/// Response for [`ROUTE_TX_LOCATION`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxLocationResponse {
    /// The transaction hash was not found in the archive.
    Miss,
    /// The transaction hash resolved to `(number, index)` with raw header and body for local
    /// verification.
    Found {
        /// Block number containing the transaction.
        number: u64,
        /// Transaction index within the block.
        index: u32,
        /// Raw RLP header (`0x10`).
        header: Bytes,
        /// Raw canonical body (`0x11`).
        body: Bytes,
    },
}

impl TxLocationResponse {
    /// Encodes this response.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        match self {
            Self::Miss => w.write_u8(0),
            Self::Found { number, index, header, body } => {
                w.write_u8(1);
                w.write_u64(*number);
                w.write_u32(*index);
                w.write_bytes(header);
                w.write_bytes(body);
            }
        }
        w.finish()
    }

    /// Decodes a response.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::TxHash)?;
        let cap = MAX_ASSEMBLED_VALUE_BYTES;
        let resp = match r.read_u8()? {
            0 => Self::Miss,
            1 => Self::Found {
                number: r.read_u64()?,
                index: r.read_u32()?,
                header: r.read_bytes(cap)?,
                body: r.read_bytes(cap)?,
            },
            _ => return Err(r.err("invalid tx-location tag")),
        };
        r.finish()?;
        Ok(resp)
    }
}

/// Request for [`ROUTE_LOGS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsRequest {
    /// Log filter to evaluate.
    pub filter: LogFilter,
    /// Optional maximum matching log count before early stop with [`ArchiveError::TooManyLogs`].
    pub max_logs: Option<u64>,
}

impl LogsRequest {
    /// Encodes this request.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        w.write_u64(self.filter.from);
        w.write_u64(self.filter.to);
        w.write_opt_u64(self.max_logs);
        let addr_len = u32::try_from(self.filter.addresses.len()).expect("addresses fit in u32");
        w.write_u32(addr_len);
        for address in &self.filter.addresses {
            w.write_address(*address);
        }
        for topic_pos in &self.filter.topics {
            let len = u32::try_from(topic_pos.len()).expect("topics fit in u32");
            w.write_u32(len);
            for topic in topic_pos {
                w.write_b256(*topic);
            }
        }
        w.finish()
    }

    /// Decodes a request.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::LogIndex)?;
        let from = r.read_u64()?;
        let to = r.read_u64()?;
        let max_logs = r.read_opt_u64()?;
        // Allow slightly more than the default alternative cap during decode so the handler can
        // return `LimitExceeded` instead of `Decode` when configured with a higher limit.
        let max_list = DEFAULT_MAX_LOG_ALTERNATIVES.saturating_mul(16);
        let addr_count = r.read_count(max_list, 20)?;
        let mut addresses = Vec::with_capacity(addr_count);
        for _ in 0..addr_count {
            addresses.push(r.read_address()?);
        }
        let mut topics: [Vec<B256>; 4] = Default::default();
        for slot in &mut topics {
            let count = r.read_count(max_list, 32)?;
            slot.reserve(count);
            for _ in 0..count {
                slot.push(r.read_b256()?);
            }
        }
        r.finish()?;
        Ok(Self { filter: LogFilter { from, to, addresses, topics }, max_logs })
    }
}

/// Response for [`ROUTE_LOGS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsResponse {
    /// Raw block rows returned for local header/body/receipt verification and log extraction.
    pub blocks: Vec<RawLogBlockRows>,
}

impl LogsResponse {
    /// Encodes this response.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        let len = u32::try_from(self.blocks.len()).expect("log blocks fit in u32");
        w.write_u32(len);
        for block in &self.blocks {
            w.write_u64(block.number);
            w.write_bytes(&block.header);
            w.write_opt_bytes(block.body.as_deref());
            w.write_opt_bytes(block.receipts.as_deref());
        }
        w.finish()
    }

    /// Decodes a response.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::LogIndex)?;
        let count = r.read_count(MAX_WILDCARD_LOG_BLOCKS as usize, 8 + 4 + 2)?;
        let cap = MAX_ASSEMBLED_VALUE_BYTES;
        let mut blocks = Vec::with_capacity(count);
        for _ in 0..count {
            let number = r.read_u64()?;
            let header = r.read_bytes(cap)?;
            let body = r.read_opt_bytes(cap)?;
            let receipts = r.read_opt_bytes(cap)?;
            blocks.push(RawLogBlockRows { number, header, body, receipts });
        }
        r.finish()?;
        Ok(Self { blocks })
    }
}

/// Pinned stateless snapshot handle returned by [`ROUTE_STATE_OPEN`] and echoed back on
/// [`ROUTE_STATE_RESOLVE`] calls within the same execution session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateSnapshot {
    /// Highest published segment pinned by the session.
    pub highest_segment: u64,
    /// Last block of [`Self::highest_segment`].
    pub head_block: u64,
    /// Marker `last_hash` of [`Self::head_block`].
    pub head_hash: B256,
    /// Earliest served segment under retention at session open.
    pub earliest_segment: u64,
    /// Store sequence floor for fixed-floor reads on the server.
    pub store_floor: Option<u64>,
}

impl StateSnapshot {
    /// Encodes into `w`.
    pub fn write(&self, w: &mut WireWriter) {
        w.write_u64(self.highest_segment);
        w.write_u64(self.head_block);
        w.write_b256(self.head_hash);
        w.write_u64(self.earliest_segment);
        w.write_opt_u64(self.store_floor);
    }

    /// Decodes from `r`.
    pub fn read(r: &mut WireReader<'_>) -> Result<Self, ArchiveError> {
        Ok(Self {
            highest_segment: r.read_u64()?,
            head_block: r.read_u64()?,
            head_hash: r.read_b256()?,
            earliest_segment: r.read_u64()?,
            store_floor: r.read_opt_u64()?,
        })
    }
}

/// Request for [`ROUTE_STATE_OPEN`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenStateRequest {
    /// Block whose post-state the execution reads.
    pub number: u64,
    /// Maximum changeset prefetch bytes requested (`0` disables prefetch).
    pub prefetch_bytes: u32,
    /// Maximum blocks after `number` requested in the prefetched changeset window.
    pub prefetch_blocks: u64,
}

impl OpenStateRequest {
    /// Encodes this request.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::with_capacity(20);
        w.write_u64(self.number);
        w.write_u32(self.prefetch_bytes);
        w.write_u64(self.prefetch_blocks);
        w.finish()
    }

    /// Decodes a request.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::StateHistory)?;
        let number = r.read_u64()?;
        let prefetch_bytes = r.read_u32()?;
        let prefetch_blocks = r.read_u64()?;
        r.finish()?;
        Ok(Self { number, prefetch_bytes, prefetch_blocks })
    }
}

/// Response for [`ROUTE_STATE_OPEN`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenStateResponse {
    /// Raw RLP header of the requested base block for local hash verification.
    pub header: Bytes,
    /// Pinned snapshot echoed back on subsequent [`ROUTE_STATE_RESOLVE`] requests.
    pub snapshot: StateSnapshot,
    /// Contiguous canonical account changeset rows for `number + 1..=account_frontier`.
    pub account_rows: Vec<Bytes>,
    /// Contiguous canonical storage changeset rows for `number + 1..=storage_frontier`.
    pub storage_rows: Vec<Bytes>,
}

impl OpenStateResponse {
    /// Encodes this response.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        w.write_bytes(&self.header);
        self.snapshot.write(&mut w);
        let acc_len = u32::try_from(self.account_rows.len()).expect("account rows fit in u32");
        w.write_u32(acc_len);
        for row in &self.account_rows {
            w.write_bytes(row);
        }
        let sto_len = u32::try_from(self.storage_rows.len()).expect("storage rows fit in u32");
        w.write_u32(sto_len);
        for row in &self.storage_rows {
            w.write_bytes(row);
        }
        w.finish()
    }

    /// Decodes a response.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::StateHistory)?;
        let header = r.read_bytes(MAX_ASSEMBLED_VALUE_BYTES)?;
        let snapshot = StateSnapshot::read(&mut r)?;
        let acc_count = r.read_count(MAX_PREFETCH_WINDOW_BLOCKS as usize, 4)?;
        let mut account_rows = Vec::with_capacity(acc_count);
        for _ in 0..acc_count {
            account_rows.push(r.read_bytes(MAX_PREFETCH_WINDOW_BYTES)?);
        }
        let sto_count = r.read_count(MAX_PREFETCH_WINDOW_BLOCKS as usize, 4)?;
        let mut storage_rows = Vec::with_capacity(sto_count);
        for _ in 0..sto_count {
            storage_rows.push(r.read_bytes(MAX_PREFETCH_WINDOW_BYTES)?);
        }
        r.finish()?;
        Ok(Self { header, snapshot, account_rows, storage_rows })
    }
}

/// One account or storage key inside a [`ResolveStateRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StateLookupKey {
    /// Account state of `Address`.
    Account(Address),
    /// Storage slot `(Address, B256)`.
    Storage(Address, B256),
}

/// One resolved account or storage result inside a [`ResolveStateResponse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateLookupValue {
    /// Account resolution (`Changed(Option<AccountInfo>)` or `UnchangedAt`).
    Account(StateChangeLookup<Option<AccountInfo>>),
    /// Storage slot resolution (`Changed(U256)` or `UnchangedAt`).
    Storage(StateChangeLookup<U256>),
}

/// Request for [`ROUTE_STATE_RESOLVE`] (single point read or batched session lookups).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveStateRequest {
    /// Block whose post-state is queried.
    pub base: u64,
    /// Last block already checked in the client's prefetched account changeset window (`>= base`).
    pub account_frontier: u64,
    /// Last block already checked in the client's prefetched storage changeset window (`>= base`).
    pub storage_frontier: u64,
    /// Pinned session snapshot, or `None` for a standalone point lookup (`eth_getBalance`, etc.).
    pub snapshot: Option<StateSnapshot>,
    /// When `snapshot` is `None`, forces `begin_fresh` on the server (used on local-head retry).
    pub fresh: bool,
    /// Keys to resolve in this batch (`1..=MAX_STATE_BATCH_KEYS`).
    pub keys: Vec<StateLookupKey>,
}

impl ResolveStateRequest {
    /// Encodes this request.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        w.write_u64(self.base);
        w.write_u64(self.account_frontier);
        w.write_u64(self.storage_frontier);
        match self.snapshot {
            Some(snapshot) => {
                w.write_u8(1);
                snapshot.write(&mut w);
            }
            None => w.write_u8(0),
        }
        w.write_bool(self.fresh);
        let len = u32::try_from(self.keys.len()).expect("batch keys fit in u32");
        w.write_u32(len);
        for key in &self.keys {
            match *key {
                StateLookupKey::Account(address) => {
                    w.write_u8(0);
                    w.write_address(address);
                }
                StateLookupKey::Storage(address, slot) => {
                    w.write_u8(1);
                    w.write_address(address);
                    w.write_b256(slot);
                }
            }
        }
        w.finish()
    }

    /// Decodes a request.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::StateHistory)?;
        let base = r.read_u64()?;
        let account_frontier = r.read_u64()?;
        let storage_frontier = r.read_u64()?;
        let snapshot = match r.read_u8()? {
            0 => None,
            1 => Some(StateSnapshot::read(&mut r)?),
            _ => return Err(r.err("invalid snapshot tag")),
        };
        let fresh = r.read_bool()?;
        let count = r.read_count(MAX_STATE_BATCH_KEYS, 21)?;
        let mut keys = Vec::with_capacity(count);
        for _ in 0..count {
            match r.read_u8()? {
                0 => keys.push(StateLookupKey::Account(r.read_address()?)),
                1 => keys.push(StateLookupKey::Storage(r.read_address()?, r.read_b256()?)),
                _ => return Err(r.err("invalid state lookup key tag")),
            }
        }
        r.finish()?;
        Ok(Self { base, account_frontier, storage_frontier, snapshot, fresh, keys })
    }
}

/// Response for [`ROUTE_STATE_RESOLVE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveStateResponse {
    /// Values corresponding position-for-position to [`ResolveStateRequest::keys`].
    pub values: Vec<StateLookupValue>,
}

impl ResolveStateResponse {
    /// Encodes this response.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        let len = u32::try_from(self.values.len()).expect("batch values fit in u32");
        w.write_u32(len);
        for value in &self.values {
            match *value {
                StateLookupValue::Account(StateChangeLookup::Changed(None)) => {
                    w.write_u8(0);
                }
                StateLookupValue::Account(StateChangeLookup::Changed(Some(info))) => {
                    w.write_u8(1);
                    w.write_u64(info.nonce);
                    w.write_u256(info.balance);
                    w.write_b256(info.code_hash);
                }
                StateLookupValue::Account(StateChangeLookup::UnchangedAt {
                    head_block,
                    head_hash,
                }) => {
                    w.write_u8(2);
                    w.write_u64(head_block);
                    w.write_b256(head_hash);
                }
                StateLookupValue::Storage(StateChangeLookup::Changed(slot_value)) => {
                    w.write_u8(3);
                    w.write_u256(slot_value);
                }
                StateLookupValue::Storage(StateChangeLookup::UnchangedAt {
                    head_block,
                    head_hash,
                }) => {
                    w.write_u8(4);
                    w.write_u64(head_block);
                    w.write_b256(head_hash);
                }
            }
        }
        w.finish()
    }

    /// Decodes a response.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::StateHistory)?;
        let count = r.read_count(MAX_STATE_BATCH_KEYS, 1)?;
        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            let value = match r.read_u8()? {
                0 => StateLookupValue::Account(StateChangeLookup::Changed(None)),
                1 => StateLookupValue::Account(StateChangeLookup::Changed(Some(AccountInfo {
                    nonce: r.read_u64()?,
                    balance: r.read_u256()?,
                    code_hash: r.read_b256()?,
                }))),
                2 => StateLookupValue::Account(StateChangeLookup::UnchangedAt {
                    head_block: r.read_u64()?,
                    head_hash: r.read_b256()?,
                }),
                3 => StateLookupValue::Storage(StateChangeLookup::Changed(r.read_u256()?)),
                4 => StateLookupValue::Storage(StateChangeLookup::UnchangedAt {
                    head_block: r.read_u64()?,
                    head_hash: r.read_b256()?,
                }),
                _ => return Err(r.err("invalid state lookup value tag")),
            };
            values.push(value);
        }
        r.finish()?;
        Ok(Self { values })
    }
}

/// Request for [`ROUTE_STATE_CONCLUDE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConcludeStateRequest {
    /// Lowest block touched by the execution session.
    pub lowest_block: u64,
    /// Store floor pinned by the execution session.
    pub store_floor: Option<u64>,
}

impl ConcludeStateRequest {
    /// Encodes this request.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::with_capacity(17);
        w.write_u64(self.lowest_block);
        w.write_opt_u64(self.store_floor);
        w.finish()
    }

    /// Decodes a request.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Marker)?;
        let lowest_block = r.read_u64()?;
        let store_floor = r.read_opt_u64()?;
        r.finish()?;
        Ok(Self { lowest_block, store_floor })
    }
}

/// Typed wire error returned on non-200 HTTP responses from the standalone reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// Transient backend/store failure.
    Store {
        /// Redacted error detail.
        reason: String,
    },
    /// Archive config row is not provisioned yet.
    ConfigMissing,
    /// Stored data is corrupt, missing, or failed verification (maps to EIP-4444).
    Unavailable {
        /// Data domain that failed.
        domain: ArchiveDomain,
        /// Failure reason.
        reason: String,
    },
    /// Block is above the archive's highest published segment.
    NotArchived {
        /// Requested block.
        block: u64,
        /// Highest archived block, if any.
        highest: Option<u64>,
    },
    /// Block is below the archive's retention window or pruned mid-read.
    Pruned {
        /// Requested block.
        block: u64,
        /// Earliest served block.
        earliest: u64,
    },
    /// Query exceeded a configured limit.
    LimitExceeded {
        /// Limit description.
        reason: String,
    },
    /// Log query matched more than `max` logs.
    TooManyLogs {
        /// Caller cap.
        max: u64,
        /// First crossing block.
        crossing: u64,
    },
    /// Malformed or invalid request parameters.
    InvalidConfig {
        /// Reason.
        reason: String,
    },
    /// Missing or invalid Bearer token.
    Unauthorized,
    /// Wraps an error that occurred after a transaction hash locator decoded on the server,
    /// preserving `HashLookup::Failed` classification on the remote node.
    HashResolved(Box<Self>),
}

impl WireError {
    /// Converts a server-side [`ArchiveError`] into a wire error.
    pub fn from_archive(err: ArchiveError) -> Self {
        match err {
            ArchiveError::Store { reason, .. } => Self::Store { reason },
            ArchiveError::ConfigMissing => Self::ConfigMissing,
            ArchiveError::Unavailable { domain, reason }
            | ArchiveError::Decode { domain, reason } => Self::Unavailable { domain, reason },
            ArchiveError::NotArchived { block, highest } => Self::NotArchived { block, highest },
            ArchiveError::Pruned { block, earliest } => Self::Pruned { block, earliest },
            ArchiveError::LimitExceeded { reason } => Self::LimitExceeded { reason },
            ArchiveError::TooManyLogs { max, crossing } => {
                Self::TooManyLogs { max: max as u64, crossing }
            }
            ArchiveError::InvalidConfig { reason } => Self::InvalidConfig { reason },
            other => Self::Store { reason: other.to_string() },
        }
    }

    /// Converts a decoded wire error back into `(ArchiveError, hash_resolved)`.
    pub fn into_archive(self) -> (ArchiveError, bool) {
        match self {
            Self::HashResolved(inner) => (inner.into_archive().0, true),
            Self::Store { reason } => (ArchiveError::Store { op: "remote", reason }, false),
            Self::ConfigMissing => (ArchiveError::ConfigMissing, false),
            Self::Unavailable { domain, reason } => {
                (ArchiveError::Unavailable { domain, reason }, false)
            }
            Self::NotArchived { block, highest } => {
                (ArchiveError::NotArchived { block, highest }, false)
            }
            Self::Pruned { block, earliest } => (ArchiveError::Pruned { block, earliest }, false),
            Self::LimitExceeded { reason } => (ArchiveError::LimitExceeded { reason }, false),
            Self::TooManyLogs { max, crossing } => (
                ArchiveError::TooManyLogs {
                    max: usize::try_from(max).unwrap_or(usize::MAX),
                    crossing,
                },
                false,
            ),
            Self::InvalidConfig { reason } => (ArchiveError::InvalidConfig { reason }, false),
            Self::Unauthorized => (
                ArchiveError::Store {
                    op: "auth",
                    reason: "remote archive reader rejected credentials".to_string(),
                },
                false,
            ),
        }
    }

    /// HTTP status code corresponding to this wire error.
    pub fn status_code(&self) -> u16 {
        match self {
            Self::HashResolved(inner) => inner.status_code(),
            Self::Unauthorized => 401,
            Self::LimitExceeded { .. } | Self::InvalidConfig { .. } => 400,
            Self::NotArchived { .. } => 404,
            Self::Pruned { .. } => 410,
            Self::TooManyLogs { .. } => 422,
            Self::ConfigMissing | Self::Store { .. } => 503,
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

    fn write_inner(&self, w: &mut WireWriter) {
        match self {
            Self::Store { reason } => {
                w.write_u8(0);
                w.write_str_capped(reason, MAX_ERROR_REASON_BYTES);
            }
            Self::ConfigMissing => w.write_u8(1),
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
            Self::TooManyLogs { max, crossing } => {
                w.write_u8(6);
                w.write_u64(*max);
                w.write_u64(*crossing);
            }
            Self::InvalidConfig { reason } => {
                w.write_u8(7);
                w.write_str_capped(reason, MAX_ERROR_REASON_BYTES);
            }
            Self::Unauthorized => w.write_u8(8),
            Self::HashResolved(inner) => {
                w.write_u8(9);
                inner.write_inner(w);
            }
        }
    }

    fn read_inner(r: &mut WireReader<'_>, depth: u8) -> Result<Self, ArchiveError> {
        if depth > 2 {
            return Err(r.err("nested wire error exceeds depth limit"));
        }
        match r.read_u8()? {
            0 => Ok(Self::Store { reason: r.read_str(MAX_ERROR_REASON_BYTES)? }),
            1 => Ok(Self::ConfigMissing),
            2 => {
                let tag = r.read_u8()?;
                let domain = Self::domain_from_tag(tag)
                    .ok_or_else(|| r.err("unknown archive domain tag"))?;
                let reason = r.read_str(MAX_ERROR_REASON_BYTES)?;
                Ok(Self::Unavailable { domain, reason })
            }
            3 => Ok(Self::NotArchived { block: r.read_u64()?, highest: r.read_opt_u64()? }),
            4 => Ok(Self::Pruned { block: r.read_u64()?, earliest: r.read_u64()? }),
            5 => Ok(Self::LimitExceeded { reason: r.read_str(MAX_ERROR_REASON_BYTES)? }),
            6 => Ok(Self::TooManyLogs { max: r.read_u64()?, crossing: r.read_u64()? }),
            7 => Ok(Self::InvalidConfig { reason: r.read_str(MAX_ERROR_REASON_BYTES)? }),
            8 => Ok(Self::Unauthorized),
            9 => Ok(Self::HashResolved(Box::new(Self::read_inner(r, depth + 1)?))),
            _ => Err(r.err("unknown wire error tag")),
        }
    }

    /// Encodes this error.
    pub fn encode(&self) -> Bytes {
        let mut w = WireWriter::new();
        self.write_inner(&mut w);
        w.finish()
    }

    /// Decodes a wire error.
    pub fn decode(raw: &[u8]) -> Result<Self, ArchiveError> {
        let mut r = WireReader::new(raw, ArchiveDomain::Config)?;
        let err = Self::read_inner(&mut r, 0)?;
        r.finish()?;
        Ok(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_messages_roundtrip_and_reject_malformed_inputs() {
        let block_req = BlockRequest { number: 42 };
        assert_eq!(BlockRequest::decode(&block_req.encode()).unwrap(), block_req);

        let range_req = BlockRangeRequest { from: 10, to: 20 };
        assert_eq!(BlockRangeRequest::decode(&range_req.encode()).unwrap(), range_req);

        let hash_req = HashRequest { hash: B256::repeat_byte(0xAA) };
        assert_eq!(HashRequest::decode(&hash_req.encode()).unwrap(), hash_req);

        let raw_block = RawBlockRows {
            header: Bytes::from_static(b"hdr"),
            body: Bytes::from_static(b"bdy"),
            receipts: Bytes::from_static(b"rcp"),
            senders: Bytes::from_static(b"snd"),
            regolith_account_changes: Some(Bytes::from_static(b"chg")),
        };
        let block_resp = BlockResponse { block: raw_block.clone() };
        assert_eq!(BlockResponse::decode(&block_resp.encode()).unwrap(), block_resp);

        let tx_found = TxByHashResponse::Found { number: 7, index: 2, block: raw_block };
        assert_eq!(TxByHashResponse::decode(&tx_found.encode()).unwrap(), tx_found);
        assert_eq!(
            TxByHashResponse::decode(&TxByHashResponse::Miss.encode()).unwrap(),
            TxByHashResponse::Miss
        );

        let loc_found = TxLocationResponse::Found {
            number: 7,
            index: 2,
            header: Bytes::from_static(b"h"),
            body: Bytes::from_static(b"b"),
        };
        assert_eq!(TxLocationResponse::decode(&loc_found.encode()).unwrap(), loc_found);

        let logs_req = LogsRequest {
            filter: LogFilter {
                from: 1,
                to: 9,
                addresses: vec![Address::repeat_byte(0x11)],
                topics: [vec![B256::repeat_byte(0x22)], vec![], vec![], vec![]],
            },
            max_logs: Some(500),
        };
        assert_eq!(LogsRequest::decode(&logs_req.encode()).unwrap(), logs_req);

        let logs_resp = LogsResponse {
            blocks: vec![
                RawLogBlockRows {
                    number: 1,
                    header: Bytes::from_static(b"h1"),
                    body: None,
                    receipts: None,
                },
                RawLogBlockRows {
                    number: 2,
                    header: Bytes::from_static(b"h2"),
                    body: Some(Bytes::from_static(b"b2")),
                    receipts: Some(Bytes::from_static(b"r2")),
                },
            ],
        };
        assert_eq!(LogsResponse::decode(&logs_resp.encode()).unwrap(), logs_resp);

        let snapshot = StateSnapshot {
            highest_segment: 3,
            head_block: 31,
            head_hash: B256::repeat_byte(0x55),
            earliest_segment: 1,
            store_floor: Some(99),
        };
        let open_resp = OpenStateResponse {
            header: Bytes::from_static(b"h"),
            snapshot,
            account_rows: vec![Bytes::from_static(b"a")],
            storage_rows: vec![Bytes::from_static(b"s")],
        };
        assert_eq!(OpenStateResponse::decode(&open_resp.encode()).unwrap(), open_resp);

        let resolve_req = ResolveStateRequest {
            base: 5,
            account_frontier: 8,
            storage_frontier: 7,
            snapshot: Some(snapshot),
            fresh: false,
            keys: vec![
                StateLookupKey::Account(Address::repeat_byte(0x01)),
                StateLookupKey::Storage(Address::repeat_byte(0x02), B256::repeat_byte(0x03)),
            ],
        };
        assert_eq!(ResolveStateRequest::decode(&resolve_req.encode()).unwrap(), resolve_req);

        let resolve_resp = ResolveStateResponse {
            values: vec![
                StateLookupValue::Account(StateChangeLookup::Changed(None)),
                StateLookupValue::Account(StateChangeLookup::Changed(Some(AccountInfo {
                    nonce: 3,
                    balance: U256::from(100),
                    code_hash: B256::repeat_byte(0x77),
                }))),
                StateLookupValue::Account(StateChangeLookup::UnchangedAt {
                    head_block: 31,
                    head_hash: B256::repeat_byte(0x55),
                }),
                StateLookupValue::Storage(StateChangeLookup::Changed(U256::from(42))),
                StateLookupValue::Storage(StateChangeLookup::UnchangedAt {
                    head_block: 31,
                    head_hash: B256::repeat_byte(0x55),
                }),
            ],
        };
        assert_eq!(ResolveStateResponse::decode(&resolve_resp.encode()).unwrap(), resolve_resp);

        let conclude_req = ConcludeStateRequest { lowest_block: 5, store_floor: None };
        assert_eq!(ConcludeStateRequest::decode(&conclude_req.encode()).unwrap(), conclude_req);
    }

    #[test]
    fn wire_error_preserves_semantics_and_caps_reason_length() {
        let long_reason = "x".repeat(MAX_ERROR_REASON_BYTES * 3);
        let err = WireError::HashResolved(Box::new(WireError::Unavailable {
            domain: ArchiveDomain::TxHash,
            reason: long_reason,
        }));
        let decoded = WireError::decode(&err.encode()).unwrap();
        assert_eq!(decoded.status_code(), 500);
        let (archive_err, resolved) = decoded.into_archive();
        assert!(resolved);
        match archive_err {
            ArchiveError::Unavailable { domain, reason } => {
                assert_eq!(domain, ArchiveDomain::TxHash);
                assert_eq!(reason.len(), MAX_ERROR_REASON_BYTES);
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let (unauth, resolved) = WireError::Unauthorized.into_archive();
        assert!(!resolved);
        assert!(unauth.is_transient());
        assert_eq!(WireError::Unauthorized.status_code(), 401);
    }

    #[test]
    fn decoder_rejects_forged_lengths_bad_version_and_trailing_bytes() {
        // Forged 1 GiB sequence count in a 5-byte payload must fail before allocating.
        let mut forged = vec![WIRE_PROTOCOL_VERSION];
        forged.extend_from_slice(&0x4000_0000u32.to_be_bytes());
        assert!(BlocksWithReceiptsResponse::decode(&forged).is_err());
        assert!(ResolveStateResponse::decode(&forged).is_err());
        assert!(LogsResponse::decode(&forged).is_err());

        // Wrong protocol version rejected.
        let mut bad_ver = BlockRequest { number: 1 }.encode().to_vec();
        bad_ver[0] = WIRE_PROTOCOL_VERSION + 1;
        assert!(BlockRequest::decode(&bad_ver).is_err());

        // Trailing bytes rejected.
        let mut trailing = BlockRequest { number: 1 }.encode().to_vec();
        trailing.push(0);
        assert!(BlockRequest::decode(&trailing).is_err());
    }
}
