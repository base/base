//! Offline leanVM experiment for the captured Zenith frame account. Not a consensus decoder.

use std::{env, time::Instant};

use aggregation::{AggregateClaims, AggregateProof, LeanSphincsClaim, OutputClaims, aggregate};
use alloy_consensus::TxEip8141;
use alloy_eips::{
    eip2718::{Decodable2718, Encodable2718},
    eip8141::{FrameMode, LEANSPHINCS_VERIFIER, PROOF_CLAIM_LENGTH},
};
use alloy_primitives::{B256, keccak256};
use base_comp::{BrotliCompressor, BrotliLevel};
use isa::Prover;
use lean_sphincs::{
    LeanSphincsPublicKey, LeanSphincsSignature, MESSAGE_LEN, PUB_KEY_SIZE, SECRET_KEY_LEN, SIG_SIZE,
};
use stable_lean_vm_core::StableProver;

const FIXTURE: &str =
    include_str!("../../../../crates/batcher/encoder/tests/encoder/fixtures/zenith-block.json");
const PREFIX: usize = PROOF_CLAIM_LENGTH + PUB_KEY_SIZE;
const DEVNET_SEED: [u8; SECRET_KEY_LEN] = [11; SECRET_KEY_LEN];
const MAX_BATCH: usize = 256;
const MAX_PROOF: usize = 512 * 1024;

/// Rebuild the native verifier's claim without access to the omitted signature.
fn claim(raw: &[u8], chain: u64) -> Option<LeanSphincsClaim> {
    let mut tx = TxEip8141::decode_2718_exact(raw).ok()?;
    let first = tx.frames.first()?;
    if tx.chain_id != chain
        || !tx.blob_versioned_hashes.is_empty()
        || first.mode != FrameMode::Proof
        || first.target_address() != Some(LEANSPHINCS_VERIFIER)
        || tx.frames[1..].iter().any(|frame| frame.mode == FrameMode::Proof)
        || first.data.len() != PREFIX
        || first.data[32..PROOF_CLAIM_LENGTH] != [0; 32]
    {
        return None;
    }
    let pk = &first.data[PROOF_CLAIM_LENGTH..];
    if keccak256(pk).as_slice() != &first.data[..32] {
        return None;
    }
    let key = LeanSphincsPublicKey::from_bytes(pk.try_into().ok()?);
    // Alloy signs the claim and proof length, never the witness contents. Restore the
    // length for hashing only. This buffer must never reach the execution engine.
    let mut data = first.data.to_vec();
    data.resize(PREFIX + SIG_SIZE, 0);
    tx.frames[0].data = data.into();
    tx.validate().ok()?;
    let mut message = [0; MESSAGE_LEN];
    message[..32].copy_from_slice(tx.signature_hash().as_slice());
    Some((key, message))
}

/// Verify only against the receiver's claims, not a list supplied by the prover.
fn verify(records: &[Vec<u8>], proof: &[u8], chain: u64) -> bool {
    if !(1..=MAX_BATCH).contains(&records.len()) || proof.len() > MAX_PROOF {
        return false;
    }
    let Some(mut claims) = records.iter().map(|raw| claim(raw, chain)).collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    claims.sort_unstable();
    if claims.windows(2).any(|pair| pair[0] == pair[1]) {
        return false;
    }
    let expected = AggregateClaims { lean_sphincs: claims, ..Default::default() };
    AggregateProof::from_bytes(proof).is_some_and(|p| p.verify(&expected))
}

// A length-delimited experiment container, not an assigned Base batch type.
fn pack(records: &[Vec<u8>], proof: &[u8]) -> Vec<u8> {
    let mut out = b"PQA1".to_vec();
    out.extend(u16::try_from(records.len()).unwrap().to_be_bytes());
    for field in records.iter().map(Vec::as_slice).chain([proof]) {
        out.extend(u32::try_from(field.len()).unwrap().to_be_bytes());
        out.extend(field);
    }
    out
}

fn check_wire(raw: &[u8], chain: u64) -> Option<()> {
    let (count, mut rest) = raw.strip_prefix(b"PQA1")?.split_first_chunk::<2>()?;
    let n = usize::from(u16::from_be_bytes(*count));
    if !(1..=MAX_BATCH).contains(&n) {
        return None;
    }
    let mut field = || {
        let (len, bytes) = rest.split_first_chunk::<4>()?;
        let (data, tail) = bytes.split_at_checked(u32::from_be_bytes(*len) as usize)?;
        rest = tail;
        Some(data)
    };
    let mut records = Vec::with_capacity(n);
    for _ in 0..n {
        records.push(field()?.to_vec());
    }
    let proof = field()?;
    (rest.is_empty() && verify(&records, proof, chain)).then_some(())
}

