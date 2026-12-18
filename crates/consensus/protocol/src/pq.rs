//! Local Zenith compact proof batches. Only ingress and the batcher read detached signatures.

use std::{collections::VecDeque, sync::Mutex, time::Instant};

use aggregation::{OutputClaims, aggregate};
use alloy_consensus::TxEip8141;
use alloy_eips::eip2718::{Decodable2718, EIP8141_TX_TYPE_ID, Encodable2718};
use alloy_primitives::{B256, Bytes};
use alloy_rlp::{Decodable, Encodable, Header};
use base_common_consensus::PqAuth;
use base_common_genesis::RollupConfig;
use isa::Prover;
use lean_sphincs::{LeanSphincsSignature, PUB_KEY_SIZE, SIG_SIZE};
#[cfg(not(target_os = "zkvm"))]
use rayon::prelude::*;
use experimental_lean_vm_core::ExperimentalProver;

use crate::{BatchDecodingError, SingleBatch};

/// Ordered channel suffix followed by keys in transaction order and one leanVM proof.
#[derive(Debug)]
pub struct PqBatch;

impl PqBatch {
    /// Distinct from the earlier full-witness 0x7a prototype.
    pub const TAG: u8 = 0x7b;
    /// One proof over a sequence of whole blocks, with a one-byte block count.
    pub const GROUP: u8 = 0x7c;
    /// Bound the number of queued blocks even when most are empty.
    pub const MAX_BLOCKS: usize = 255;
    /// Maximum extra bytes beyond the concatenated RLP bodies: header, tag, count, keys, proof.
    pub const MAX_OVERHEAD: usize = 9 + 2 + PqAuth::MAX * PUB_KEY_SIZE + PqAuth::MAX_BYTES;
    /// Local development network only.
    pub const CHAIN: u64 = PqAuth::CHAIN;
    /// Recognize only canonical compact envelopes, never arbitrary contract proof data.
    pub fn transaction(raw: &[u8]) -> Option<TxEip8141> {
        if raw.first() != Some(&EIP8141_TX_TYPE_ID) {
            return None;
        }
        let tx = TxEip8141::decode_2718_exact(raw).ok()?;
        (PqAuth::compact(&tx) && tx.encoded_2718() == raw).then_some(tx)
    }

    /// Reject detached claims outside a proof-carrying channel entry, even on a warm EL.
    pub fn check_ordinary(txs: &[Bytes], cfg: &RollupConfig) -> Result<(), BatchDecodingError> {
        if cfg.l2_chain_id.id() == Self::CHAIN && txs.iter().any(|t| Self::transaction(t).is_some())
        {
            return Err(BatchDecodingError::InvalidPqAggregate);
        }
        Ok(())
    }

    /// Count signatures rather than transactions, excluding every inline proof.
    pub fn count(txs: &[TxEip8141]) -> usize {
        txs.iter().map(|tx| PqAuth::detached(tx).count()).sum()
    }

    /// Extract the detached claims in body order. Ordinary transactions remain untouched.
    pub fn transactions(
        batch: &SingleBatch,
        cfg: &RollupConfig,
    ) -> Result<Vec<TxEip8141>, BatchDecodingError> {
        if cfg.l2_chain_id.id() != Self::CHAIN || !cfg.is_zenith_active(batch.timestamp) {
            return Ok(vec![]);
        }
        let txs: Vec<_> = batch
            .transactions
            .iter()
            .filter_map(|t| Self::transaction(t))
            .take(PqAuth::MAX + 1)
            .collect();
        if Self::count(&txs) > PqAuth::MAX {
            return Err(BatchDecodingError::InvalidPqAggregate);
        }
        Ok(txs)
    }

    /// Reconstruct the exact claim sequence across all blocks before proving or verifying.
    pub fn claims(
        batches: &[SingleBatch],
        cfg: &RollupConfig,
    ) -> Result<Vec<TxEip8141>, BatchDecodingError> {
        if !(1..=Self::MAX_BLOCKS).contains(&batches.len()) || cfg.l2_chain_id.id() != Self::CHAIN {
            return Err(BatchDecodingError::InvalidPqAggregate);
        }
        let mut txs = Vec::new();
        let mut count = 0;
        for batch in batches {
            if !cfg.is_zenith_active(batch.timestamp) {
                return Err(BatchDecodingError::InvalidPqAggregate);
            }
            let group = Self::transactions(batch, cfg)?;
            count += Self::count(&group);
            txs.extend(group);
            if count == 0 || count > PqAuth::MAX {
                return Err(BatchDecodingError::InvalidPqAggregate);
            }
        }
        Ok(txs)
    }

