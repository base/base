use alloc::{collections::BTreeSet, vec::Vec};
use core::{error::Error, fmt};

use alloy_consensus::Header;
use alloy_primitives::{Address, B256, Bytes};
use alloy_sol_types::sol;
use serde::{Deserialize, Serialize};

use crate::boot::BootInfoStruct;

/// Errors returned while verifying and aggregating range proof inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AggregationError {
    /// No range boot infos were provided.
    EmptyBootInfos,
    /// Adjacent range boot infos do not chain their L2 output roots.
    NonSequentialOutputRoot {
        /// Index of the boot info whose `l2PreRoot` did not match the previous `l2PostRoot`.
        index: usize,
        /// Expected `l2PreRoot` (previous `l2PostRoot`).
        expected: B256,
        /// Actual `l2PreRoot`.
        actual: B256,
    },
    /// Adjacent range boot infos do not chain their L2 block numbers.
    NonSequentialBlockNumber {
        /// Index of the boot info whose `l2PreBlockNumber` did not match the previous
        /// `l2BlockNumber`.
        index: usize,
        /// Expected `l2PreBlockNumber` (previous `l2BlockNumber`).
        expected: u64,
        /// Actual `l2PreBlockNumber`.
        actual: u64,
    },
    /// Adjacent range boot infos disagree on `rollupConfigHash`.
    RollupConfigHashMismatch {
        /// Index of the disagreeing boot info.
        index: usize,
        /// Expected `rollupConfigHash`.
        expected: B256,
        /// Actual `rollupConfigHash`.
        actual: B256,
    },
    /// Adjacent range boot infos disagree on `scheduleId`.
    ScheduleIdMismatch {
        /// Index of the disagreeing boot info.
        index: usize,
        /// Expected `scheduleId`.
        expected: B256,
        /// Actual `scheduleId`.
        actual: B256,
    },
    /// Adjacent range boot infos disagree on `intermediateBlockInterval`.
    IntermediateBlockIntervalMismatch {
        /// Index of the disagreeing boot info.
        index: usize,
        /// Expected `intermediateBlockInterval`.
        expected: u64,
        /// Actual `intermediateBlockInterval`.
        actual: u64,
    },
    /// An L1 header in the supplied chain does not match the expected hash.
    L1HeaderHashMismatch {
        /// Expected L1 header hash.
        expected: B256,
        /// Actual hash computed from the header.
        actual: B256,
    },
    /// A boot info's `l1Head` was not found in the supplied L1 header chain.
    MissingL1Head(B256),
}

impl fmt::Display for AggregationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyBootInfos => f.write_str("boot infos must not be empty"),
            Self::NonSequentialOutputRoot { index, expected, actual } => write!(
                f,
                "boot info {index} l2PreRoot {actual} does not match previous l2PostRoot {expected}"
            ),
            Self::NonSequentialBlockNumber { index, expected, actual } => write!(
                f,
                "boot info {index} l2PreBlockNumber {actual} does not match previous l2BlockNumber {expected}"
            ),
            Self::RollupConfigHashMismatch { index, expected, actual } => write!(
                f,
                "boot info {index} rollupConfigHash {actual} does not match previous {expected}"
            ),
            Self::ScheduleIdMismatch { index, expected, actual } => write!(
                f,
                "boot info {index} scheduleId {actual} does not match previous {expected}"
            ),
            Self::IntermediateBlockIntervalMismatch { index, expected, actual } => write!(
                f,
                "boot info {index} intermediateBlockInterval {actual} does not match previous {expected}"
            ),
            Self::L1HeaderHashMismatch { expected, actual } => {
                write!(f, "L1 header hash {actual} does not match expected {expected}")
            }
            Self::MissingL1Head(l1_head) => {
                write!(f, "l1 head {l1_head:?} not found in the provided header chain")
            }
        }
    }
}

impl Error for AggregationError {}

/// Inputs to the aggregation program.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregationInputs {
    /// Per-range boot info structs.
    pub boot_infos: Vec<BootInfoStruct>,
    /// L1 block hash anchoring all ranges.
    pub latest_l1_checkpoint_head: B256,
    /// Verification key for the range program.
    pub multi_block_vkey: [u32; 8],
    /// On-chain address of the prover.
    pub prover_address: Address,
}

