//! Preimage oracles for capturing a witness on the host and proving from it in the enclave.

use std::{
    collections::HashMap,
    fmt,
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use alloy_primitives::keccak256;
use async_trait::async_trait;
use base_proof_preimage::{
    FlushableCache, HintWriterClient, PreimageKey, PreimageKeyType, PreimageOracleClient,
    WitnessOracle,
    errors::{PreimageOracleError, PreimageOracleResult, WitnessOracleResult},
};
use parking_lot::RwLock;
use sha2::Digest;

use crate::NitroError;

/// HashMap-backed witness oracle for host-side witness capture.
///
/// Collects the preimages read while the host runs the proof program, through
/// [`WitnessOracle`]. The enclave proves from the captured preimages through
/// [`ProofOracle`], never through this type.
#[derive(Clone)]
pub struct Oracle {
    preimages: Arc<RwLock<HashMap<PreimageKey, Vec<u8>>>>,
}

impl Oracle {
    /// Construct an empty [`Oracle`] for witness capture.
    pub fn empty() -> Self {
        Self { preimages: Arc::new(RwLock::new(HashMap::new())) }
    }

    /// Consume the oracle and return all captured preimages.
    ///
    /// Returns an error if other references to the internal preimage map still
    /// exist. This is only valid after [`Host::build_witness`] has returned the
    /// owned oracle and all internal clones have been dropped.
    pub fn into_preimages(self) -> crate::Result<Vec<(PreimageKey, Vec<u8>)>> {
        Arc::try_unwrap(self.preimages)
            .map(|lock| lock.into_inner().into_iter().collect())
            .map_err(|_| NitroError::Internal("oracle still has outstanding references".into()))
    }
}

impl fmt::Debug for Oracle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let preimages = self.preimages.read();
        let total_bytes: usize = preimages.values().map(Vec::len).sum();
        f.debug_struct("Oracle")
            .field("keys", &preimages.len())
            .field("total_bytes", &total_bytes)
            .finish()
    }
}

impl WitnessOracle for Oracle {
    fn insert_preimage(&self, key: PreimageKey, value: &[u8]) -> WitnessOracleResult<()> {
        self.preimages.write().insert(key, value.to_vec());
        Ok(())
    }

    fn finalize(&self) -> WitnessOracleResult<()> {
        Ok(())
    }

    fn preimage_count(&self) -> WitnessOracleResult<usize> {
        Ok(self.preimages.read().len())
    }
}

/// Read-only preimage oracle that serves a closed witness to the proof program in the enclave.
///
/// Shared derivation code treats some oracle errors as protocol outcomes. For example, span batch
/// validation marks a batch undecided when its parent or overlapped L2 blocks cannot be read, and
/// the batch stream then drops it. The host chooses which preimages the witness contains, so a
/// recoverable miss would let it choose those outcomes. A missing non-local key therefore still
/// returns [`PreimageOracleError::KeyNotFound`] to the reader, but the oracle records it, and
/// [`Self::run`], the only way to use the oracle, fails the proof so nothing is signed.
///
/// Missing local keys are not recorded. Local keys carry boot inputs rather than chain data, and
/// `BootInfo::get_optional_local` relies on the error to apply defaults for optional boot fields.
///
/// [`HintWriterClient`] and [`FlushableCache`] are no-ops because the enclave neither routes hints
/// nor manages an external cache.
#[derive(Clone)]
pub struct ProofOracle {
    preimages: Arc<HashMap<PreimageKey, Vec<u8>>>,
    missing: Arc<OnceLock<PreimageKey>>,
    cancelled: Arc<AtomicBool>,
}

