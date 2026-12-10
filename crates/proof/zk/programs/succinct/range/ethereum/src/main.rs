//! A program to verify a Base L2 block STF with Ethereum DA in the zkVM.
//!
//! This binary contains the client program for executing the Base rollup state transition
//! across a range of blocks, which can be used to generate an on-chain validity proof. Depending on
//! the compilation pipeline, it will compile to be run either in native mode or in zkVM mode. In
//! native mode, the data for verifying the batch validity is fetched from RPC, while in zkVM mode,
//! the data is supplied by the host binary to the verifiable program.

#![no_main]
sp1_zkvm::entrypoint!(main);

use base_proof::L1_HEAD_KEY;
use base_proof_preimage::PreimageKey;
use base_proof_succinct_range_utils::run_range_program;
#[cfg(feature = "tracing-subscriber")]
use base_proof_succinct_range_utils::setup_tracing;
use base_proof_zk_utils::witness::{DefaultWitnessData, WitnessData};
use foldhash::fast::RandomState;
use rkyv::rancor::Error;

fn main() {
    base_proof::block_on(async move {
        let witness_rkyv_bytes: Vec<u8> = sp1_zkvm::io::read_vec();
        let witness_data = rkyv::from_bytes::<DefaultWitnessData, Error>(&witness_rkyv_bytes)
            .expect("Failed to deserialize witness data.");

        // Key every hash map by the L1 head that the boot info commits to. Every batch and
        // deposit the range derives is in an L1 block at or below it, and each L2 block's L1
        // origin precedes the L1 block that includes its batch, so no transaction in the range
        // can read or predict it. The witness store is a `BTreeMap`, so this lookup hashes nothing.
        let l1_head = witness_data
            .preimage_store
            .preimage(PreimageKey::new_local(L1_HEAD_KEY.to()))
            .expect("witness has no L1 head");
        RandomState::install_global_seed(u64::from_le_bytes(
            *l1_head.first_chunk().expect("L1 head is shorter than 8 bytes"),
        ));

        #[cfg(feature = "tracing-subscriber")]
        setup_tracing();

        let (oracle, beacon) = witness_data
            .get_oracle_and_blob_provider()
            .await
            .expect("Failed to load oracle and blob provider");

        run_range_program(oracle, beacon).await;
    });
}
