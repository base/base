use alloc::{boxed::Box, vec::Vec};

use alloy_consensus::Blob;
use alloy_eips::eip4844::kzg_to_versioned_hash;
use alloy_primitives::B256;
use async_trait::async_trait;
use base_consensus_derive::{BlobProvider, BlobProviderError};
use base_protocol::BlockInfo;
use kzg_rs::get_kzg_settings;

use crate::witness::BlobData;

/// KZG-verified blob storage for the zkVM oracle.
#[derive(Clone, Debug, Default)]
pub struct BlobStore {
    versioned_blobs: Vec<(B256, Blob)>,
}

impl From<BlobData> for BlobStore {
    fn from(value: BlobData) -> Self {
        let blobs: Vec<_> =
            value.blobs.iter().map(|b| kzg_rs::Blob::from_slice(&b.0).unwrap()).collect();
        let versioned_blobs = value
            .commitments
            .iter()
            .map(|c| kzg_to_versioned_hash(c.as_slice()))
            .zip(blobs.iter().map(|b| Blob::from(b.0)))
            .rev()
            .collect();

        match kzg_rs::KzgProof::verify_blob_kzg_proof_batch(
            blobs,
            value.commitments,
            value.proofs,
            &get_kzg_settings(),
        ) {
            Ok(true) => {} // Verification passed
            Ok(false) => panic!("KZG proof verification failed: invalid proofs"),
            Err(e) => panic!("KZG proof verification error: {e}"),
        }

        Self { versioned_blobs }
    }
}

#[async_trait]
impl BlobProvider for BlobStore {
    type Error = BlobProviderError;

    async fn get_and_validate_blobs(
        &mut self,
        _: &BlockInfo,
        blob_hashes: &[B256],
    ) -> Result<Vec<Box<Blob>>, Self::Error> {
        // The witness is prover-supplied, so a missing or mismatched blob must abort the proof
        // rather than surface as a recoverable pipeline reset.
        Ok(blob_hashes
            .iter()
            .map(|hash| {
                let (blob_hash, blob) =
                    self.versioned_blobs.pop().expect("witness is missing a requested blob");
                assert_eq!(
                    *hash, blob_hash,
                    "witness blob does not match requested versioned hash"
                );
                Box::new(blob)
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use base_proof::block_on;
    use kzg_rs::Bytes48;

    use super::*;

    /// Commitment and proof of the zero blob: the compressed G1 point at infinity.
    fn point_at_infinity() -> Bytes48 {
        let mut bytes = [0u8; 48];
        bytes[0] = 0xc0;
        Bytes48(bytes)
    }

    fn zero_blob_store() -> (BlobStore, B256) {
        let blob_data = BlobData {
            blobs: vec![kzg_rs::Blob::from_slice(Blob::ZERO.as_slice()).unwrap()],
            commitments: vec![point_at_infinity()],
            proofs: vec![point_at_infinity()],
        };
        (BlobStore::from(blob_data), kzg_to_versioned_hash(point_at_infinity().as_slice()))
    }

    #[test]
    fn returns_blob_matching_requested_hash() {
        let (mut store, hash) = zero_blob_store();
        let blobs = block_on(store.get_and_validate_blobs(&BlockInfo::default(), &[hash])).unwrap();
        assert_eq!(blobs, vec![Box::new(Blob::ZERO)]);
    }

    #[test]
    #[should_panic(expected = "witness blob does not match requested versioned hash")]
    fn panics_on_mismatched_blob() {
        let (mut store, _) = zero_blob_store();
        let _ = block_on(store.get_and_validate_blobs(&BlockInfo::default(), &[B256::ZERO]));
    }

    #[test]
    #[should_panic(expected = "witness is missing a requested blob")]
    fn panics_on_missing_blob() {
        let (mut store, hash) = zero_blob_store();
        let _ = block_on(store.get_and_validate_blobs(&BlockInfo::default(), &[hash, hash]));
    }
}