impl AggregationInputs {
    /// Verifies boot info sequentiality and L1 header chaining, then assembles
    /// [`AggregationOutputs`].
    ///
    /// SP1 recursive proof verification is performed separately by the guest entrypoint.
    pub fn verify_and_aggregate(
        &self,
        headers: &[Header],
    ) -> Result<AggregationOutputs, AggregationError> {
        let Some(first_boot_info) = self.boot_infos.first() else {
            return Err(AggregationError::EmptyBootInfos);
        };
        let last_boot_info = &self.boot_infos[self.boot_infos.len() - 1];

        for (i, pair) in self.boot_infos.windows(2).enumerate() {
            let prev = &pair[0];
            let next = &pair[1];
            let index = i + 1;

            if prev.l2PostRoot != next.l2PreRoot {
                return Err(AggregationError::NonSequentialOutputRoot {
                    index,
                    expected: prev.l2PostRoot,
                    actual: next.l2PreRoot,
                });
            }
            if prev.l2BlockNumber != next.l2PreBlockNumber {
                return Err(AggregationError::NonSequentialBlockNumber {
                    index,
                    expected: prev.l2BlockNumber,
                    actual: next.l2PreBlockNumber,
                });
            }
            if prev.rollupConfigHash != next.rollupConfigHash {
                return Err(AggregationError::RollupConfigHashMismatch {
                    index,
                    expected: prev.rollupConfigHash,
                    actual: next.rollupConfigHash,
                });
            }
            if prev.scheduleId != next.scheduleId {
                return Err(AggregationError::ScheduleIdMismatch {
                    index,
                    expected: prev.scheduleId,
                    actual: next.scheduleId,
                });
            }
            if prev.intermediateBlockInterval != next.intermediateBlockInterval {
                return Err(AggregationError::IntermediateBlockIntervalMismatch {
                    index,
                    expected: prev.intermediateBlockInterval,
                    actual: next.intermediateBlockInterval,
                });
            }
        }

        let mut unseen_l1_heads: BTreeSet<B256> =
            self.boot_infos.iter().map(|boot_info| boot_info.l1Head).collect();

        // Walk headers from checkpoint tip backward to verify parent_hash linkage and
        // confirm every boot info's l1Head appears in the chain.
        let mut current_hash = self.latest_l1_checkpoint_head;
        for header in headers.iter().rev() {
            let actual = header.hash_slow();
            if current_hash != actual {
                return Err(AggregationError::L1HeaderHashMismatch {
                    expected: current_hash,
                    actual,
                });
            }
            unseen_l1_heads.remove(&current_hash);
            current_hash = header.parent_hash;
        }

        if let Some(&missing) = unseen_l1_heads.iter().next() {
            return Err(AggregationError::MissingL1Head(missing));
        }

        let intermediate_roots: Bytes = self
            .boot_infos
            .iter()
            .flat_map(|boot_info| boot_info.intermediateRoots.iter().copied())
            .collect::<Vec<u8>>()
            .into();

        let multi_block_vkey_b256 =
            B256::from_slice(self.multi_block_vkey.map(u32::to_be_bytes).as_flattened());

        Ok(AggregationOutputs {
            proverAddress: self.prover_address,
            l1Head: self.latest_l1_checkpoint_head,
            l2PreRoot: first_boot_info.l2PreRoot,
            startingL2SequenceNumber: first_boot_info.l2PreBlockNumber,
            l2PostRoot: last_boot_info.l2PostRoot,
            endingL2SequenceNumber: last_boot_info.l2BlockNumber,
            intermediateRoots: intermediate_roots,
            rollupConfigHash: last_boot_info.rollupConfigHash,
            imageHash: multi_block_vkey_b256,
            scheduleId: last_boot_info.scheduleId,
        })
    }
}

