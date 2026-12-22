//! Witness data passed to the zkVM: preimages, blobs, and the oracle built from them.

/// Pipeline construction and block execution.
pub mod executor;
pub use executor::WitnessExecutor;
/// In-memory preimage oracle for the zkVM.
pub mod preimage_store;

use std::{fmt::Debug, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use kzg_rs::{Blob, Bytes48};
use preimage_store::{PreimageStore, WitnessOracle};
use serde::{Deserialize, Serialize};

use crate::BlobStore;

/// Witness data that can be split into a preimage store and blob data.
#[async_trait]
pub trait WitnessData: Sized {
    /// Creates a new `WitnessData` from the given preimage store and blob data.
    fn from_parts(preimage_store: PreimageStore, blob_data: BlobData) -> Self;

    /// Consumes the `WitnessData` to extract its core components.
    fn into_parts(self) -> (PreimageStore, BlobData);

    /// Gets the oracle and blob provider from the witness data and validates the correctness of the
    /// preimages. The returned oracle panics on a non-local key missing from the witness; see
    /// [`WitnessOracle`].
    async fn get_oracle_and_blob_provider(self) -> Result<(Arc<WitnessOracle>, BlobStore)> {
        let (owned_preimage_store, owned_blob_data) = self.into_parts();

        println!("cycle-tracker-report-start: oracle-verify");
        // Check the preimages in the witness are valid.
        owned_preimage_store.check_preimages().expect("Failed to validate preimages");
        println!("cycle-tracker-report-end: oracle-verify");

        // Wrap the preimage store so that a key missing from the witness aborts the program.
        let oracle = Arc::new(WitnessOracle::new(owned_preimage_store));

        // Create a BlobStore from the blobs in the witness and verifies them for correctness.
        println!("cycle-tracker-report-start: blob-verification");
        let beacon = BlobStore::from(owned_blob_data);
        println!("cycle-tracker-report-end: blob-verification");

        Ok((oracle, beacon))
    }
}

// Long-range witnesses exceed 2 GiB, which 32-bit rkyv relative pointers cannot address; archiving
// one would panic. The host and guest must also agree on pointer width to decode each other's bytes.
const _: () = assert!(size_of::<rkyv::primitive::FixedIsize>() == size_of::<i64>());

/// Default [`WitnessData`] backed by rkyv serialization.
#[derive(Clone, Debug, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct DefaultWitnessData {
    /// Preimage oracle contents.
    pub preimage_store: PreimageStore,
    /// EIP-4844 blob data with KZG proofs.
    pub blob_data: BlobData,
}

#[async_trait]
impl WitnessData for DefaultWitnessData {
    fn from_parts(preimage_store: PreimageStore, blob_data: BlobData) -> Self {
        Self { preimage_store, blob_data }
    }

    fn into_parts(self) -> (PreimageStore, BlobData) {
        (self.preimage_store, self.blob_data)
    }
}

/// EIP-4844 blob data with commitments and KZG proofs.
#[derive(
    Clone, Debug, Default, Serialize, Deserialize, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
pub struct BlobData {
    /// Raw blobs.
    pub blobs: Vec<Blob>,
    /// KZG commitments.
    pub commitments: Vec<Bytes48>,
    /// KZG proofs.
    pub proofs: Vec<Bytes48>,
}