impl ProofOracle {
    /// Run `program` against an oracle serving `preimages`, and return its output only if the
    /// witness held every non-local preimage the program read.
    ///
    /// Every preimage with a hash-based key type (Keccak256, Sha256) is verified against its key
    /// before the program runs. A missing preimage fails the run even when the program returns
    /// `Ok`, and takes precedence over a program error, which the miss may have caused. The run
    /// also fails if the program lets a clone of the oracle outlive it, since reads through that
    /// clone would escape the check.
    pub async fn run<T, F, Fut>(
        preimages: impl IntoIterator<Item = (PreimageKey, Vec<u8>)>,
        program: F,
    ) -> crate::Result<T>
    where
        F: FnOnce(Self) -> Fut,
        Fut: Future<Output = crate::Result<T>>,
    {
        Self::run_cancellable(preimages, Arc::new(AtomicBool::new(false)), program).await
    }

    /// Like [`Self::run`], but cooperatively aborts preimage validation and reads once
    /// `cancelled` becomes `true`.
    pub async fn run_cancellable<T, F, Fut>(
        preimages: impl IntoIterator<Item = (PreimageKey, Vec<u8>)>,
        cancelled: Arc<AtomicBool>,
        program: F,
    ) -> crate::Result<T>
    where
        F: FnOnce(Self) -> Fut,
        Fut: Future<Output = crate::Result<T>>,
    {
        let preimages: HashMap<PreimageKey, Vec<u8>> = preimages.into_iter().collect();
        Self::check_preimages(&preimages, &cancelled)?;
        let oracle =
            Self { preimages: Arc::new(preimages), missing: Arc::new(OnceLock::new()), cancelled };

        let output = program(oracle.clone()).await;
        let missing = Arc::try_unwrap(oracle.missing).map_err(|_| {
            NitroError::Internal("proof oracle still has outstanding references".into())
        })?;
        if oracle.cancelled.load(Ordering::Relaxed) {
            return Err(NitroError::Cancelled);
        }
        if let Some(key) = missing.into_inner() {
            return Err(NitroError::MissingPreimage(key));
        }
        output
    }

    /// Verify that a preimage's content matches its key for hash-based key types.
    ///
    /// For [`PreimageKeyType::Keccak256`] keys the keccak256 digest of `value`
    /// must produce a key equal to `key`. For [`PreimageKeyType::Sha256`] keys
    /// the SHA-256 digest is checked instead. Local and `GlobalGeneric` keys are
    /// context-dependent and cannot be verified by hash, so they are accepted
    /// without validation.
    ///
    /// Blob and Precompile keys use composite hashing schemes that cannot be
    /// validated with the value alone, so they are also accepted as-is.
    fn check_preimage(key: &PreimageKey, value: &[u8]) -> crate::Result<()> {
        let expected_hash: Option<[u8; 32]> = match key.key_type() {
            PreimageKeyType::Keccak256 => Some(keccak256(value).0),
            PreimageKeyType::Sha256 => Some(sha2::Sha256::digest(value).into()),
            // Blob keys are `keccak256(commitment ++ z)` and precompile keys are
            // `keccak256(address ++ input)` — neither can be re-derived from the
            // stored value alone, so we skip verifying them here and instead verify them
            // during derivation.
            PreimageKeyType::Local
            | PreimageKeyType::GlobalGeneric
            | PreimageKeyType::Blob
            | PreimageKeyType::Precompile => None,
        };

        if let Some(hash) = expected_hash
            && key != &PreimageKey::new(hash, key.key_type())
        {
            return Err(NitroError::InvalidPreimage(*key));
        }
        Ok(())
    }

    fn check_preimages(
        preimages: &HashMap<PreimageKey, Vec<u8>>,
        cancelled: &AtomicBool,
    ) -> crate::Result<()> {
        for (key, value) in preimages {
            if cancelled.load(Ordering::Relaxed) {
                return Err(NitroError::Cancelled);
            }
            Self::check_preimage(key, value)?;
        }
        Ok(())
    }

    fn preimage(&self, key: PreimageKey) -> PreimageOracleResult<&[u8]> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(PreimageOracleError::Other("proof cancelled".into()));
        }
        if let Some(value) = self.preimages.get(&key) {
            return Ok(value);
        }
        if key.key_type() != PreimageKeyType::Local {
            let _ = self.missing.set(key);
        }
        Err(PreimageOracleError::KeyNotFound)
    }
}

