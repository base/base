//! Verified detached authorizations for compact local-devnet frames.

use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    sync::{LazyLock, RwLock},
};

use aggregation::{AggregateClaims, AggregateProof, LeanSphincsClaim};
use alloy_consensus::TxEip8141;
use alloy_eips::eip8141::{
    FrameMode, LEANSPHINCS_VERIFIER, PROOF_CLAIM_LENGTH, is_protocol_verifier,
};
use alloy_primitives::{B256, keccak256};
use lean_sphincs::{
    LeanSphincsPublicKey, LeanSphincsSignature, MESSAGE_LEN, PUB_KEY_SIZE, SIG_SIZE,
};

// Unified CL/EL only. Never let a caller insert an unchecked transaction hash.
static INGRESS: LazyLock<RwLock<PqAuth>> = LazyLock::new(Default::default);
static DERIVED: LazyLock<RwLock<PqAuth>> = LazyLock::new(Default::default);

/// The compact signing domain is the actual EIP-8141 zero-length witness encoding.
#[derive(Debug, Default)]
pub struct PqAuth {
    ids: HashSet<B256>,
    order: VecDeque<B256>,
}

impl PqAuth {
    // Bound the two caches independently. Never use an untrusted batch timestamp for eviction.
    fn remember(&mut self, id: B256) {
        const CAPACITY: usize = 262_144;
        if self.ids.insert(id) {
            self.order.push_back(id);
            if self.order.len() > CAPACITY
                && let Some(oldest) = self.order.pop_front()
            {
                self.ids.remove(&oldest);
            }
        }
    }

    /// Local devnet chain only.
    pub const CHAIN: u64 = 84_538_453;
    /// Maximum detached claims per single transaction.
    pub const MAX_TX_CLAIMS: usize = 256;
    /// Maximum claims per aggregate.
    pub const MAX: usize = 4096;
    /// Maximum serialized aggregate length.
    pub const MAX_BYTES: usize = 512 * 1024;

    /// Detached records follow the leading proof prefix, skipping inline witnesses.
    pub fn detached(tx: &TxEip8141) -> impl Iterator<Item = B256> + '_ {
        tx.frames
            .iter()
            .take_while(|f| f.mode == FrameMode::Proof)
            .filter(|f| {
                f.target_address() == Some(LEANSPHINCS_VERIFIER)
                    && f.data.len() == PROOF_CLAIM_LENGTH
                    && f.data[32..] == [0; 32]
            })
            .map(|f| B256::from_slice(&f.data[..32]))
    }

    /// Allow inline proofs, but every native placeholder must be a distinct implicit PQ claim.
    pub fn compact(tx: &TxEip8141) -> bool {
        if tx.chain_id != Self::CHAIN
            || !tx.blob_versioned_hashes.is_empty()
            || tx.validate().is_err()
        {
            return false;
        }
        let mut keys = BTreeSet::new();
        for key in Self::detached(tx) {
            if !keys.insert(key) || keys.len() > Self::MAX_TX_CLAIMS {
                return false;
            }
        }
        !keys.is_empty()
            && keys.len()
                == tx
                    .frames
                    .iter()
                    .filter(|f| {
                        f.mode == FrameMode::Proof
                            && f.data.len() == PROOF_CLAIM_LENGTH
                            && is_protocol_verifier(f.resolved_target(tx.sender))
                    })
                    .count()
    }

    /// Ordered (key commitment, signing hash) pairs. Hash each transaction only once.
    pub fn bindings(txs: &[TxEip8141]) -> Option<Vec<(B256, B256)>> {
        if !(1..=Self::MAX).contains(&txs.len()) {
            return None;
        }
        let mut bindings = Vec::with_capacity(txs.len());
        for tx in txs {
            if !Self::compact(tx) {
                return None;
            }
            let hash = tx.signature_hash();
            for key in Self::detached(tx) {
                if bindings.len() == Self::MAX {
                    return None;
                }
                bindings.push((key, hash));
            }
        }
        Some(bindings)
    }

    /// Check every empty native proof, including implicit targets and non-PQ verifiers.
    pub fn permits(tx: &TxEip8141) -> bool {
        if !tx.frames.iter().any(|f| {
            f.mode == FrameMode::Proof
                && f.data.len() == PROOF_CLAIM_LENGTH
                && is_protocol_verifier(f.resolved_target(tx.sender))
        }) {
            return true;
        }
        if !Self::compact(tx) {
            return false;
        }
        let id = tx.tx_hash();
        [&DERIVED, &INGRESS]
            .iter()
            .any(|cache| cache.read().is_ok_and(|auth| auth.ids.contains(&id)))
    }

    /// Bind a public key to the signed claim and derive the exact guest input.
    pub fn claim(
        (commitment, hash): (B256, B256),
        pk: &[u8; PUB_KEY_SIZE],
    ) -> Option<LeanSphincsClaim> {
        if keccak256(pk) != commitment {
            return None;
        }
        let mut message = [0; MESSAGE_LEN];
        message[..32].copy_from_slice(hash.as_slice());
        Some((LeanSphincsPublicKey::from_bytes(pk), message))
    }

    /// Authenticate a complete sidecar set before authorizing any of its transactions.
    pub fn verify_sidecars(txs: &[TxEip8141], records: &[u8]) -> bool {
        const SIZE: usize = PUB_KEY_SIZE + SIG_SIZE;
        let Some(bindings) = Self::bindings(txs) else { return false };
        if records.len() != bindings.len() * SIZE {
            return false;
        }
        for (binding, record) in bindings.into_iter().zip(records.as_chunks::<SIZE>().0) {
            let Some((pk, sig)) = record.split_first_chunk::<PUB_KEY_SIZE>() else { return false };
            let Some((key, message)) = Self::claim(binding, pk) else { return false };
            let Ok(sig) = sig.try_into() else { return false };
            if !lean_sphincs::verify(&key, &message, &LeanSphincsSignature::from_bytes(sig)) {
                return false;
            }
        }
        let Ok(mut verified) = INGRESS.write() else { return false };
        for tx in txs {
            verified.remember(tx.tx_hash());
        }
        true
    }

    /// Authenticate all claims together. No state is published until verification succeeds.
    pub fn verify_set(txs: &[TxEip8141], keys: &[[u8; PUB_KEY_SIZE]], proof: &[u8]) -> bool {
        let Some(bindings) = Self::bindings(txs) else { return false };
        if keys.len() != bindings.len() || proof.len() > Self::MAX_BYTES {
            return false;
        }
        let Some(mut claims) = bindings
            .into_iter()
            .zip(keys)
            .map(|(binding, pk)| Self::claim(binding, pk))
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        claims.sort_unstable();
        if claims.windows(2).any(|w| w[0] == w[1]) {
            return false;
        }
        let expected = AggregateClaims { lean_sphincs: claims, ..Default::default() };
        if !AggregateProof::from_bytes(proof).is_some_and(|p| p.verify(&expected)) {
            return false;
        }
        let Ok(mut verified) = DERIVED.write() else {
            return false;
        };
        for tx in txs {
            verified.remember(tx.tx_hash());
        }
        true
    }
}
