//! Output root validation for candidate dispute games.
//!
//! The [`OutputValidator`] verifies both the final output root and intermediate
//! output roots for each [`CandidateGame`]. It fetches L2 block headers and
//! `L2ToL1MessagePasser` storage proofs, recomputes expected output roots using
//! [`OutputRoot`](base_protocol::OutputRoot), and compares them against the
//! onchain claims.

use std::{num::NonZeroU64, sync::Arc};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, keccak256};
use alloy_trie::{Nibbles, TrieAccount, proof::verify_proof};
use base_common_consensus::Predeploys;
use base_proof_rpc::{L2Provider, RpcError};
use base_protocol::OutputRoot;
use futures::stream::{self, StreamExt};
use thiserror::Error;
use tracing::{info, warn};

use crate::ChallengerMetrics;

/// Errors that can occur during output root validation.
#[derive(Debug, Error)]
pub enum ValidatorError {
    /// The requested L2 block has not been produced yet.
    #[error("L2 block {block_number} is not yet available")]
    BlockNotAvailable {
        /// The block number that was requested.
        block_number: u64,
    },

    /// The RPC header hash does not match the computed consensus header hash.
    #[error(
        "header hash mismatch at block {block_number}: rpc={rpc_hash}, computed={computed_hash}"
    )]
    HeaderHashMismatch {
        /// The block number where the mismatch occurred.
        block_number: u64,
        /// The hash returned by the RPC node.
        rpc_hash: B256,
        /// The hash computed from the consensus header.
        computed_hash: B256,
    },

    /// The block range is degenerate (`starting_block_number >= l2_block_number`).
    #[error(
        "invalid block range: starting block {starting_block_number} >= end block {l2_block_number}"
    )]
    InvalidBlockRange {
        /// The starting block number.
        starting_block_number: u64,
        /// The end block (L2 block number).
        l2_block_number: u64,
    },

    /// The block span is not a multiple of `intermediate_block_interval`.
    #[error(
        "unaligned block span: ({l2_block_number} - {starting_block_number}) is not divisible by interval {intermediate_block_interval}"
    )]
    UnalignedBlockSpan {
        /// The starting block number.
        starting_block_number: u64,
        /// The end block (L2 block number).
        l2_block_number: u64,
        /// The intermediate checkpoint interval.
        intermediate_block_interval: u64,
    },

    /// The last intermediate output root does not match the game's claimed final root.
    #[error(
        "claimed root mismatch: claimed_root={claimed_root}, last_intermediate_root={last_intermediate_root}"
    )]
    ClaimedRootMismatch {
        /// The final output root claimed by the dispute game.
        claimed_root: B256,
        /// The final entry in the intermediate output roots array.
        last_intermediate_root: B256,
    },

    /// The number of intermediate roots does not match the expected checkpoint count.
    #[error("checkpoint count mismatch: expected {expected}, got {actual}")]
    CheckpointCountMismatch {
        /// The expected number of checkpoints.
        expected: usize,
        /// The actual number of intermediate roots provided.
        actual: usize,
    },

    /// Arithmetic overflow in checkpoint calculation (adversarial onchain values).
    #[error("arithmetic overflow in checkpoint calculation at block {block_number}")]
    ArithmeticOverflow {
        /// The block number where the overflow occurred.
        block_number: u64,
    },

    /// Account proof verification against the header state root failed.
    #[error("account proof verification failed at block {block_number}: {reason}")]
    AccountProofFailed {
        /// The block number where the proof verification failed.
        block_number: u64,
        /// The reason the proof verification failed.
        reason: String,
    },

    /// An RPC error occurred while fetching data from the L2 node.
    #[error("L2 RPC error: {0}")]
    Rpc(#[from] RpcError),
}

/// Result of validating a dispute game's output roots.
///
/// For final root validation, `expected_root` is the output root computed from
/// the L2 state. For intermediate root validation, `expected_root` is the
/// computed root at the first failing checkpoint when `is_valid` is `false`, or
/// equal to `claimed_root` when all checkpoints pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationResult {
    /// Whether all validated output roots match their expected values.
    pub is_valid: bool,
    /// The expected output root computed from the L2 state.
    ///
    /// For final root validation this is the root at the game's L2 block. For
    /// intermediate validation this is the computed root at the first invalid
    /// checkpoint, or `claimed_root` when all checkpoints are valid.
    pub expected_root: B256,
    /// The index of the first invalid intermediate root, if any.
    pub invalid_intermediate_index: Option<usize>,
}

/// Parameters for validating intermediate output roots of a dispute game.
#[derive(Debug)]
pub struct IntermediateValidationParams<'a> {
    /// The onchain address of the dispute game proxy contract.
    pub game_address: Address,
    /// The L2 block number at the start of this game's range.
    pub starting_block_number: u64,
    /// The L2 block number at the end of this game's range.
    pub l2_block_number: u64,
    /// The block interval between intermediate output root checkpoints.
    pub intermediate_block_interval: NonZeroU64,
    /// The final output root claimed by this dispute game.
    pub claimed_root: B256,
    /// The intermediate output roots to validate, one per checkpoint.
    pub intermediate_roots: &'a [B256],
}

