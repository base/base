//! Contains the [`BatchReader`] which is used to iteratively consume batches from raw data.

use alloc::vec::Vec;

use alloy_primitives::Bytes;
use alloy_rlp::Decodable;
use base_common_genesis::RollupConfig;
use miniz_oxide::inflate::{TINFLStatus, decompress_to_vec_zlib_with_limit};

use crate::{Batch, BatchDecodingError, Brotli, BrotliDecompressionError};

/// Error type for decompression failures.
#[derive(Debug, thiserror::Error)]
pub enum DecompressionError {
    /// The data to decompress was empty.
    #[error("the data to decompress was empty")]
    EmptyData,
    /// The compression type is not supported.
    #[error("the compression type {0} is not supported")]
    UnsupportedType(u8),
    /// A brotli decompression error.
    #[error("brotli decompression error: {0}")]
    BrotliError(#[from] BrotliDecompressionError),
    /// A zlib decompression error.
    #[error("zlib decompression error")]
    ZlibError,
}

/// Error type for strict batch reader failures.
#[derive(Debug, thiserror::Error)]
pub enum BatchReaderError {
    /// The channel failed decompression.
    #[error("failed to decompress channel: {0}")]
    Decompression(#[from] DecompressionError),
    /// The decompressed channel failed RLP payload decoding.
    #[error("failed to decode channel RLP payload: {0}")]
    Rlp(#[from] alloy_rlp::Error),
    /// A decompressed channel payload failed batch decoding.
    #[error("failed to decode batch: {0}")]
    Batch(#[from] BatchDecodingError),
}

/// Batch Reader provides a function that iteratively consumes batches from the reader.
/// The `L1Inclusion` block is also provided at creation time.
/// Warning: the batch reader can read every batch-type.
/// The caller of the batch-reader should filter the results.
#[derive(Debug)]
pub struct BatchReader {
    /// The raw data to decode.
    pub data: Option<Vec<u8>>,
    /// Decompressed data.
    pub decompressed: Vec<u8>,
    /// The current cursor in the `decompressed` data.
    pub cursor: usize,
    /// The maximum RLP bytes per channel.
    pub max_rlp_bytes_per_channel: usize,
    /// Whether brotli decompression was used.
    pub brotli_used: bool,
    /// Whether brotli channels are accepted. Must reflect the L1-origin activation state, not
    /// the L2 batch timestamp — those can legitimately lag the activation boundary.
    pub brotli_supported: bool,
}

impl BatchReader {
    /// ZLIB Deflate Compression Method.
    pub const ZLIB_DEFLATE_COMPRESSION_METHOD: u8 = 8;

    /// ZLIB Reserved Compression Info.
    pub const ZLIB_RESERVED_COMPRESSION_METHOD: u8 = 15;

    /// Brotli Compression Channel Version.
    pub const CHANNEL_VERSION_BROTLI: u8 = 1;

    /// Creates a new [`BatchReader`] from the given data, the max decompressed RLP bytes per
    /// channel, and whether brotli channels are accepted (see [`Self::brotli_supported`]).
    pub fn new<T>(data: T, max_rlp_bytes_per_channel: usize, brotli_supported: bool) -> Self
    where
        T: Into<Vec<u8>>,
    {
        Self {
            data: Some(data.into()),
            decompressed: Vec::new(),
            cursor: 0,
            max_rlp_bytes_per_channel,
            brotli_used: false,
            brotli_supported,
        }
    }

    /// Helper method to decompress the data contained in the reader.
    /// No-op if the data has already been decompressed.
    pub fn decompress(&mut self) -> Result<(), DecompressionError> {
        if !self.decompressed.is_empty() {
            return Ok(());
        }
        match self.data.take() {
            None => Err(DecompressionError::EmptyData),
            Some(data) if data.is_empty() => Err(DecompressionError::EmptyData),
            Some(data) => {
                // Peek at the data to determine the compression type.
                let compression_type = data[0];
                if (compression_type & 0x0F) == Self::ZLIB_DEFLATE_COMPRESSION_METHOD
                    || (compression_type & 0x0F) == Self::ZLIB_RESERVED_COMPRESSION_METHOD
                {
                    self.decompress_zlib(data)
                } else if compression_type == Self::CHANNEL_VERSION_BROTLI && self.brotli_supported
                {
                    self.decompress_brotli(data)
                } else {
                    Err(DecompressionError::UnsupportedType(compression_type))
                }
            }
        }
    }

    fn decompress_zlib(&mut self, data: Vec<u8>) -> Result<(), DecompressionError> {
        // Decompress with a limit to prevent zip-bomb attacks.
        // Per spec, if decompressed data exceeds the limit, the output is
        // truncated to max_rlp_bytes_per_channel bytes (not rejected).
        match decompress_to_vec_zlib_with_limit(&data, self.max_rlp_bytes_per_channel) {
            Ok(decompressed) => {
                self.decompressed = decompressed;
            }
            Err(e) if e.status == TINFLStatus::HasMoreOutput || !e.output.is_empty() => {
                // Either: limit reached — truncate per spec and keep partial output.
                // Or: decompression error with partial output — keep it so
                // batches decoded before the error point are accepted.
                self.decompressed = e.output;
            }
            Err(_) => {
                return Err(DecompressionError::ZlibError);
            }
        }
        Ok(())
    }

    fn decompress_brotli(&mut self, data: Vec<u8>) -> Result<(), DecompressionError> {
        self.brotli_used = true;
        // Note: the first byte of the channel data is the Brotli channel version but not part of
        // the compressed data, so it's skipped here but not for zlib.
        self.decompressed = Brotli.decompress(&data[1..], self.max_rlp_bytes_per_channel)?;
        Ok(())
    }

    /// Pulls out the next batch from the reader.
    pub fn next_batch(&mut self, cfg: &RollupConfig) -> Option<Batch> {
        self.next_batch_strict(cfg).ok().flatten()
    }

    /// Pulls out the next batch from the reader, preserving decode failures.
    pub fn next_batch_strict(
        &mut self,
        cfg: &RollupConfig,
    ) -> Result<Option<Batch>, BatchReaderError> {
        // Ensure the data is decompressed.
        self.decompress()?;

        if self.cursor >= self.decompressed.len() {
            return Ok(None);
        }

        // Decompress and RLP decode the batch data, before finally decoding the batch itself.
        let decompressed_reader = &mut self.decompressed.as_slice()[self.cursor..].as_ref();
        let bytes = Bytes::decode(decompressed_reader)?;
        let batch = Batch::decode(&mut bytes.as_ref(), cfg)?;

        // Advance the cursor on the reader.
        self.cursor = self.decompressed.len() - decompressed_reader.len();
        Ok(Some(batch))
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use alloy_consensus::{Signed, TxEip1559, TxEnvelope};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Signature, U256};
    use base_common_genesis::{RollupConfig, UpgradeConfig};
    use miniz_oxide::{
        deflate::{CompressionLevel, compress_to_vec_zlib},
        inflate::decompress_to_vec_zlib,
    };

    use super::*;
    use crate::SingleBatch;

    fn new_compressed_batch_data() -> Bytes {
        let file_contents =
            alloc::string::String::from_utf8_lossy(include_bytes!("../../testdata/batch.hex"));
        let file_contents = &(&*file_contents)[..file_contents.len() - 1];
        let data = alloy_primitives::hex::decode(file_contents).unwrap();
        data.into()
    }

    #[test]
    fn test_batch_reader() {
        let raw = new_compressed_batch_data();
        let decompressed_len = decompress_to_vec_zlib(&raw).unwrap().len();
        let mut reader =
            BatchReader::new(raw, RollupConfig::MAX_RLP_BYTES_PER_CHANNEL_BEDROCK as usize, false);
        reader.next_batch(&RollupConfig::default()).unwrap();
        assert_eq!(reader.cursor, decompressed_len);
    }

    #[test]
    fn test_batch_reader_fjord() {
        let raw = new_compressed_batch_data();
        let decompressed_len = decompress_to_vec_zlib(&raw).unwrap().len();
        let mut reader =
            BatchReader::new(raw, RollupConfig::MAX_RLP_BYTES_PER_CHANNEL_FJORD as usize, true);
        reader
            .next_batch(&RollupConfig {
                upgrades: UpgradeConfig { fjord_time: Some(0), ..Default::default() },
                ..Default::default()
            })
            .unwrap();
        assert_eq!(reader.cursor, decompressed_len);
    }

    #[test]
    fn test_brotli_unsupported_rejected_at_decompress() {
        let raw = vec![BatchReader::CHANNEL_VERSION_BROTLI, 0xff, 0xff, 0xff];
        let mut reader =
            BatchReader::new(raw, RollupConfig::MAX_RLP_BYTES_PER_CHANNEL_BEDROCK as usize, false);
        match reader.decompress() {
            Err(DecompressionError::UnsupportedType(byte)) => {
                assert_eq!(byte, BatchReader::CHANNEL_VERSION_BROTLI);
            }
            other => panic!("expected UnsupportedType, got {other:?}"),
        }
    }

    #[test]
    fn test_brotli_round_trip_large_compressible_transactions() {
        const CALLDATA_BYTES: usize = 100_000;
        let transactions = (0..6)
            .map(|nonce| {
                let tx = TxEip1559 {
                    chain_id: 1,
                    nonce,
                    gas_limit: 1_100_000,
                    input: vec![0; CALLDATA_BYTES].into(),
                    ..Default::default()
                };
                let signature = Signature::new(U256::ONE, U256::from(2), false);
                TxEnvelope::Eip1559(Signed::new_unhashed(tx, signature)).encoded_2718().into()
            })
            .collect();
        let single = SingleBatch { transactions, ..Default::default() };
        let mut rlp = Vec::new();
        single.rlp_header().encode(&mut rlp);
        let batch = Batch::Single(single);
        batch.encode(&mut rlp).unwrap();

        let mut channel = vec![BatchReader::CHANNEL_VERSION_BROTLI];
        brotli::BrotliCompress(
            &mut rlp.as_slice(),
            &mut channel,
            &brotli::enc::BrotliEncoderParams::default(),
        )
        .unwrap();
        assert!(channel.len() < CALLDATA_BYTES);

        let mut reader =
            BatchReader::new(channel, RollupConfig::MAX_RLP_BYTES_PER_CHANNEL_FJORD as usize, true);
        let cfg = RollupConfig::default();
        assert_eq!(reader.next_batch_strict(&cfg).unwrap(), Some(batch));
        assert_eq!(reader.next_batch_strict(&cfg).unwrap(), None);
    }

    #[test]
    fn test_brotli_supported_attempts_brotli_decode() {
        let raw = vec![BatchReader::CHANNEL_VERSION_BROTLI, 0xff, 0xff, 0xff];
        let mut reader =
            BatchReader::new(raw, RollupConfig::MAX_RLP_BYTES_PER_CHANNEL_FJORD as usize, true);
        match reader.decompress() {
            Err(DecompressionError::BrotliError(_)) => {}
            other => panic!("expected BrotliError, got {other:?}"),
        }
    }

    /// Builds zlib-compressed channel data containing `n` copies of the same
    /// batch by duplicating the decompressed RLP content from the test fixture.
    fn new_multi_batch_compressed_data(n: usize) -> (Bytes, usize) {
        let raw = new_compressed_batch_data();
        let single = decompress_to_vec_zlib(&raw).unwrap();

        let mut multi = alloc::vec::Vec::with_capacity(single.len() * n);
        for _ in 0..n {
            multi.extend_from_slice(&single);
        }
        let decompressed_len = multi.len();
        (compress_to_vec_zlib(&multi, CompressionLevel::BestSpeed.into()).into(), decompressed_len)
    }

    #[test]
    fn test_zlib_truncation_instead_of_rejection() {
        let raw = new_compressed_batch_data();
        let decompressed_len = decompress_to_vec_zlib(&raw).unwrap().len();
        assert!(decompressed_len > 1, "test data must decompress to >1 byte");

        // Set limit below decompressed size — should truncate, not error.
        let limit = decompressed_len / 2;
        let mut reader = BatchReader::new(raw, limit, false);
        assert!(reader.decompress().is_ok());
        assert_eq!(reader.decompressed.len(), limit);
    }

    #[test]
    fn test_zlib_truncation_yields_decodable_batches() {
        let n = 3;
        let (compressed, full_len) = new_multi_batch_compressed_data(n);
        let single_batch_len = full_len / n;

        // Full decompression should yield all n batches.
        let mut reader = BatchReader::new(compressed.clone(), full_len, false);
        let mut count = 0;
        while reader.next_batch(&RollupConfig::default()).is_some() {
            count += 1;
        }
        assert_eq!(count, n, "should decode {n} batches from full channel");

        // Truncate to just under the last batch — should yield n-1 batches.
        let limit = full_len - 1;
        let mut reader = BatchReader::new(compressed, limit, false);
        let mut count = 0;
        while reader.next_batch(&RollupConfig::default()).is_some() {
            count += 1;
        }
        assert_eq!(
            count,
            n - 1,
            "truncated channel should yield {exp} batches (cursor at {cursor}, \
             single batch is {single_batch_len} bytes, limit {limit})",
            exp = n - 1,
            cursor = reader.cursor,
        );
        // First n-1 batches should have been fully consumed.
        assert_eq!(reader.cursor, single_batch_len * (n - 1));
    }
}