fn compressed(data: &[u8]) -> usize {
    BrotliCompressor::compress(data, BrotliLevel::DEFAULT).unwrap().len()
}

fn run(template: &TxEip8141, count: usize) {
    assert!((1..=MAX_BATCH).contains(&count));
    let mut records = Vec::with_capacity(count);
    let mut witnesses = Vec::with_capacity(count);
    let mut original = Vec::new();
    for i in 0..count {
        let mut tx = template.clone();
        tx.nonce += i as u64;
        let mut message = [0; MESSAGE_LEN];
        message[..32].copy_from_slice(tx.signature_hash().as_slice());
        let data = &tx.frames[0].data;
        let key =
            LeanSphincsPublicKey::from_bytes(data[PROOF_CLAIM_LENGTH..PREFIX].try_into().unwrap());
        let signature = if i == 0 {
            LeanSphincsSignature::from_bytes(data[PREFIX..].try_into().unwrap())
        } else {
            lean_sphincs::sign(&DEVNET_SEED, &message)
        };
        assert!(lean_sphincs::verify(&key, &message, &signature));
        let prefix = data.slice(..PREFIX);
        let mut signed = prefix.to_vec();
        signed.extend(signature.to_bytes());
        tx.frames[0].data = signed.into();
        tx.encode_2718(&mut original);
        witnesses.push((key, message, signature));
        tx.frames[0].data = prefix;
        records.push(tx.encoded_2718());
    }
    let start = Instant::now();
    let (_, proof, _) =
        aggregate::<StableProver>(&[], vec![], witnesses, None, OutputClaims::All, 1).unwrap();
    let prove = start.elapsed();
    let mut wire = proof.to_bytes();
    let packed = pack(&records, &wire);
    let start = Instant::now();
    assert!(check_wire(&packed, template.chain_id).is_some());
    let check = start.elapsed();
    let baseline = compressed(&original);
    let compact = compressed(&packed);
    println!(
        "{count},{:.3},{:.3},{:.2},{},{},{},{baseline},{compact},{}",
        prove.as_secs_f64() * 1000.,
        check.as_secs_f64() * 1000.,
        count as f64 / prove.as_secs_f64(),
        wire.len(),
        original.len(),
        packed.len(),
        baseline as i64 - compact as i64
    );
    assert!(check_wire(&packed[..packed.len() - 1], template.chain_id).is_none());
    let chain = template.chain_id;
    assert!(!verify(&records, &wire, chain + 1));
    assert!(!verify(&records[1..], &wire, chain));
    if count > 1 {
        records.swap(0, 1);
        // Order belongs to the outer batch, not the sorted signature set.
        assert!(verify(&records, &wire, chain));
        records.swap(0, 1);
        let second = records[1].clone();
        let first = std::mem::replace(&mut records[0], second);
        assert!(!verify(&records, &wire, chain));
        records[0] = first;
    }
    let mut altered = TxEip8141::decode_2718_exact(&records[0]).unwrap();
    altered.nonce += MAX_BATCH as u64;
    let first = std::mem::replace(&mut records[0], altered.encoded_2718());
    assert!(!verify(&records, &wire, chain));
    altered.nonce = template.nonce;
    let mut data = altered.frames[0].data.to_vec();
    data[PROOF_CLAIM_LENGTH] ^= 1;
    altered.frames[0].data = data.into();
    records[0] = altered.encoded_2718();
    assert!(!verify(&records, &wire, chain));
    records[0] = first;
    wire[0] ^= 1;
    assert!(!verify(&records, &wire, chain));
}

fn main() {
    let block: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    let rpc =
        block["transactions"].as_array().unwrap().iter().find(|tx| tx["type"] == "0x6").unwrap();
    let template: TxEip8141 = serde_json::from_value(rpc.clone()).unwrap();
    assert_eq!(template.tx_hash(), serde_json::from_value::<B256>(rpc["hash"].clone()).unwrap());
    StableProver::set_num_threads(4);
    StableProver::init();
    eprintln!(
        "fixture={} protocol={} threads=4",
        template.tx_hash(),
        aggregation::PROTOCOL_VERSION
    );
    println!(
        "claims,prove_ms,verify_ms,claims_per_s,proof_bytes,raw_bytes,packed_bytes,raw_br,packed_br,saved_br"
    );
    let sizes: Vec<_> =
        env::args().skip(1).map(|n| n.parse::<usize>().expect("batch size 1..256")).collect();
    for count in if sizes.is_empty() { vec![1, 8, 32, 64] } else { sizes } {
        run(&template, count);
    }
}