/// Validates output roots for candidate dispute games.
///
/// Fetches L2 block headers and `L2ToL1MessagePasser` storage proofs to
/// recompute expected output roots and compare them against onchain claims.
pub struct OutputValidator<L2: L2Provider + ?Sized> {
    /// L2 node the expected output roots are computed against.
    pub l2_provider: Arc<L2>,
}

impl<L2: L2Provider + ?Sized> Clone for OutputValidator<L2> {
    fn clone(&self) -> Self {
        Self { l2_provider: Arc::clone(&self.l2_provider) }
    }
}

impl<L2: L2Provider + ?Sized> std::fmt::Debug for OutputValidator<L2> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputValidator").finish_non_exhaustive()
    }
}

impl<L2: L2Provider + ?Sized> OutputValidator<L2> {
    /// Maximum number of intermediate output roots to validate concurrently.
    pub const VALIDATION_CONCURRENCY: usize = 32;

    /// Creates a new output validator.
    pub const fn new(l2_provider: Arc<L2>) -> Self {
        Self { l2_provider }
    }

    /// Computes the expected output root for a given L2 block number.
    ///
    /// Fetches the block header and `L2ToL1MessagePasser` storage proof, then
    /// passes them to [`OutputRoot`]. Verifies that the RPC-provided header
    /// hash matches the hash computed from the consensus header as a
    /// defense-in-depth check against compromised or buggy RPC nodes.
    pub async fn compute_output_root(&self, block_number: u64) -> Result<B256, ValidatorError> {
        let (_, output_root) = self.compute_output_root_with_hash(block_number).await?;
        Ok(output_root)
    }

    /// Computes the output root and block hash for a given L2 block number.
    ///
    /// Also verifies that the RPC-provided header hash matches the hash
    /// computed from the consensus header, guarding against a compromised or
    /// buggy RPC node.
    pub async fn compute_output_root_with_hash(
        &self,
        block_number: u64,
    ) -> Result<(B256, B256), ValidatorError> {
        let rpc_header = self
            .l2_provider
            .header_by_number(BlockNumberOrTag::Number(block_number))
            .await
            .map_err(|e| match &e {
                RpcError::HeaderNotFound(_) | RpcError::BlockNotFound(_) => {
                    ValidatorError::BlockNotAvailable { block_number }
                }
                _ => ValidatorError::Rpc(e),
            })?;

        let rpc_hash = rpc_header.hash;
        let consensus_header = rpc_header.inner;

        // Verify that the RPC-provided hash matches the actual consensus header
        // hash. This guards against a compromised or buggy RPC node returning a
        // header whose hash does not match the inner consensus data.
        let computed_hash = consensus_header.hash_slow();
        if rpc_hash != computed_hash {
            return Err(ValidatorError::HeaderHashMismatch {
                block_number,
                rpc_hash,
                computed_hash,
            });
        }

        let account_result =
            self.l2_provider.get_proof(Predeploys::L2_TO_L1_MESSAGE_PASSER, rpc_hash).await?;

        if account_result.address != Predeploys::L2_TO_L1_MESSAGE_PASSER {
            return Err(ValidatorError::AccountProofFailed {
                block_number,
                reason: format!(
                    "account proof address mismatch: expected {}, got {}",
                    Predeploys::L2_TO_L1_MESSAGE_PASSER,
                    account_result.address
                ),
            });
        }

        let account = TrieAccount {
            nonce: account_result.nonce,
            balance: account_result.balance,
            storage_root: account_result.storage_hash,
            code_hash: account_result.code_hash,
        };
        let key = Nibbles::unpack(keccak256(account_result.address));

        verify_proof(
            consensus_header.state_root,
            key,
            Some(alloy_rlp::encode(account)),
            &account_result.account_proof,
        )
        .map_err(|error| ValidatorError::AccountProofFailed {
            block_number,
            reason: format!("account proof verification failed: {error}"),
        })?;

        let storage_root = account_result.storage_hash;
        let output_root =
            OutputRoot::from_parts(consensus_header.state_root, storage_root, computed_hash).hash();

        Ok((computed_hash, output_root))
    }