    /// Supply witnesses by canonical transaction ID for aggregation.
    pub fn encode_with(
        batches: &[SingleBatch],
        cfg: &RollupConfig,
        out: &mut Vec<u8>,
        mut load: impl FnMut(B256) -> Option<Vec<u8>>,
    ) -> Result<(), BatchDecodingError> {
        let prep_started = Instant::now();
        let txs = Self::claims(batches, cfg)?;
        const SIZE: usize = PUB_KEY_SIZE + SIG_SIZE;
        let bindings = PqAuth::bindings(&txs).ok_or(BatchDecodingError::InvalidPqAggregate)?;
        let count = bindings.len();
        let mut records = Vec::with_capacity(count * SIZE);
        for tx in &txs {
            let bundle = load(tx.tx_hash()).ok_or(BatchDecodingError::InvalidPqAggregate)?;
            if bundle.len() != PqAuth::detached(tx).count() * SIZE {
                return Err(BatchDecodingError::InvalidPqAggregate);
            }
            records.extend_from_slice(&bundle);
        }
        // Indexed collection keeps keys in block, transaction and proof-frame order.
        let records = records.as_chunks::<SIZE>().0;
        #[cfg(not(target_os = "zkvm"))]
        let iter = bindings.into_par_iter().zip(records.par_iter());
        #[cfg(target_os = "zkvm")]
        let iter = bindings.into_iter().zip(records);
        let witnesses = iter
            .map(|(binding, raw)| {
                let (pk, sig) = raw.split_first_chunk::<PUB_KEY_SIZE>()?;
                let (key, message) = PqAuth::claim(binding, pk)?;
                let sig = LeanSphincsSignature::from_bytes(sig.try_into().ok()?);
                lean_sphincs::verify(&key, &message, &sig).then_some((key, message, sig))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(BatchDecodingError::InvalidPqAggregate)?;
        let mut keys = Vec::with_capacity(count * PUB_KEY_SIZE);
        for (key, _, _) in &witnesses {
            keys.extend_from_slice(&key.to_bytes());
        }
        let mut claims = witnesses.iter().map(|(pk, msg, _)| (pk, msg)).collect::<Vec<_>>();
        claims.sort_unstable();
        if claims.windows(2).any(|w| w[0] == w[1]) {
            return Err(BatchDecodingError::InvalidPqAggregate);
        }
        let log_inv_rate = match count {
            ..=256 => 3,
            257..=1024 => 2,
            _ => 1,
        };
        let prep_ms = prep_started.elapsed().as_millis();
        // `ExperimentalProver` shares one process-global worker pool (`Pool::dispatch: Mutex`),
        // so interleaving two proofs in-process regresses throughput (~10%) via lock and cache
        // thrashing. Serializing only `aggregate` keeps sidecar fetch, decode, and signature
        // verification overlapped across pipelined channels while letting each proof own the pool.
        static PROVE_LOCK: Mutex<()> = Mutex::new(());
        let wait_started = Instant::now();
        let _guard = PROVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let wait_ms = wait_started.elapsed().as_millis();
        let started = Instant::now();
        ExperimentalProver::init();
        let (_, proof, _) = aggregate::<ExperimentalProver>(
            &[],
            vec![],
            witnesses,
            None,
            OutputClaims::All,
            log_inv_rate,
        )
        .map_err(|_| BatchDecodingError::InvalidPqAggregate)?;
        drop(_guard);
        let prove_ms = started.elapsed().as_millis();
        let bytes = proof.to_bytes();
        if bytes.len() > PqAuth::MAX_BYTES {
            return Err(BatchDecodingError::InvalidPqAggregate);
        }
        let payload_length =
            2 + batches.iter().map(Encodable::length).sum::<usize>() + keys.len() + bytes.len();
        Header { list: false, payload_length }.encode(out);
        out.extend_from_slice(&[Self::GROUP, batches.len() as u8]);
        for batch in batches {
            batch.encode(out);
        }
        out.extend_from_slice(&keys);
        out.extend_from_slice(&bytes);
        tracing::info!(
            count,
            proof_bytes = bytes.len(),
            log_inv_rate,
            prove_ms,
            prep_ms,
            wait_ms,
            omitted_bytes = count * SIG_SIZE,
            timestamp = batches[0].timestamp,
            blocks = batches.len(),
            "encoded leanVM aggregate"
        );
        Ok(())
    }

    /// Verify the entire entry before exposing any block, including the first one.
    pub fn decode_group(
        input: &[u8],
        cfg: &RollupConfig,
    ) -> Result<VecDeque<SingleBatch>, BatchDecodingError> {
        let (count, mut rest) = match input {
            [Self::TAG, rest @ ..] => (1, rest),
            [Self::GROUP, count, rest @ ..]
                if (1..=Self::MAX_BLOCKS).contains(&usize::from(*count)) =>
            {
                (usize::from(*count), rest)
            }
            _ => return Err(BatchDecodingError::InvalidPqAggregate),
        };
        let mut batches = Vec::with_capacity(count);
        for _ in 0..count {
            batches
                .push(SingleBatch::decode(&mut rest).map_err(BatchDecodingError::AlloyRlpError)?);
        }
        let txs = Self::claims(&batches, cfg)?;
        let count = Self::count(&txs);
        let (keys, proof) = rest
            .split_at_checked(count * PUB_KEY_SIZE)
            .ok_or(BatchDecodingError::InvalidPqAggregate)?;
        if !PqAuth::verify_set(&txs, keys.as_chunks::<PUB_KEY_SIZE>().0, proof) {
            return Err(BatchDecodingError::InvalidPqAggregate);
        }
        tracing::info!(
            count,
            proof_bytes = proof.len(),
            timestamp = batches[0].timestamp,
            blocks = batches.len(),
            "verified leanVM aggregate"
        );
        Ok(batches.into())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use alloy_eips::eip8141::{PROOF_CLAIM_LENGTH, SECP256K1_VERIFIER};
    use lean_sphincs::{MESSAGE_LEN, SECRET_KEY_LEN};

    use super::*;
    use crate::{Batch, BatchReader};

    #[test]
    fn mixed_proofs_bind_each_detached_frame_and_preserve_inline_data() {
        let block: serde_json::Value = serde_json::from_str(include_str!(
            "../../../batcher/encoder/tests/encoder/fixtures/zenith-block.json"
        ))
        .unwrap();
        let mut tx: TxEip8141 = serde_json::from_value(block["transactions"][2].clone()).unwrap();
        let mut cfg = RollupConfig { l2_chain_id: PqAuth::CHAIN.into(), ..Default::default() };
        cfg.upgrades.base.zenith = Some(0);
        let keys = [11, 12].map(|seed| lean_sphincs::key_gen(&[seed; SECRET_KEY_LEN]).to_bytes());
        let [first, second] = keys.map(|key| {
            let mut frame = tx.frames[0].clone();
            let mut data = [0; PROOF_CLAIM_LENGTH];
            data[..32].copy_from_slice(alloy_primitives::keccak256(key).as_slice());
            frame.data = Bytes::copy_from_slice(&data);
            frame
        });
        let mut inline = first.clone();
        inline.target = SECP256K1_VERIFIER.into();
        tx.frames.splice(..1, [first.clone(), inline, second]);
        assert!(!PqAuth::compact(&tx), "empty ECDSA must never be detached");
        tx.frames[1].data = Bytes::from(vec![1; PROOF_CLAIM_LENGTH + 65]);
        let mut duplicate = tx.clone();
        duplicate.frames[2] = first;
        assert!(!PqAuth::compact(&duplicate));
        let mut message = [0; MESSAGE_LEN];
        message[..32].copy_from_slice(tx.signature_hash().as_slice());
        let mut bundle = Vec::new();
        for (seed, key) in [11, 12].into_iter().zip(keys) {
            bundle.extend(key);
            bundle.extend(lean_sphincs::sign(&[seed; SECRET_KEY_LEN], &message).to_bytes());
        }
        let batch =
            SingleBatch { transactions: vec![tx.encoded_2718().into()], ..Default::default() };
        let batches = std::slice::from_ref(&batch);
        let mut out = Vec::new();
        let size = PUB_KEY_SIZE + SIG_SIZE;
        let mut swapped = bundle.clone();
        swapped.rotate_left(size);
        for invalid in [bundle[..size].to_vec(), swapped] {
            assert!(
                PqBatch::encode_with(batches, &cfg, &mut out, |_| Some(invalid.clone())).is_err()
            );
            assert!(out.is_empty());
        }
        PqBatch::encode_with(batches, &cfg, &mut out, |_| Some(bundle.clone())).unwrap();
        let wire = Bytes::decode(&mut out.as_slice()).unwrap();
        let offset = 2 + batch.length();
        let mut wrong = wire.to_vec();
        wrong[offset..offset + 2 * PUB_KEY_SIZE].rotate_left(PUB_KEY_SIZE);
        assert!(PqBatch::decode_group(&wrong, &cfg).is_err());
        assert!(!PqAuth::permits(&tx));
        assert_eq!(PqBatch::decode_group(&wire, &cfg).unwrap(), [batch]);
        assert!(PqAuth::permits(&tx));
        tx.frames.swap(0, 2);
        assert!(!PqAuth::permits(&tx));
    }

    #[test]
    fn compact_claims_require_exact_proof_and_no_signature_bytes() {
        let block: serde_json::Value = serde_json::from_str(include_str!(
            "../../../batcher/encoder/tests/encoder/fixtures/zenith-block.json"
        ))
        .unwrap();
        let rpc = &block["transactions"][2];
        let mut tx: TxEip8141 = serde_json::from_value(rpc.clone()).unwrap();
        let mut cfg = RollupConfig { l2_chain_id: PqAuth::CHAIN.into(), ..Default::default() };
        cfg.upgrades.base.zenith = Some(0);
        let mut batch = SingleBatch::default();
        let mut witnesses = BTreeMap::new();
        for seed in [11, 12] {
            let key = lean_sphincs::key_gen(&[seed; SECRET_KEY_LEN]).to_bytes();
            let mut claim = [0; PROOF_CLAIM_LENGTH];
            claim[..32].copy_from_slice(alloy_primitives::keccak256(key).as_slice());
            tx.frames[0].data = Bytes::copy_from_slice(&claim);
            tx.nonce += 1;
            let mut message = [0; MESSAGE_LEN];
            message[..32].copy_from_slice(tx.signature_hash().as_slice());
            let mut witness = key.to_vec();
            witness.extend(lean_sphincs::sign(&[seed; SECRET_KEY_LEN], &message).to_bytes());
            witnesses.insert(tx.tx_hash(), witness);
            batch.transactions.push(tx.encoded_2718().into());
        }
        let mut out = vec![];
        assert!(
            PqBatch::encode_with(std::slice::from_ref(&batch), &cfg, &mut out, |_| None).is_err()
        );
        let last = tx.tx_hash();
        let invalid = PqBatch::encode_with(std::slice::from_ref(&batch), &cfg, &mut out, |hash| {
            let mut witness = witnesses.get(&hash)?.clone();
            if hash == last {
                witness[PUB_KEY_SIZE] ^= 1;
            }
            Some(witness)
        });
        assert!(invalid.is_err());
        assert!(out.is_empty());
        PqBatch::encode_with(std::slice::from_ref(&batch), &cfg, &mut out, |hash| {
            witnesses.get(&hash).cloned()
        })
        .unwrap();
        for witness in witnesses.values() {
            assert!(!out.windows(SIG_SIZE).any(|w| w == &witness[PUB_KEY_SIZE..]));
        }
        let wire = Bytes::decode(&mut out.as_slice()).unwrap();
        let decode = |bytes: &[u8], cfg: &RollupConfig| PqBatch::decode_group(bytes, cfg);
        let offset = 2 + batch.length();
        let proof = offset + 2 * PUB_KEY_SIZE;
        for index in [offset, proof, wire.len() - 1] {
            let mut invalid = wire.to_vec();
            invalid[index] ^= 1;
            assert!(decode(&invalid, &cfg).is_err());
        }
        assert!(decode(&wire[..proof], &cfg).is_err());
        let mut trailing = wire.to_vec();
        trailing.push(0);
        assert!(decode(&trailing, &cfg).is_err());
        cfg.upgrades.base.zenith = Some(1);
        assert!(decode(&wire, &cfg).is_err());
        cfg.upgrades.base.zenith = Some(0);
        assert!(!PqAuth::permits(&tx));
        assert_eq!(decode(&wire, &cfg).unwrap(), [batch.clone()]);
        assert!(PqAuth::permits(&tx));
        let mut legacy = vec![PqBatch::TAG];
        legacy.extend_from_slice(&wire[2..]);
        assert_eq!(
            Batch::decode(&mut legacy.as_slice(), &cfg).unwrap(),
            Batch::Single(batch.clone())
        );
        for count in [0, 2, 129] {
            let mut invalid = wire.to_vec();
            invalid[1] = count;
            assert!(decode(&invalid, &cfg).is_err());
        }
        let mut reader = BatchReader::new(Vec::new(), out.len(), true);
        reader.decompressed = out.clone();
        reader.decompressed.push(0);
        assert!(reader.next_batch_strict(&cfg).is_err());
        assert_eq!(reader.cursor, 0);
        let mut ordinary = vec![0];
        batch.encode(&mut ordinary);
        assert!(Batch::decode(&mut ordinary.as_slice(), &cfg).is_err());
        tx.nonce += 1;
        assert!(!PqAuth::permits(&tx));
        tx.frames[0].target = SECP256K1_VERIFIER.into();
        assert!(!PqAuth::permits(&tx));
    }
}
