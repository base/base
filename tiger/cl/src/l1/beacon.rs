//! The beacon API client for blobs, as base-consensus's `OnlineBeaconClient`: the slot duration
//! from `/eth/v1/config/spec`, the genesis time from `/eth/v1/beacon/genesis`, and blobs from
//! `/eth/v1/beacon/blobs/{slot}?versioned_hashes=...` (the endpoint that serves blobs after
//! PeerDAS), each checked against its versioned hash with a KZG commitment.

use std::collections::HashMap;

use alloy_eips::eip4844::Blob;
use alloy_primitives::{B256, hex};
use serde::Deserialize;
use serde_json::Value;

use crate::http::Http;

/// An error from the beacon API, in the cases base-consensus's beacon client distinguishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeaconError {
    /// The request failed, or the answer was an error status or unreadable.
    Http(String),
    /// The beacon node answered 404 for the slot: it was missed or orphaned, and its blobs will
    /// never be available.
    SlotNotFound(u64),
    /// No returned blob has this versioned hash.
    BlobNotFound(String),
    /// A returned blob is not a valid blob.
    Kzg(String),
}

impl std::fmt::Display for BeaconError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(error) => write!(f, "HTTP request failed: {error}"),
            Self::SlotNotFound(slot) => write!(f, "Beacon slot not found (HTTP 404) for slot {slot}"),
            Self::BlobNotFound(hash) => write!(f, "Blob hash not found in beacon response: {hash}"),
            Self::Kzg(error) => write!(f, "KZG error: {error}"),
        }
    }
}

#[derive(Deserialize)]
struct Blobs<'a> {
    #[serde(borrow)]
    data: Vec<&'a str>,
}

/// The beacon API. Clones share their connections.
#[derive(Debug, Clone)]
pub struct Beacon {
    http: Http,
}

impl Beacon {
    pub(crate) const fn new(http: Http) -> Self {
        Self { http }
    }

    /// The beacon chain's genesis time, in seconds.
    pub fn genesis_time(&self) -> Result<u64, BeaconError> {
        let reply = self.get_json("/eth/v1/beacon/genesis")?;
        quantity(&reply["data"]["genesis_time"])
            .ok_or_else(|| BeaconError::Http(format!("genesis: reply {reply}")))
    }

    /// The duration of a slot, in seconds.
    pub fn seconds_per_slot(&self) -> Result<u64, BeaconError> {
        let reply = self.get_json("/eth/v1/config/spec")?;
        quantity(&reply["data"]["SECONDS_PER_SLOT"])
            .ok_or_else(|| BeaconError::Http(format!("spec: reply {reply}")))
    }

    /// The blobs with versioned hashes `hashes` from the beacon block at `slot`, in the order of
    /// `hashes`. Each returned blob is matched to a hash by recomputing its KZG commitment.
    pub fn blobs(&self, slot: u64, hashes: &[B256]) -> Result<Vec<Box<Blob>>, BeaconError> {
        assert!(!hashes.is_empty());
        let query: Vec<String> = hashes.iter().map(ToString::to_string).collect();
        let path = format!("/eth/v1/beacon/blobs/{slot}?versioned_hashes={}", query.join(","));
        let response = self.http.get(&path).map_err(|error| BeaconError::Http(error.to_string()))?;
        if response.status == 404 {
            return Err(BeaconError::SlotNotFound(slot));
        }
        if !(200..300).contains(&response.status) {
            return Err(BeaconError::Http(format!("HTTP status {} for {path}", response.status)));
        }
        let blobs: Blobs<'_> = serde_json::from_slice(&response.body)
            .map_err(|error| BeaconError::Http(format!("blobs: {error}")))?;
        let mut decoded = Vec::with_capacity(blobs.data.len());
        for text in blobs.data {
            let mut blob = Box::new(Blob::ZERO);
            hex::decode_to_slice(text, blob.as_mut_slice())
                .map_err(|error| BeaconError::Http(format!("blob: {error}")))?;
            decoded.push(blob);
        }
        let versioned = versioned_hashes(&decoded)?;
        let by_hash: HashMap<B256, Box<Blob>> = versioned.into_iter().zip(decoded).collect();
        hashes
            .iter()
            .map(|hash| {
                by_hash.get(hash).cloned().ok_or_else(|| BeaconError::BlobNotFound(hash.to_string()))
            })
            .collect()
    }

    fn get_json(&self, path: &str) -> Result<Value, BeaconError> {
        let response = self.http.get(path).map_err(|error| BeaconError::Http(error.to_string()))?;
        serde_json::from_slice(&response.body)
            .map_err(|error| BeaconError::Http(format!("{path}: HTTP status {}: {error}", response.status)))
    }
}

/// A number the beacon API writes as a decimal or `0x` hex string (or a JSON number).
fn quantity(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => match text.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).ok(),
            None => text.parse().ok(),
        },
        _ => None,
    }
}

/// The versioned hashes of `blobs`, computed on up to one thread per blob: a commitment takes
/// about 50 ms, and a batcher's L1 block carries several blobs, so at the chain tip this is most
/// of the time between an L1 block and its batches.
fn versioned_hashes(blobs: &[Box<Blob>]) -> Result<Vec<B256>, BeaconError> {
    let threads = std::thread::available_parallelism().map_or(1, usize::from).clamp(1, MAX_KZG_THREADS);
    if blobs.len() <= 1 || threads == 1 {
        return blobs.iter().map(|blob| blob_versioned_hash(blob)).collect();
    }
    let chunk = blobs.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let workers: Vec<_> = blobs
            .chunks(chunk)
            .map(|blobs| scope.spawn(move || blobs.iter().map(|blob| blob_versioned_hash(blob)).collect::<Vec<_>>()))
            .collect();
        workers.into_iter().flat_map(|worker| worker.join().expect("KZG thread")).collect()
    })
}

/// The most threads one blob request computes commitments on.
const MAX_KZG_THREADS: usize = 8;

/// The versioned hash of `blob` (EIP-4844): its KZG commitment's SHA-256 with the first byte set
/// to the version, 1.
pub fn blob_versioned_hash(blob: &Blob) -> Result<B256, BeaconError> {
    let kzg_blob = c_kzg::Blob::from_bytes(blob.as_slice()).map_err(|error| BeaconError::Kzg(error.to_string()))?;
    // No precomputed tables: they speed up cell proofs, not commitments, and cost a second of
    // loading (2.2 s to load the setup without them, 3.1 s with precompute 8).
    let commitment = c_kzg::ethereum_kzg_settings(0)
        .blob_to_kzg_commitment(&kzg_blob)
        .map_err(|error| BeaconError::Kzg(error.to_string()))?;
    let digest = ring::digest::digest(&ring::digest::SHA256, commitment.as_slice());
    let mut hash = B256::from_slice(digest.as_ref());
    hash[0] = 1;
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use alloy_primitives::FixedBytes;

    use super::*;

    /// base-consensus's own vector for a blob of all ones.
    #[test]
    fn versioned_hash_of_a_blob() {
        let blob: Blob = FixedBytes::repeat_byte(1);
        let expected: B256 = "0x016c357b8b3a6b3fd82386e7bebf77143d537cdb1c856509661c412602306a04".parse().unwrap();
        assert_eq!(blob_versioned_hash(&blob).unwrap(), expected);
    }

    #[test]
    fn quantities_in_every_form() {
        assert_eq!(quantity(&"12".into()), Some(12));
        assert_eq!(quantity(&"0xc".into()), Some(12));
        assert_eq!(quantity(&12.into()), Some(12));
        assert_eq!(quantity(&"twelve".into()), None);
    }
}