    /// Validates output roots at the given checkpoints.
    ///
    /// Returns `Ok(None)` when every checkpoint matches. Returns
    /// `Ok(Some((index, expected_root)))` for the first mismatch.
    /// Records latency, error, and invalid-game metrics internally.
    async fn validate_output_roots(
        &self,
        game_address: Address,
        checkpoints: impl IntoIterator<Item = (u64, B256)>,
    ) -> Result<Option<(usize, B256)>, ValidatorError> {
        let _latency = base_metrics::timed!(ChallengerMetrics::validation_latency_seconds());

        let mut stream = stream::iter(checkpoints.into_iter().enumerate())
            .map(|(idx, (block, claimed_root))| async move {
                (idx, block, claimed_root, self.compute_output_root(block).await)
            })
            .buffered(Self::VALIDATION_CONCURRENCY);

        while let Some((idx, block, claimed_root, result)) = stream.next().await {
            let expected_root = result.inspect_err(|e| {
                ChallengerMetrics::validation_errors_total().increment(1);
                warn!(
                    game = %game_address,
                    block,
                    index = idx,
                    error = %e,
                    "output root computation failed"
                );
            })?;

            if expected_root != claimed_root {
                warn!(
                    game = %game_address,
                    block,
                    index = idx,
                    expected = %expected_root,
                    claimed = %claimed_root,
                    "invalid output root detected"
                );
                ChallengerMetrics::games_invalid_total().increment(1);
                return Ok(Some((idx, expected_root)));
            }
        }

        Ok(None)
    }

    /// Validates one claimed output root at a specific L2 block.
    ///
    /// Fetches the L2 header and `L2ToL1MessagePasser` storage proof at the
    /// provided L2 block number, computes the expected output root, and compares
    /// it against the claimed root.
    pub async fn validate_claimed_root_at_block(
        &self,
        game_address: Address,
        l2_block_number: u64,
        claimed_root: B256,
    ) -> Result<ValidationResult, ValidatorError> {
        info!(game = %game_address, block = l2_block_number, "validating claimed output root");

        let mismatch =
            self.validate_output_roots(game_address, [(l2_block_number, claimed_root)]).await?;
        let (is_valid, expected_root) = match mismatch {
            Some((_, expected)) => (false, expected),
            None => (true, claimed_root),
        };

        Ok(ValidationResult { is_valid, expected_root, invalid_intermediate_index: None })
    }

    /// Validates the intermediate output roots of a candidate dispute game.
    ///
    /// Iterates checkpoint blocks from `starting_block_number + interval` to
    /// `l2_block_number` stepping by `interval`, computes the expected output
    /// root at each checkpoint, and compares them against the onchain
    /// intermediate roots.
    ///
    /// Returns a [`ValidationResult`] where `invalid_intermediate_index`
    /// contains the index of the first mismatched intermediate root, if any.
    ///
    /// Range, alignment, arithmetic, and checkpoint-count invariants are verified before issuing L2
    /// RPC calls. `AggregateVerifier.initializeWithInitData` enforces aligned block spans at game
    /// creation, so short-circuiting before L2 calls cannot skip disputing a valid
    /// `AggregateVerifier` game.
    ///
    /// When every intermediate root matches canonical L2, the validator also checks that the final
    /// intermediate root equals `claimed_root`, returning [`ValidatorError::ClaimedRootMismatch`]
    /// instead of `is_valid: true` if they disagree. Checking this after L2 validation ensures a
    /// game with a wrong intermediate root is still disputed even when `claimed_root` disagrees.
    ///
    /// # Errors
    ///
    /// Returns [`ValidatorError::InvalidBlockRange`] if
    /// `starting_block_number >= l2_block_number` (degenerate block range),
    /// [`ValidatorError::UnalignedBlockSpan`] if the block span is not a
    /// multiple of `intermediate_block_interval`,
    /// [`ValidatorError::CheckpointCountMismatch`] if the provided
    /// `intermediate_roots` length does not match the expected checkpoint count,
    /// [`ValidatorError::ClaimedRootMismatch`] if the last intermediate root
    /// differs from `claimed_root`, or [`ValidatorError::ArithmeticOverflow`] if
    /// checkpoint arithmetic overflows (possible with adversarial onchain values).
    pub async fn validate_intermediate_roots(
        &self,
        params: IntermediateValidationParams<'_>,
    ) -> Result<ValidationResult, ValidatorError> {
        let result = self.validate_intermediate_roots_inner(params).await;
        if let Err(error) = &result
            && let Some(reason) = Self::structural_error_reason(error)
        {
            ChallengerMetrics::structural_validation_errors_total(reason).increment(1);
        }
        result
    }

    async fn validate_intermediate_roots_inner(
        &self,
        params: IntermediateValidationParams<'_>,
    ) -> Result<ValidationResult, ValidatorError> {
        let last_intermediate_root = Self::check_intermediate_params(&params)?;
        let intermediate_block_interval = params.intermediate_block_interval.get();

        info!(
            game = %params.game_address,
            starting_block = params.starting_block_number,
            end_block = params.l2_block_number,
            interval = intermediate_block_interval,
            intermediate_count = params.intermediate_roots.len(),
            "validating intermediate output roots"
        );

        let mut block = params.starting_block_number;
        let checkpoints = params.intermediate_roots.iter().copied().map(move |claimed_root| {
            block += intermediate_block_interval;
            (block, claimed_root)
        });

        let mismatch = self.validate_output_roots(params.game_address, checkpoints).await?;
        if let Some((idx, expected_root)) = mismatch {
            return Ok(ValidationResult {
                is_valid: false,
                expected_root,
                invalid_intermediate_index: Some(idx),
            });
        }

        // Checked after L2 validation so a game with a wrong intermediate root is still disputed
        // rather than failing open on a structural mismatch.
        if last_intermediate_root != params.claimed_root {
            return Err(ValidatorError::ClaimedRootMismatch {
                claimed_root: params.claimed_root,
                last_intermediate_root,
            });
        }

        Ok(ValidationResult {
            is_valid: true,
            expected_root: params.claimed_root,
            invalid_intermediate_index: None,
        })
    }