impl fmt::Debug for ProofOracle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let total_bytes: usize = self.preimages.values().map(Vec::len).sum();
        f.debug_struct("ProofOracle")
            .field("keys", &self.preimages.len())
            .field("total_bytes", &total_bytes)
            .field("missing", &self.missing.get())
            .finish()
    }
}

#[async_trait]
impl PreimageOracleClient for ProofOracle {
    async fn get(&self, key: PreimageKey) -> PreimageOracleResult<Vec<u8>> {
        self.preimage(key).map(<[u8]>::to_vec)
    }

    async fn get_exact(&self, key: PreimageKey, buf: &mut [u8]) -> PreimageOracleResult<()> {
        let value = self.preimage(key)?;
        if value.len() != buf.len() {
            return Err(PreimageOracleError::BufferLengthMismatch(buf.len(), value.len()));
        }
        buf.copy_from_slice(value);
        Ok(())
    }
}

#[async_trait]
impl HintWriterClient for ProofOracle {
    async fn write(&self, _hint: &str) -> PreimageOracleResult<()> {
        Ok(())
    }
}

impl FlushableCache for ProofOracle {
    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::{EMPTY_ROOT_HASH, Header};
    use alloy_eips::BlockNumHash;
    use alloy_primitives::{B256, FixedBytes, keccak256};
    use base_common_genesis::{ChainGenesis, RollupConfig, UpgradeConfig};
    use base_proof::{OracleL2ChainProvider, block_on};
    use base_proof_preimage::PreimageKeyType;
    use base_protocol::{BatchValidity, BlockInfo, L2BlockInfo, SpanBatch, SpanBatchElement};
    use sha2::Digest;

    use super::*;

    /// Runs a program that reads nothing, so only preimage validation can fail.
    fn run_empty(preimages: Vec<(PreimageKey, Vec<u8>)>) -> crate::Result<()> {
        block_on(ProofOracle::run(preimages, |_| async { Ok(()) }))
    }

    #[test]
    fn run_serves_local_preimage() {
        let key = PreimageKey::new([1u8; 32], PreimageKeyType::Local);
        let value = vec![0xAB; 128];

        let read = block_on(ProofOracle::run(vec![(key, value.clone())], |oracle| async move {
            Ok(oracle.get(key).await.unwrap())
        }));
        assert_eq!(read.unwrap(), value);
    }

    #[test]
    fn run_accepts_valid_keccak256() {
        let value = b"hello world";
        let digest = keccak256(value).0;
        let key = PreimageKey::new(digest, PreimageKeyType::Keccak256);

        assert!(run_empty(vec![(key, value.to_vec())]).is_ok());
    }

    #[test]
    fn run_accepts_valid_sha256() {
        let value = b"hello world";
        let digest: [u8; 32] = sha2::Sha256::digest(value).into();
        let key = PreimageKey::new(digest, PreimageKeyType::Sha256);

        assert!(run_empty(vec![(key, value.to_vec())]).is_ok());
    }

    #[test]
    fn run_rejects_invalid_keccak256() {
        let value = b"hello world";
        let wrong_key = PreimageKey::new([0xAA; 32], PreimageKeyType::Keccak256);

        let result = run_empty(vec![(wrong_key, value.to_vec())]);
        assert!(matches!(result, Err(NitroError::InvalidPreimage(_))));
    }

    #[test]
    fn run_rejects_invalid_sha256() {
        let value = b"hello world";
        let wrong_key = PreimageKey::new([0xBB; 32], PreimageKeyType::Sha256);

        let result = run_empty(vec![(wrong_key, value.to_vec())]);
        assert!(matches!(result, Err(NitroError::InvalidPreimage(_))));
    }