sol! {
    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct AggregationOutputs {
        address proverAddress;
        bytes32 l1Head;
        bytes32 l2PreRoot;
        uint64 startingL2SequenceNumber;
        bytes32 l2PostRoot;
        uint64 endingL2SequenceNumber;
        bytes intermediateRoots;
        bytes32 rollupConfigHash;
        bytes32 imageHash;
        bytes32 scheduleId;
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Header;
    use alloy_primitives::{Address, B256, Bytes, address, b256, keccak256};
    use alloy_sol_types::SolValue;
    use base_proof_primitives::ProofJournal;

    use super::*;

    fn linked_headers(count: usize) -> Vec<Header> {
        let mut headers = Vec::with_capacity(count);
        let mut parent_hash = B256::ZERO;
        for i in 0..count {
            let header = Header { number: i as u64 + 1, parent_hash, ..Default::default() };
            parent_hash = header.hash_slow();
            headers.push(header);
        }
        headers
    }

    fn make_boot_info(
        l1_head: B256,
        pre_block: u64,
        post_block: u64,
        pre_root: B256,
        post_root: B256,
        intermediate_roots: &[B256],
    ) -> BootInfoStruct {
        BootInfoStruct {
            l1Head: l1_head,
            l2PreRoot: pre_root,
            l2PostRoot: post_root,
            l2PreBlockNumber: pre_block,
            l2BlockNumber: post_block,
            rollupConfigHash: B256::repeat_byte(0xaa),
            scheduleId: B256::repeat_byte(0xbb),
            intermediateBlockInterval: 10,
            intermediateRoots: Bytes::from(
                intermediate_roots
                    .iter()
                    .flat_map(|r| r.as_slice().iter().copied())
                    .collect::<Vec<u8>>(),
            ),
        }
    }

    fn valid_inputs_and_headers() -> (AggregationInputs, Vec<Header>) {
        let headers = linked_headers(3);
        let h0 = headers[0].hash_slow();
        let h2 = headers[2].hash_slow();

        let boot_infos = vec![
            make_boot_info(
                h0,
                100,
                120,
                B256::repeat_byte(0x01),
                B256::repeat_byte(0x02),
                &[B256::repeat_byte(0x11), B256::repeat_byte(0x12)],
            ),
            make_boot_info(
                h2,
                120,
                140,
                B256::repeat_byte(0x02),
                B256::repeat_byte(0x03),
                &[B256::repeat_byte(0x13)],
            ),
        ];

        let inputs = AggregationInputs {
            boot_infos,
            latest_l1_checkpoint_head: h2,
            multi_block_vkey: [1, 2, 3, 4, 5, 6, 7, 8],
            prover_address: address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266"),
        };

        (inputs, headers)
    }

    #[test]
    fn aggregation_outputs_byte_parity_with_proof_journal() {
        let cases: &[Vec<B256>] = &[
            vec![],
            vec![b256!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")],
            vec![
                b256!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                b256!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
                b256!("cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"),
            ],
        ];

        for roots in cases {
            let journal = ProofJournal {
                proposer: address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266"),
                l1_origin_hash: B256::repeat_byte(0x11),
                prev_output_root: B256::repeat_byte(0x22),
                starting_l2_block: 0x0102_0304_0506_0708,
                output_root: B256::repeat_byte(0x33),
                ending_l2_block: 0x1112_1314_1516_1718,
                intermediate_roots: roots.clone(),
                config_hash: B256::repeat_byte(0x44),
                tee_image_hash: B256::repeat_byte(0x55),
                schedule_id: B256::repeat_byte(0x66),
            };

            let agg_outputs = AggregationOutputs {
                proverAddress: journal.proposer,
                l1Head: journal.l1_origin_hash,
                l2PreRoot: journal.prev_output_root,
                startingL2SequenceNumber: journal.starting_l2_block,
                l2PostRoot: journal.output_root,
                endingL2SequenceNumber: journal.ending_l2_block,
                intermediateRoots: Bytes::from(
                    roots.iter().flat_map(|r| r.as_slice().iter().copied()).collect::<Vec<u8>>(),
                ),
                rollupConfigHash: journal.config_hash,
                imageHash: journal.tee_image_hash,
                scheduleId: journal.schedule_id,
            };

            let journal_bytes = journal.encode();
            let agg_bytes = agg_outputs.abi_encode_packed();

            assert_eq!(agg_bytes, journal_bytes, "packed bytes diverged for {} roots", roots.len());
            assert_eq!(keccak256(&agg_bytes), keccak256(&journal_bytes));
        }
    }

    #[test]
    fn verify_and_aggregate_single_range_succeeds() {
        let headers = linked_headers(1);
        let h0 = headers[0].hash_slow();
        let inputs = AggregationInputs {
            boot_infos: vec![make_boot_info(
                h0,
                10,
                20,
                B256::repeat_byte(0x01),
                B256::repeat_byte(0x02),
                &[B256::repeat_byte(0x09)],
            )],
            latest_l1_checkpoint_head: h0,
            multi_block_vkey: [0x0102_0304; 8],
            prover_address: Address::repeat_byte(0xde),
        };

        let outputs = inputs.verify_and_aggregate(&headers).unwrap();
        assert_eq!(outputs.proverAddress, Address::repeat_byte(0xde));
        assert_eq!(outputs.l1Head, h0);
        assert_eq!(outputs.l2PreRoot, B256::repeat_byte(0x01));
        assert_eq!(outputs.startingL2SequenceNumber, 10);
        assert_eq!(outputs.l2PostRoot, B256::repeat_byte(0x02));
        assert_eq!(outputs.endingL2SequenceNumber, 20);
        assert_eq!(outputs.intermediateRoots, Bytes::from(B256::repeat_byte(0x09).to_vec()));
        assert_eq!(outputs.rollupConfigHash, B256::repeat_byte(0xaa));
        assert_eq!(outputs.scheduleId, B256::repeat_byte(0xbb));
        assert_eq!(
            outputs.imageHash,
            B256::from_slice([0x0102_0304u32; 8].map(u32::to_be_bytes).as_flattened())
        );
    }

    #[test]
    fn verify_and_aggregate_multi_range_concatenates_roots() {
        let (inputs, headers) = valid_inputs_and_headers();
        let expected_tip = headers[2].hash_slow();

        let outputs = inputs.verify_and_aggregate(&headers).unwrap();
        assert_eq!(outputs.l1Head, expected_tip);
        assert_eq!(outputs.l2PreRoot, B256::repeat_byte(0x01));
        assert_eq!(outputs.startingL2SequenceNumber, 100);
        assert_eq!(outputs.l2PostRoot, B256::repeat_byte(0x03));
        assert_eq!(outputs.endingL2SequenceNumber, 140);

        let expected_roots: Vec<u8> =
            [B256::repeat_byte(0x11), B256::repeat_byte(0x12), B256::repeat_byte(0x13)]
                .iter()
                .flat_map(|r| r.as_slice().iter().copied())
                .collect();
        assert_eq!(outputs.intermediateRoots, Bytes::from(expected_roots));
    }

    #[test]
    fn verify_and_aggregate_rejects_empty_boot_infos() {
        let (mut inputs, headers) = valid_inputs_and_headers();
        inputs.boot_infos.clear();

        assert_eq!(inputs.verify_and_aggregate(&headers), Err(AggregationError::EmptyBootInfos));
    }

    #[test]
    fn verify_and_aggregate_rejects_non_sequential_output_root() {
        let (mut inputs, headers) = valid_inputs_and_headers();
        inputs.boot_infos[1].l2PreRoot = B256::repeat_byte(0xff);

        assert_eq!(
            inputs.verify_and_aggregate(&headers),
            Err(AggregationError::NonSequentialOutputRoot {
                index: 1,
                expected: B256::repeat_byte(0x02),
                actual: B256::repeat_byte(0xff),
            })
        );
    }

    #[test]
    fn verify_and_aggregate_rejects_non_sequential_block_number() {
        let (mut inputs, headers) = valid_inputs_and_headers();
        inputs.boot_infos[1].l2PreBlockNumber = 121;

        assert_eq!(
            inputs.verify_and_aggregate(&headers),
            Err(AggregationError::NonSequentialBlockNumber {
                index: 1,
                expected: 120,
                actual: 121,
            })
        );
    }

    #[test]
    fn verify_and_aggregate_rejects_rollup_config_hash_mismatch() {
        let (mut inputs, headers) = valid_inputs_and_headers();
        inputs.boot_infos[1].rollupConfigHash = B256::repeat_byte(0xee);

        assert_eq!(
            inputs.verify_and_aggregate(&headers),
            Err(AggregationError::RollupConfigHashMismatch {
                index: 1,
                expected: B256::repeat_byte(0xaa),
                actual: B256::repeat_byte(0xee),
            })
        );
    }

    #[test]
    fn verify_and_aggregate_rejects_schedule_id_mismatch() {
        let (mut inputs, headers) = valid_inputs_and_headers();
        inputs.boot_infos[1].scheduleId = B256::repeat_byte(0xdd);

        assert_eq!(
            inputs.verify_and_aggregate(&headers),
            Err(AggregationError::ScheduleIdMismatch {
                index: 1,
                expected: B256::repeat_byte(0xbb),
                actual: B256::repeat_byte(0xdd),
            })
        );
    }

    #[test]
    fn verify_and_aggregate_rejects_intermediate_block_interval_mismatch() {
        let (mut inputs, headers) = valid_inputs_and_headers();
        inputs.boot_infos[1].intermediateBlockInterval = 20;

        assert_eq!(
            inputs.verify_and_aggregate(&headers),
            Err(AggregationError::IntermediateBlockIntervalMismatch {
                index: 1,
                expected: 10,
                actual: 20,
            })
        );
    }

    #[test]
    fn verify_and_aggregate_rejects_broken_l1_header_chain() {
        let (inputs, mut headers) = valid_inputs_and_headers();
        let expected = headers[1].hash_slow();
        headers[1].number = 999;
        let actual = headers[1].hash_slow();

        assert_eq!(
            inputs.verify_and_aggregate(&headers),
            Err(AggregationError::L1HeaderHashMismatch { expected, actual })
        );
    }

    #[test]
    fn verify_and_aggregate_rejects_missing_l1_head() {
        let (inputs, headers) = valid_inputs_and_headers();
        let missing = headers[0].hash_slow();

        // Omit the oldest header that anchors boot_infos[0].
        assert_eq!(
            inputs.verify_and_aggregate(&headers[1..]),
            Err(AggregationError::MissingL1Head(missing))
        );
        // Empty header slice also fails with MissingL1Head.
        assert!(matches!(
            inputs.verify_and_aggregate(&[]),
            Err(AggregationError::MissingL1Head(_))
        ));
    }
}