    /// Validates structural invariants of `params` before L2 RPC calls and returns the final
    /// intermediate root (guaranteed to exist when `span > 0` and divisible by the interval).
    fn check_intermediate_params(
        params: &IntermediateValidationParams<'_>,
    ) -> Result<B256, ValidatorError> {
        let intermediate_block_interval = params.intermediate_block_interval.get();

        if params.starting_block_number >= params.l2_block_number {
            return Err(ValidatorError::InvalidBlockRange {
                starting_block_number: params.starting_block_number,
                l2_block_number: params.l2_block_number,
            });
        }

        // Verify the game span aligns with the checkpoint interval so the last
        // intermediate root lands on `l2_block_number`.
        let span = params.l2_block_number - params.starting_block_number;
        if !span.is_multiple_of(intermediate_block_interval) {
            return Err(ValidatorError::UnalignedBlockSpan {
                starting_block_number: params.starting_block_number,
                l2_block_number: params.l2_block_number,
                intermediate_block_interval,
            });
        }

        let expected_count = usize::try_from(span / intermediate_block_interval).map_err(|_| {
            ValidatorError::ArithmeticOverflow { block_number: params.starting_block_number }
        })?;

        if params.intermediate_roots.len() != expected_count {
            return Err(ValidatorError::CheckpointCountMismatch {
                expected: expected_count,
                actual: params.intermediate_roots.len(),
            });
        }

        let Some(&last_intermediate_root) = params.intermediate_roots.last() else {
            return Err(ValidatorError::CheckpointCountMismatch {
                expected: expected_count,
                actual: 0,
            });
        };

        Ok(last_intermediate_root)
    }

    const fn structural_error_reason(error: &ValidatorError) -> Option<&'static str> {
        match error {
            ValidatorError::InvalidBlockRange { .. } => {
                Some(ChallengerMetrics::STRUCTURAL_ERROR_INVALID_BLOCK_RANGE)
            }
            ValidatorError::UnalignedBlockSpan { .. } => {
                Some(ChallengerMetrics::STRUCTURAL_ERROR_UNALIGNED_BLOCK_SPAN)
            }
            ValidatorError::CheckpointCountMismatch { .. } => {
                Some(ChallengerMetrics::STRUCTURAL_ERROR_CHECKPOINT_COUNT_MISMATCH)
            }
            ValidatorError::ClaimedRootMismatch { .. } => {
                Some(ChallengerMetrics::STRUCTURAL_ERROR_CLAIMED_ROOT_MISMATCH)
            }
            ValidatorError::ArithmeticOverflow { .. } => Some("arithmetic_overflow"),
            ValidatorError::BlockNotAvailable { .. }
            | ValidatorError::HeaderHashMismatch { .. }
            | ValidatorError::AccountProofFailed { .. }
            | ValidatorError::Rpc(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU64, sync::Arc};

    use alloy_consensus::Header as ConsensusHeader;
    use alloy_primitives::{Address, B256};
    use alloy_rpc_types_eth::Header as RpcHeader;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use rstest::rstest;

    use super::*;
    use crate::test_utils::{
        MockL2Provider, build_test_header_and_account, build_test_header_and_account_for_address,
    };

    /// Creates a mock L2 provider with multiple blocks and returns a vec of
    /// expected output roots (one per block).
    fn mock_with_blocks(block_numbers: &[u64]) -> (MockL2Provider, Vec<B256>) {
        let provider = MockL2Provider::default();
        let mut roots = Vec::new();

        for &block_number in block_numbers {
            let storage_hash = B256::repeat_byte(0xBB);
            let (header, account) = build_test_header_and_account(block_number, storage_hash);
            let expected_root =
                OutputRoot::from_parts(header.state_root, storage_hash, header.hash_slow()).hash();

            provider.insert_block(block_number, header, account);
            roots.push(expected_root);
        }

        (provider, roots)
    }

    #[rstest]
    #[case::valid(None, true)]
    #[case::invalid(Some(B256::repeat_byte(0xFF)), false)]
    #[tokio::test]
    async fn test_validate_claimed_root_at_block(
        #[case] wrong_root: Option<B256>,
        #[case] expect_valid: bool,
    ) {
        let (provider, roots) = mock_with_blocks(&[100]);
        let expected_root = roots[0];
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x01);
        let claimed_root = wrong_root.unwrap_or(expected_root);

        let result = validator
            .validate_claimed_root_at_block(game_address, 100, claimed_root)
            .await
            .unwrap();

        assert_eq!(result.is_valid, expect_valid);
        assert_eq!(result.expected_root, expected_root);
        assert_eq!(result.invalid_intermediate_index, None);
    }