    #[test]
    fn run_accepts_local_without_hash_check() {
        let key = PreimageKey::new([0xFF; 32], PreimageKeyType::Local);
        let value = vec![0xDE, 0xAD];

        assert!(run_empty(vec![(key, value)]).is_ok());
    }

    #[test]
    fn run_accepts_global_generic_without_hash_check() {
        let key = PreimageKey::new([0xFF; 32], PreimageKeyType::GlobalGeneric);
        let value = vec![0xBE, 0xEF];

        assert!(run_empty(vec![(key, value)]).is_ok());
    }

    #[test]
    fn missing_local_key_remains_recoverable_for_optional_boot_fields() {
        let result = block_on(ProofOracle::run([], |oracle| async move {
            assert!(matches!(
                oracle.get(PreimageKey::new_local(1)).await,
                Err(PreimageOracleError::KeyNotFound)
            ));
            Ok(())
        }));

        result.unwrap();
    }

    #[test]
    fn missing_non_local_key_fails_run_that_recovered_from_it() {
        let first = PreimageKey::new_keccak256([0x22; 32]);
        let second = PreimageKey::new([0x33; 32], PreimageKeyType::Blob);

        let result = block_on(ProofOracle::run([], |oracle| async move {
            assert!(matches!(oracle.get(first).await, Err(PreimageOracleError::KeyNotFound)));
            assert!(matches!(
                oracle.get_exact(second, &mut [0u8; 32]).await,
                Err(PreimageOracleError::KeyNotFound)
            ));
            Ok(())
        }));

        assert!(matches!(result, Err(NitroError::MissingPreimage(key)) if key == first));
    }

    #[test]
    fn missing_non_local_key_takes_precedence_over_program_error() {
        let key = PreimageKey::new_keccak256([0x22; 32]);

        let result = block_on(ProofOracle::run([], |oracle| async move {
            oracle.get(key).await.map_err(|e| NitroError::ProofPipeline(e.to_string()))
        }));

        assert!(matches!(result, Err(NitroError::MissingPreimage(missing)) if missing == key));
    }

    #[test]
    fn oracle_outliving_the_program_fails_run() {
        let result = block_on(ProofOracle::run([], |oracle| async move { Ok(oracle) }));

        assert!(matches!(result, Err(NitroError::Internal(_))));
    }

    struct OverlappingSpanBatch {
        witness: Vec<(PreimageKey, Vec<u8>)>,
        parent_header_key: PreimageKey,
        config: RollupConfig,
        l1_origin: BlockInfo,
        safe_head: L2BlockInfo,
        batch: SpanBatch,
    }

    impl OverlappingSpanBatch {
        /// Builds safe head #1 on genesis #0 and a span batch whose first element overlaps the
        /// safe head, so prefix validation must read the genesis header from the witness.
        fn new(withhold_parent_header: bool) -> Self {
            let l1_origin = BlockInfo {
                hash: B256::repeat_byte(0x11),
                number: 1,
                timestamp: 100,
                ..Default::default()
            };
            let parent = Header { number: 0, timestamp: 100, ..Default::default() };
            let parent_hash = parent.hash_slow();
            let parent_header_key = PreimageKey::new_keccak256(*parent_hash);
            let safe_head = Header { number: 1, timestamp: 102, parent_hash, ..Default::default() };
            let safe_head_hash = safe_head.hash_slow();

            let mut witness = vec![
                (PreimageKey::new_keccak256(*EMPTY_ROOT_HASH), vec![0x80]),
                (PreimageKey::new_keccak256(*safe_head_hash), alloy_rlp::encode(&safe_head)),
            ];
            if !withhold_parent_header {
                witness.push((parent_header_key, alloy_rlp::encode(&parent)));
            }

            let config = RollupConfig {
                block_time: 2,
                seq_window_size: 100,
                genesis: ChainGenesis {
                    l1: BlockNumHash { number: 1, hash: l1_origin.hash },
                    l2: BlockNumHash { number: 0, hash: parent_hash },
                    l2_time: 100,
                    ..Default::default()
                },
                upgrades: UpgradeConfig {
                    delta_time: Some(0),
                    holocene_time: Some(0),
                    ..Default::default()
                },
                ..Default::default()
            };

            Self {
                witness,
                parent_header_key,
                config,
                l1_origin,
                safe_head: L2BlockInfo {
                    block_info: BlockInfo {
                        hash: safe_head_hash,
                        number: 1,
                        parent_hash,
                        timestamp: 102,
                    },
                    l1_origin: l1_origin.id(),
                    seq_num: 1,
                },
                batch: SpanBatch {
                    parent_check: FixedBytes::from_slice(&parent_hash[..20]),
                    l1_origin_check: FixedBytes::from_slice(&l1_origin.hash[..20]),
                    batches: vec![
                        SpanBatchElement { epoch_num: 1, timestamp: 102, transactions: vec![] },
                        SpanBatchElement { epoch_num: 1, timestamp: 104, transactions: vec![] },
                    ],
                    ..Default::default()
                },
            }
        }

