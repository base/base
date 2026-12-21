use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};

use alloy_consensus::Blob;
use alloy_eips::eip4844::kzg_to_versioned_hash;
use alloy_primitives::B256;
use async_trait::async_trait;
use base_consensus_derive::{BlobDecodingError, BlobProvider, BlobProviderError};
use base_protocol::BlockInfo;
use kzg_rs::get_kzg_settings;

use crate::witness::BlobData;

/// KZG-verified blob storage for the zkVM oracle.
#[derive(Clone, Debug, Default)]
pub struct BlobStore {
    blobs: BTreeMap<B256, Box<Blob>>,
}

impl From<BlobData> for BlobStore {
    fn from(value: BlobData) -> Self {
        let blobs: BTreeMap<B256, Box<Blob>> = value
            .commitments
            .iter()
            .map(|c| kzg_to_versioned_hash(c.as_slice()))
            .zip(value.blobs.iter().map(|b| Box::new(Blob::from(b.0))))
            .collect();

        match kzg_rs::KzgProof::verify_blob_kzg_proof_batch(
            value.blobs,
            value.commitments,
            value.proofs,
            &get_kzg_settings(),
        ) {
            Ok(true) => {} // Verification passed
            Ok(false) => panic!("KZG proof verification failed: invalid proofs"),
            Err(e) => panic!("KZG proof verification error: {e}"),
        }

        Self { blobs }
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
        blob_hashes
            .iter()
            .map(|hash| {
                self.blobs
                    .get(hash)
                    .cloned()
                    .ok_or(BlobProviderError::BlobDecoding(BlobDecodingError::MissingData))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::hex;
    use base_consensus_derive::PipelineErrorKind;
    use base_proof::block_on;
    use kzg_rs::{BYTES_PER_BLOB, BYTES_PER_FIELD_ELEMENT, Bytes48};

    use super::*;

    /// Compressed BLS12-381 G1 point at infinity.
    const G1_IDENTITY: [u8; 48] = {
        let mut bytes = [0u8; 48];
        bytes[0] = 0xc0;
        bytes
    };

    /// Compressed BLS12-381 G1 generator (`1 * G1`).
    const G1_GENERATOR: [u8; 48] = hex!(
        "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
    );

    /// Builds a constant-polynomial blob where every field element equals `scalar`.
    /// For `p(x) = scalar`, the KZG commitment is `scalar * G1` and the KZG proof is `0 * G1`.
    fn constant_blob(scalar: u8) -> kzg_rs::Blob {
        let mut raw = [0u8; BYTES_PER_BLOB];
        for chunk in raw.as_chunks_mut::<BYTES_PER_FIELD_ELEMENT>().0 {
            chunk[BYTES_PER_FIELD_ELEMENT - 1] = scalar;
        }
        kzg_rs::Blob::from_slice(&raw).unwrap()
    }

    fn zero_blob_fixture() -> (kzg_rs::Blob, Bytes48, Bytes48, B256) {
        let commitment = Bytes48(G1_IDENTITY);
        let proof = Bytes48(G1_IDENTITY);
        let hash = kzg_to_versioned_hash(commitment.as_slice());
        (constant_blob(0), commitment, proof, hash)
    }

    fn one_blob_fixture() -> (kzg_rs::Blob, Bytes48, Bytes48, B256) {
        let commitment = Bytes48(G1_GENERATOR);
        let proof = Bytes48(G1_IDENTITY);
        let hash = kzg_to_versioned_hash(commitment.as_slice());
        (constant_blob(1), commitment, proof, hash)
    }

    #[test]
    fn valid_lookup_returns_matching_blobs() {
        let (blob0, comm0, proof0, hash0) = zero_blob_fixture();
        let (blob1, comm1, proof1, hash1) = one_blob_fixture();

        let mut store = BlobStore::from(BlobData {
            blobs: vec![blob0.clone(), blob1.clone()],
            commitments: vec![comm0, comm1],
            proofs: vec![proof0, proof1],
        });

        let got =
            block_on(store.get_and_validate_blobs(&BlockInfo::default(), &[hash0, hash1])).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].as_slice(), &blob0.0);
        assert_eq!(got[1].as_slice(), &blob1.0);
    }

    #[test]
    fn duplicate_and_out_of_order_lookups_succeed() {
        let (blob0, comm0, proof0, hash0) = zero_blob_fixture();
        let (blob1, comm1, proof1, hash1) = one_blob_fixture();

        // Duplicate entries in BlobData (e.g. recorded across a pipeline reset).
        let mut store = BlobStore::from(BlobData {
            blobs: vec![blob0.clone(), blob0.clone(), blob1.clone()],
            commitments: vec![comm0.clone(), comm0, comm1],
            proofs: vec![proof0.clone(), proof0, proof1],
        });

        // Out-of-order lookup.
        let reversed =
            block_on(store.get_and_validate_blobs(&BlockInfo::default(), &[hash1, hash0])).unwrap();
        assert_eq!(reversed[0].as_slice(), &blob1.0);
        assert_eq!(reversed[1].as_slice(), &blob0.0);

        // Duplicate hash within a single call and across calls.
        let repeated =
            block_on(store.get_and_validate_blobs(&BlockInfo::default(), &[hash0, hash0])).unwrap();
        assert_eq!(repeated.len(), 2);
        assert_eq!(repeated[0].as_slice(), &blob0.0);
        assert_eq!(repeated[1].as_slice(), &blob0.0);
    }

    #[test]
    fn missing_blob_hash_returns_critical_error() {
        let (blob0, comm0, proof0, hash0) = zero_blob_fixture();
        let mut store = BlobStore::from(BlobData {
            blobs: vec![blob0],
            commitments: vec![comm0],
            proofs: vec![proof0],
        });

        let missing = B256::repeat_byte(0xab);
        let err = block_on(store.get_and_validate_blobs(&BlockInfo::default(), &[hash0, missing]))
            .unwrap_err();
        assert_eq!(err, BlobProviderError::BlobDecoding(BlobDecodingError::MissingData));
        assert!(matches!(PipelineErrorKind::from(err), PipelineErrorKind::Critical(_)));
    }

    #[test]
    #[should_panic(expected = "KZG proof verification failed: invalid proofs")]
    fn invalid_kzg_proof_panics() {
        let (blob1, comm1, _, _) = one_blob_fixture();
        // Wrong proof (G1 generator instead of identity) for constant blob 1.
        let bad_proof = Bytes48(G1_GENERATOR);
        let _ = BlobStore::from(BlobData {
            blobs: vec![blob1],
            commitments: vec![comm1],
            proofs: vec![bad_proof],
        });
    }
}
