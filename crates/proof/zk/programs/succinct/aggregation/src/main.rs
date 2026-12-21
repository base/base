//! A program that aggregates the proofs of the range program.

#![cfg_attr(target_os = "zkvm", no_main)]
#[cfg(target_os = "zkvm")]
sp1_zkvm::entrypoint!(main);

use alloy_consensus::Header;
use alloy_primitives::keccak256;
use alloy_sol_types::SolValue;
use base_proof_zk_utils::types::AggregationInputs;
use sha2::{Digest, Sha256};

/// Aggregation program entry point.
pub fn main() {
    // Read in the public values corresponding to each range proof.
    let agg_inputs = sp1_zkvm::io::read::<AggregationInputs>();
    // Note: The headers are in order from start to end. We use serde_cbor as bincode serialization
    // causes issues with the zkVM.
    let headers_bytes = sp1_zkvm::io::read_vec();
    let headers: Vec<Header> = serde_cbor::from_slice(&headers_bytes).unwrap();
    let agg_outputs =
        agg_inputs.verify_and_aggregate(&headers).expect("aggregation verification failed");

    // Verify each range program proof.
    agg_inputs.boot_infos.iter().for_each(|boot_info| {
        // The range program commits `BootInfoStruct` via `sp1_zkvm::io::commit`, which
        // bincode-serializes the struct before SP1 computes its SHA-256 public values digest.
        let serialized_boot_info = bincode::serialize(&boot_info).unwrap();
        let pv_digest = Sha256::digest(serialized_boot_info);

        sp1_lib::verify::verify_sp1_proof(&agg_inputs.multi_block_vkey, &pv_digest.into());
    });

    // Commit keccak256 of the packed encoding to match the on-chain verifier's
    // keccak256(abi.encodePacked(proposer, l1OriginHash, ...)) digest.
    let packed = agg_outputs.abi_encode_packed();
    let digest = keccak256(&packed);
    sp1_zkvm::io::commit_slice(digest.as_ref());
}