        /// Checks the batch prefix inside [`ProofOracle::run`], as the enclave's prove path
        /// does. Returns the validity derivation decided and the result of the run.
        fn check_prefix_through_proof_oracle(self) -> (BatchValidity, crate::Result<()>) {
            let Self { witness, config, l1_origin, safe_head, batch, .. } = self;
            let mut validity = None;
            let decided = &mut validity;
            let result = block_on(ProofOracle::run(witness, |oracle| async move {
                let config = Arc::new(config);
                let mut provider = OracleL2ChainProvider::new(
                    safe_head.block_info.hash,
                    Arc::clone(&config),
                    Arc::new(oracle),
                );
                let (batch_validity, _) = batch
                    .check_batch_prefix(&config, &[l1_origin], safe_head, &l1_origin, &mut provider)
                    .await;
                *decided = Some(batch_validity);
                Ok(())
            }));
            (validity.unwrap(), result)
        }
    }

    #[test]
    fn complete_witness_accepts_overlapping_span_batch() {
        let (validity, result) =
            OverlappingSpanBatch::new(false).check_prefix_through_proof_oracle();

        assert_eq!(validity, BatchValidity::Accept);
        result.unwrap();
    }

    #[test]
    fn missing_witness_preimage_fails_proof_even_when_derivation_drops_the_batch() {
        let fixture = OverlappingSpanBatch::new(true);
        let parent_header_key = fixture.parent_header_key;
        let (validity, result) = fixture.check_prefix_through_proof_oracle();

        // Derivation swallows the miss, drops the span batch, and the program returns `Ok`.
        assert_eq!(validity, BatchValidity::Undecided);
        assert!(matches!(
            result,
            Err(NitroError::MissingPreimage(key)) if key == parent_header_key
        ));
    }

    #[test]
    fn run_cancellable_stops_during_preimage_validation_when_cancelled() {
        let key = PreimageKey::new([1u8; 32], PreimageKeyType::Keccak256);
        let cancelled = Arc::new(AtomicBool::new(true));
        let result = block_on(ProofOracle::run_cancellable(
            vec![(key, b"not matching hash".to_vec())],
            cancelled,
            |_| async { Ok(()) },
        ));
        assert!(matches!(result, Err(NitroError::Cancelled)));
    }

    #[test]
    fn run_cancellable_aborts_on_preimage_read_when_cancelled() {
        let key = PreimageKey::new([2u8; 32], PreimageKeyType::Local);
        let cancelled = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancelled);
        let result = block_on(ProofOracle::run_cancellable(
            vec![(key, vec![0xAB; 8])],
            cancelled,
            |oracle| async move {
                trigger.store(true, Ordering::Relaxed);
                let _ = oracle.get(key).await;
                Ok(())
            },
        ));
        assert!(matches!(result, Err(NitroError::Cancelled)));
    }
}
