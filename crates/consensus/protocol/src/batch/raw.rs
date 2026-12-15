//! Module containing the [`RawSpanBatch`] struct.

use alloc::{vec, vec::Vec};

use alloy_primitives::bytes;

use crate::{
    BatchType, SpanBatch, SpanBatchElement, SpanBatchError, SpanBatchPayload, SpanBatchPrefix,
    SpanDecodingError,
};

/// Raw Span Batch
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSpanBatch {
    /// The span batch prefix
    pub prefix: SpanBatchPrefix,
    /// The span batch payload
    pub payload: SpanBatchPayload,
}

impl RawSpanBatch {
    /// Returns the batch type
    pub const fn get_batch_type(&self) -> BatchType {
        BatchType::Span
    }

    /// Encodes the [`RawSpanBatch`] into a writer.
    pub fn encode(&self, w: &mut dyn bytes::BufMut) -> Result<(), SpanBatchError> {
        self.prefix.encode_prefix(w);
        self.payload.encode_payload(w)
    }

    /// Decodes a span field like Go's `binary.ReadUvarint`, returning the unread suffix.
    /// Unlike `unsigned-varint`, Go accepts redundant zero groups.
    pub fn decode_uvarint(
        input: &[u8],
        field: SpanDecodingError,
    ) -> Result<(u64, &[u8]), SpanBatchError> {
        const MAX_BYTES: usize = 10;
        let mut value = 0u64;
        for (i, &byte) in input.iter().take(MAX_BYTES).enumerate() {
            // Only bit 63 remains in the tenth byte, which must also terminate the value.
            if i == MAX_BYTES - 1 && byte > 1 {
                break;
            }
            value |= u64::from(byte & 0x7f) << (7 * i);
            if byte < 0x80 {
                return Ok((value, &input[i + 1..]));
            }
        }
        Err(SpanBatchError::Decoding(field))
    }

    /// Decodes the [`RawSpanBatch`] from a reader.
    pub fn decode(r: &mut &[u8]) -> Result<Self, SpanBatchError> {
        let prefix = SpanBatchPrefix::decode_prefix(r)?;
        let payload = SpanBatchPayload::decode_payload(r)?;
        Ok(Self { prefix, payload })
    }

    /// Converts a [`RawSpanBatch`] into a [`SpanBatch`], which has a list of [`SpanBatchElement`]s.
    /// This function does not populate the [`SpanBatch`] with chain configuration data, which
    /// is required for making payload attributes.
    pub fn derive(
        &mut self,
        block_time: u64,
        genesis_time: u64,
        chain_id: u64,
    ) -> Result<SpanBatch, SpanBatchError> {
        if self.payload.block_count == 0 {
            return Err(SpanBatchError::EmptySpanBatch);
        }

        let mut block_origin_nums = vec![0u64; self.payload.block_count as usize];
        let mut l1_origin_number = self.prefix.l1_origin_num;
        for i in (0..self.payload.block_count).rev() {
            block_origin_nums[i as usize] = l1_origin_number;
            if self
                .payload
                .origin_bits
                .get_bit(i as usize)
                .ok_or(SpanBatchError::Decoding(SpanDecodingError::L1OriginCheck))?
                == 1
                && i > 0
            {
                l1_origin_number -= 1;
            }
        }

        // Get all transactions in the batch.
        let enveloped_txs = self.payload.txs.full_txs(chain_id)?;

        let mut tx_idx = 0;
        let batches = (0..self.payload.block_count).fold(Vec::new(), |mut acc, i| {
            let transactions =
                (0..self.payload.block_tx_counts[i as usize]).fold(Vec::new(), |mut acc, _| {
                    acc.push(enveloped_txs[tx_idx].clone());
                    tx_idx += 1;
                    acc
                });
            acc.push(SpanBatchElement {
                epoch_num: block_origin_nums[i as usize],
                timestamp: genesis_time + self.prefix.rel_timestamp + block_time * i,
                transactions: transactions.into_iter().map(|v| v.into()).collect(),
            });
            acc
        });

        Ok(SpanBatch {
            parent_check: self.prefix.parent_check,
            l1_origin_check: self.prefix.l1_origin_check,
            batches,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_nonminimal_span_fields() {
        let mut encoded = vec![0x81, 0, 0x82, 0]; // timestamp 1, origin 2
        encoded.extend([0; 40]); // parent and origin checks
        encoded.extend([0x81, 0, 0, 0x80, 0]); // one block, origin bits, zero transactions
        let mut input = encoded.as_slice();
        let batch = RawSpanBatch::decode(&mut input).unwrap();
        assert_eq!(batch.prefix.rel_timestamp, 1);
        assert_eq!(batch.prefix.l1_origin_num, 2);
        assert_eq!(batch.payload.block_count, 1);
        assert_eq!(batch.payload.block_tx_counts, [0]);
        assert!(input.is_empty());
    }

    #[test]
    fn decode_ten_byte_uvarints() {
        let mut encoded = [0xff; 11];
        encoded[9] = 1;
        let mut input = encoded.as_slice();
        let mut prefix = SpanBatchPrefix::default();
        prefix.decode_rel_timestamp(&mut input).unwrap();
        assert_eq!(prefix.rel_timestamp, u64::MAX);
        assert_eq!(input, [0xff]);

        encoded[9] = 0;
        prefix.decode_rel_timestamp(&mut encoded.as_slice()).unwrap();
        assert_eq!(prefix.rel_timestamp, u64::MAX >> 1);
    }

    #[test]
    fn test_decode_encode_raw_span_batch() {
        // Load in the raw span batch from the reference derivation pipeline implementation.
        let raw_span_batch_hex = include_bytes!("./testdata/raw_batch.hex");
        let raw_span_batch = RawSpanBatch::decode(&mut raw_span_batch_hex.as_slice()).unwrap();

        let mut encoding_buf = Vec::new();
        raw_span_batch.encode(&mut encoding_buf).unwrap();
        assert_eq!(encoding_buf, raw_span_batch_hex);
    }
}