    /// Valid intermediate roots: all checkpoints match expected output roots.
    #[tokio::test]
    async fn test_validate_intermediate_roots_valid() {
        // starting_block = 90, l2_block = 100, interval = 5
        // Checkpoint blocks: 95, 100
        let (provider, roots) = mock_with_blocks(&[95, 100]);
        let final_claimed = roots[1];
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x03);

        let result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number: 90,
                l2_block_number: 100,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                claimed_root: final_claimed,
                intermediate_roots: &roots,
            })
            .await
            .unwrap();

        assert!(result.is_valid);
        assert_eq!(result.invalid_intermediate_index, None);
        // When all intermediates are valid, expected_root equals claimed_root
        assert_eq!(result.expected_root, final_claimed);
    }

    /// Invalid intermediate root: the second checkpoint does not match.
    #[tokio::test]
    async fn test_validate_intermediate_roots_invalid() {
        // starting_block = 90, l2_block = 100, interval = 5
        // Checkpoint blocks: 95, 100
        let (provider, mut roots) = mock_with_blocks(&[95, 100]);
        // Save the correct root at block 100 before corrupting
        let correct_root_at_100 = roots[1];
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x04);

        // Corrupt the second intermediate root
        roots[1] = B256::repeat_byte(0xFF);

        let result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number: 90,
                l2_block_number: 100,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                claimed_root: roots[1],
                intermediate_roots: &roots,
            })
            .await
            .unwrap();

        assert!(!result.is_valid);
        assert_eq!(result.invalid_intermediate_index, Some(1));
        // expected_root is the computed root at the first failing checkpoint
        assert_eq!(result.expected_root, correct_root_at_100);
    }

    /// Final root is valid but intermediate root is invalid.
    #[tokio::test]
    async fn test_final_valid_intermediate_invalid() {
        // Block 100 is the final block, block 95 is intermediate checkpoint
        let (provider, roots) = mock_with_blocks(&[95, 100]);
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x05);

        // Final root validation succeeds
        let final_result =
            validator.validate_claimed_root_at_block(game_address, 100, roots[1]).await.unwrap();
        assert!(final_result.is_valid);

        // Intermediate root validation fails (corrupt index 0)
        let mut intermediate_roots = roots.clone();
        intermediate_roots[0] = B256::repeat_byte(0xDD);

        let intermediate_result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number: 90,
                l2_block_number: 100,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                claimed_root: roots[1],
                intermediate_roots: &intermediate_roots,
            })
            .await
            .unwrap();

        assert!(!intermediate_result.is_valid);
        assert_eq!(intermediate_result.invalid_intermediate_index, Some(0));
        // expected_root is the computed root at checkpoint block 95 (the first failing index)
        assert_eq!(intermediate_result.expected_root, roots[0]);
    }

    /// Missing L2 block: returns `ValidatorError::BlockNotAvailable` instead of panicking.
    #[tokio::test]
    async fn test_missing_l2_block() {
        let mut provider = MockL2Provider::default();
        // Mark block 100 as an error block (not yet produced)
        provider.error_blocks.push(100);

        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x06);

        let result = validator.validate_claimed_root_at_block(game_address, 100, B256::ZERO).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, ValidatorError::BlockNotAvailable { block_number: 100 }),
            "expected BlockNotAvailable, got: {err:?}"
        );
    }

    #[rstest]
    #[case::too_few(vec![B256::ZERO], 2, 1)]
    #[case::too_many(vec![B256::ZERO; 3], 2, 3)]
    #[tokio::test]
    async fn test_checkpoint_count_mismatch(
        #[case] intermediate_roots: Vec<B256>,
        #[case] expected: usize,
        #[case] actual: usize,
    ) {
        let provider = MockL2Provider::default();
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x08);

        let result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number: 90,
                l2_block_number: 100,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                claimed_root: B256::ZERO,
                intermediate_roots: &intermediate_roots,
            })
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, ValidatorError::CheckpointCountMismatch { expected: e, actual: a } if e == expected && a == actual),
            "expected CheckpointCountMismatch {{ expected: {expected}, actual: {actual} }}, got: {err:?}"
        );
    }

    /// Rejects a game whose block span is not divisible by `intermediate_block_interval`.
    #[rstest]
    #[case::span_smaller_than_interval(u64::MAX - 1, u64::MAX, NonZeroU64::MAX)]
    #[case::span_not_multiple_of_interval(90, 97, NonZeroU64::new(5).unwrap())]
    #[tokio::test]
    async fn test_unaligned_block_span_rejected(
        #[case] starting_block_number: u64,
        #[case] l2_block_number: u64,
        #[case] intermediate_block_interval: NonZeroU64,
    ) {
        let (provider, _roots) = mock_with_blocks(&[]);
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x0A);

        let result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number,
                l2_block_number,
                intermediate_block_interval,
                claimed_root: B256::ZERO,
                intermediate_roots: &[],
            })
            .await;

        assert!(
            matches!(
                result,
                Err(ValidatorError::UnalignedBlockSpan {
                    starting_block_number: s,
                    l2_block_number: l,
                    intermediate_block_interval: i,
                }) if s == starting_block_number
                    && l == l2_block_number
                    && i == intermediate_block_interval.get()
            ),
            "expected UnalignedBlockSpan, got: {result:?}"
        );
    }

    /// Rejects a game whose last intermediate root disagrees with `claimed_root`.
    #[tokio::test]
    async fn test_claimed_root_mismatch_rejected() {
        let (provider, roots) = mock_with_blocks(&[95, 100]);
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x0B);
        let wrong_claimed = B256::repeat_byte(0xEE);

        let result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number: 90,
                l2_block_number: 100,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                claimed_root: wrong_claimed,
                intermediate_roots: &roots,
            })
            .await;

        assert!(
            matches!(
                result,
                Err(ValidatorError::ClaimedRootMismatch {
                    claimed_root,
                    last_intermediate_root,
                }) if claimed_root == wrong_claimed && last_intermediate_root == roots[1]
            ),
            "expected ClaimedRootMismatch, got: {result:?}"
        );
    }

    /// Reports an invalid intermediate root for dispute even when `claimed_root` disagrees with
    /// the last intermediate root (for example, Anvil-patched E2E games where `rootClaim` stays
    /// canonical while the final intermediate root is corrupted).
    #[rstest]
    #[case::last_root_corrupted_with_canonical_claim(1, None)]
    #[case::earlier_root_corrupted_with_mismatched_claim(0, Some(B256::repeat_byte(0xEE)))]
    #[tokio::test]
    async fn test_invalid_intermediate_root_disputed_despite_claimed_root_mismatch(
        #[case] corrupted_index: usize,
        #[case] claimed_root_override: Option<B256>,
    ) {
        let (provider, roots) = mock_with_blocks(&[95, 100]);
        let mut intermediate_roots = roots.clone();
        intermediate_roots[corrupted_index] = B256::repeat_byte(0xFF);
        let claimed_root = claimed_root_override.unwrap_or(roots[1]);
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x13);

        let result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number: 90,
                l2_block_number: 100,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                claimed_root,
                intermediate_roots: &intermediate_roots,
            })
            .await
            .expect("invalid intermediate root should still be reported for dispute");

        assert!(!result.is_valid);
        assert_eq!(result.invalid_intermediate_index, Some(corrupted_index));
        assert_eq!(result.expected_root, roots[corrupted_index]);
    }

    /// Regression: when the final checkpoint equals `u64::MAX`, the loop should
    /// exit without attempting `checked_add` on the already-collected result.
    #[tokio::test]
    async fn test_no_overflow_when_all_checkpoints_collected() {
        let starting = u64::MAX - 20;
        let l2 = u64::MAX;
        let interval = NonZeroU64::new(10).unwrap();
        // Checkpoints: (u64::MAX - 20) + 10 = u64::MAX - 10, then u64::MAX - 10 + 10 = u64::MAX
        let checkpoint_blocks = [u64::MAX - 10, u64::MAX];

        let (provider, roots) = mock_with_blocks(&checkpoint_blocks);
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x0D);

        let result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number: starting,
                l2_block_number: l2,
                intermediate_block_interval: interval,
                claimed_root: roots[1],
                intermediate_roots: &roots,
            })
            .await;

        let validation = result.expect("should not overflow");
        assert!(validation.is_valid, "all roots should match");
    }

    #[rstest]
    #[case::equal(100, 100)]
    #[case::greater(200, 100)]
    #[tokio::test]
    async fn test_starting_block_gte_l2_block(
        #[case] starting_block_number: u64,
        #[case] l2_block_number: u64,
    ) {
        let (provider, _roots) = mock_with_blocks(&[]);
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x0C);

        let result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number,
                l2_block_number,
                intermediate_block_interval: NonZeroU64::new(10).unwrap(),
                claimed_root: B256::ZERO,
                intermediate_roots: &[],
            })
            .await;

        assert!(
            matches!(result, Err(ValidatorError::InvalidBlockRange { .. })),
            "expected InvalidBlockRange for starting={starting_block_number}, l2={l2_block_number}, got: {result:?}"
        );
    }

    /// RPC error mid-stream during intermediate root validation propagates
    /// the error instead of silently succeeding.
    #[tokio::test]
    async fn test_validate_intermediate_roots_rpc_error() {
        // starting_block = 90, l2_block = 100, interval = 5
        // Checkpoint blocks: 95, 100
        // Block 95: fully configured (header + proof) -> succeeds
        // Block 100: header only, no proof -> RPC error
        let storage_hash = B256::repeat_byte(0xBB);
        let (header_95, account_95) = build_test_header_and_account(95, storage_hash);
        let root_95 =
            OutputRoot::from_parts(header_95.state_root, storage_hash, header_95.hash_slow())
                .hash();

        let (header_100, _) = build_test_header_and_account(100, storage_hash);
        let hash_100 = header_100.hash_slow();

        let provider = MockL2Provider::default();
        provider.insert_block(95, header_95, account_95);
        // Insert header for block 100 but omit the proof so get_proof fails.
        let rpc_header_100 = RpcHeader { hash: hash_100, inner: header_100, ..Default::default() };
        provider.headers.lock().unwrap().insert(100, rpc_header_100);

        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x0E);

        let result = validator
            .validate_intermediate_roots(IntermediateValidationParams {
                game_address,
                starting_block_number: 90,
                l2_block_number: 100,
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                claimed_root: B256::ZERO,
                intermediate_roots: &[root_95, B256::ZERO],
            })
            .await;

        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), ValidatorError::Rpc(_)),
            "expected Rpc error variant"
        );
    }

    /// Header hash mismatch: RPC returns a header whose hash does not match the
    /// consensus header, and the validator rejects it.
    #[tokio::test]
    async fn test_header_hash_mismatch() {
        let storage_hash = B256::repeat_byte(0xBB);
        let (consensus_header, account) = build_test_header_and_account(100, storage_hash);
        let correct_hash = consensus_header.hash_slow();

        let provider = MockL2Provider::default();
        // Insert block normally first, then tamper with the header hash
        provider.insert_block(100, consensus_header.clone(), account);
        // Overwrite the header with a mismatched hash
        let tampered_header = RpcHeader {
            hash: B256::repeat_byte(0xEE),
            inner: consensus_header,
            ..Default::default()
        };
        provider.headers.lock().unwrap().insert(100, tampered_header);

        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x0B);

        let result = validator.validate_claimed_root_at_block(game_address, 100, B256::ZERO).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            ValidatorError::HeaderHashMismatch { block_number, rpc_hash, computed_hash } => {
                assert_eq!(block_number, 100);
                assert_eq!(rpc_hash, B256::repeat_byte(0xEE));
                assert_eq!(computed_hash, correct_hash);
            }
            other => panic!("expected HeaderHashMismatch, got: {other:?}"),
        }
    }

    /// Account proof verification failure: the header has one state root but the
    /// account proof is valid for a different state root.
    #[tokio::test]
    async fn test_account_proof_verification_failure() {
        let storage_hash = B256::repeat_byte(0xBB);
        let (_, account) = build_test_header_and_account(100, storage_hash);

        // Create a header with a different state root that won't match the proof
        let header_wrong_root = ConsensusHeader {
            number: 100,
            state_root: B256::repeat_byte(0xFF),
            ..Default::default()
        };

        let provider = MockL2Provider::default();
        // Insert the wrong-root header but the account proof built for a
        // different state root.
        let block_hash = header_wrong_root.hash_slow();
        let rpc_header =
            RpcHeader { hash: block_hash, inner: header_wrong_root, ..Default::default() };
        provider.headers.lock().unwrap().insert(100, rpc_header);
        provider.proofs.lock().unwrap().insert(block_hash, account);

        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x0F);

        let result = validator.validate_claimed_root_at_block(game_address, 100, B256::ZERO).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, ValidatorError::AccountProofFailed { block_number: 100, .. }),
            "expected AccountProofFailed, got: {err:?}"
        );
    }

    /// Regression: a valid proof for a different account must not be accepted
    /// as the `L2ToL1MessagePasser` storage root.
    #[tokio::test]
    async fn test_account_proof_address_mismatch_rejected() {
        let storage_hash = B256::repeat_byte(0xBB);
        let substituted_address = Address::repeat_byte(0x99);
        let (header, account) =
            build_test_header_and_account_for_address(100, storage_hash, substituted_address);
        let substituted_root =
            OutputRoot::from_parts(header.state_root, storage_hash, header.hash_slow()).hash();

        let provider = MockL2Provider::default();
        provider.insert_block(100, header, account);

        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x10);

        let result =
            validator.validate_claimed_root_at_block(game_address, 100, substituted_root).await;

        let err = result.expect_err("substituted account proof should be rejected");
        match err {
            ValidatorError::AccountProofFailed { block_number, reason } => {
                assert_eq!(block_number, 100);
                assert!(
                    reason.contains("account proof address mismatch"),
                    "expected address mismatch reason, got: {reason}"
                );
            }
            other => panic!("expected AccountProofFailed, got: {other:?}"),
        }
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn validate_claimed_root_at_block_emits_shared_validation_metrics() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let (provider, roots) = mock_with_blocks(&[100]);
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x11);
        let wrong_root = B256::repeat_byte(0xFF);

        metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let result = validator
                    .validate_claimed_root_at_block(game_address, 100, wrong_root)
                    .await
                    .expect("validation should complete");

                assert!(!result.is_valid);
                assert_eq!(result.expected_root, roots[0]);
                assert_eq!(result.invalid_intermediate_index, None);
            });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(
            snapshot.iter().find_map(|(ck, _, _, value)| {
                if ck.kind() != MetricKind::Counter
                    || ck.key().name() != "base_challenger.games_invalid_total"
                {
                    return None;
                }
                match value {
                    DebugValue::Counter(value) => Some(*value),
                    _ => None,
                }
            }),
            Some(1),
        );
        assert!(
            snapshot.iter().any(|(ck, _, _, value)| {
                ck.kind() == MetricKind::Histogram
                    && ck.key().name() == "base_challenger.validation_latency_seconds"
                    && matches!(value, DebugValue::Histogram(_))
            }),
            "checkpoint validation should record latency",
        );
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn structural_validation_errors_emit_dedicated_metric_only() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let (provider, roots) = mock_with_blocks(&[95, 100]);
        let validator = OutputValidator::new(Arc::new(provider));
        let game_address = Address::repeat_byte(0x12);
        let interval = NonZeroU64::new(5).unwrap();

        metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                assert!(matches!(
                    validator
                        .validate_intermediate_roots(IntermediateValidationParams {
                            game_address,
                            starting_block_number: 100,
                            l2_block_number: 100,
                            intermediate_block_interval: interval,
                            claimed_root: roots[1],
                            intermediate_roots: &[],
                        })
                        .await,
                    Err(ValidatorError::InvalidBlockRange { .. })
                ));
                assert!(matches!(
                    validator
                        .validate_intermediate_roots(IntermediateValidationParams {
                            game_address,
                            starting_block_number: 90,
                            l2_block_number: 97,
                            intermediate_block_interval: interval,
                            claimed_root: roots[1],
                            intermediate_roots: &[],
                        })
                        .await,
                    Err(ValidatorError::UnalignedBlockSpan { .. })
                ));
                assert!(matches!(
                    validator
                        .validate_intermediate_roots(IntermediateValidationParams {
                            game_address,
                            starting_block_number: 90,
                            l2_block_number: 100,
                            intermediate_block_interval: interval,
                            claimed_root: roots[1],
                            intermediate_roots: &roots[..1],
                        })
                        .await,
                    Err(ValidatorError::CheckpointCountMismatch { .. })
                ));
            });
        });

        let structural_count = |snapshot: &[(metrics_util::CompositeKey, _, _, DebugValue)],
                                reason| {
            snapshot.iter().find_map(|(ck, _, _, value)| {
                if ck.kind() == MetricKind::Counter
                    && ck.key().name() == "base_challenger.structural_validation_errors_total"
                    && ck
                        .key()
                        .labels()
                        .any(|label| label.key() == "reason" && label.value() == reason)
                    && let DebugValue::Counter(value) = value
                {
                    return Some(*value);
                }
                None
            })
        };

        let pre_l2_snapshot = snapshotter.snapshot().into_vec();
        for expected_reason in [
            ChallengerMetrics::STRUCTURAL_ERROR_INVALID_BLOCK_RANGE,
            ChallengerMetrics::STRUCTURAL_ERROR_UNALIGNED_BLOCK_SPAN,
            ChallengerMetrics::STRUCTURAL_ERROR_CHECKPOINT_COUNT_MISMATCH,
        ] {
            assert_eq!(
                structural_count(&pre_l2_snapshot, expected_reason),
                Some(1),
                "expected structural error metric for {expected_reason}",
            );
        }
        assert!(
            !pre_l2_snapshot.iter().any(|(ck, _, _, _)| {
                matches!(
                    ck.key().name(),
                    "base_challenger.validation_errors_total"
                        | "base_challenger.validation_latency_seconds"
                )
            }),
            "pre-L2 structural errors must not touch validation_errors_total or validation_latency_seconds",
        );

        metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                assert!(matches!(
                    validator
                        .validate_intermediate_roots(IntermediateValidationParams {
                            game_address,
                            starting_block_number: 90,
                            l2_block_number: 100,
                            intermediate_block_interval: interval,
                            claimed_root: B256::repeat_byte(0xEE),
                            intermediate_roots: &roots,
                        })
                        .await,
                    Err(ValidatorError::ClaimedRootMismatch { .. })
                ));
            });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(
            structural_count(&snapshot, ChallengerMetrics::STRUCTURAL_ERROR_CLAIMED_ROOT_MISMATCH),
            Some(1),
            "expected structural error metric for claimed_root_mismatch",
        );

        assert!(
            !snapshot
                .iter()
                .any(|(ck, _, _, _)| ck.key().name() == "base_challenger.validation_errors_total"),
            "structural errors must not touch validation_errors_total",
        );
        let latency_observations = snapshot.iter().find_map(|(ck, _, _, value)| {
            if ck.kind() == MetricKind::Histogram
                && ck.key().name() == "base_challenger.validation_latency_seconds"
                && let DebugValue::Histogram(values) = value
            {
                return Some(values.len());
            }
            None
        });
        assert_eq!(
            latency_observations,
            Some(1),
            "claimed_root_mismatch should record L2 validation latency once",
        );
    }
}
