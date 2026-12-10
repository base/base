//! Versioned, bounds-checked binary wire protocol for the read-only node export server and
//! standalone archive writer.
//!
//! Reuses [`WireWriter`], [`WireReader`], [`crate::WireError`], and [`BlockCodec`] so full nodes
//! serve finalized blocks and canonical changesets over HTTP/2 without duplicating wire framing or
//! exposing write credentials.

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use bytes::Bytes;

use crate::{
    ArchiveDomain, ArchiveError, BlockCodec, BlockData, LocalAvailability,
    MAX_ASSEMBLED_VALUE_BYTES, WireReader, WireWriter,
};

/// Environment variable holding the optional shared Bearer token authenticating the standalone
/// writer against upstream full-node export servers.
///
/// Read from the environment only (never accepted as a CLI flag).
pub const EXPORT_TOKEN_ENV: &str = "BASE_ARCHIVE_EXPORT_TOKEN";

/// Chain identity, finality, and local availability route on a full node's export server.
pub const ROUTE_EXPORT_STATUS: &str = "/v1/export/status";

/// Single finalized canonical header route on a full node's export server.
pub const ROUTE_EXPORT_HEADER: &str = "/v1/export/header";

/// Consecutive finalized blocks and changesets route on a full node's export server.
pub const ROUTE_EXPORT_BLOCKS: &str = "/v1/export/blocks";

/// Hard protocol cap on consecutive blocks returned by one [`ROUTE_EXPORT_BLOCKS`] call.
pub const MAX_EXPORT_BLOCKS_PER_REQUEST: u64 = 1_024;

/// Default maximum consecutive blocks returned by one [`ROUTE_EXPORT_BLOCKS`] call.
pub const DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST: u64 = 256;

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
    use crate::{WIRE_PROTOCOL_VERSION, test_utils::ChainFixture};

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
}
