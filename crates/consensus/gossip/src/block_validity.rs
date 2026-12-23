use std::time::SystemTime;

use alloy_consensus::Block;
use alloy_eips::eip7685::EMPTY_REQUESTS_HASH;
use alloy_primitives::{Address, B256};
use alloy_rpc_types_engine::{ExecutionPayloadV3, PayloadError};
use base_common_consensus::BaseTxEnvelope;
use base_common_genesis::{BaseFeature, RollupConfig};
use base_common_rpc_types_engine::{
    BaseExecutionPayload, BaseExecutionPayloadV4, BasePayloadError, NetworkPayloadEnvelope,
};
use base_protocol::{BaseTimeScheduleError, BaseTimeUpdateTx, FromBlockError, L2BlockInfo};
use libp2p::gossipsub::MessageAcceptance;

use super::BlockHandler;
use crate::Metrics;

/// Error that can occur when validating a block.
#[derive(Debug, thiserror::Error)]
pub enum BlockInvalidError {
    /// The block has an invalid timestamp.
    #[error("Invalid timestamp. Current: {current}, Received: {received}")]
    Timestamp {
        /// The current timestamp.
        current: u64,
        /// The received timestamp.
        received: u64,
    },
    /// The block has an invalid base fee per gas.
    #[error("Base fee per gas overflow")]
    BaseFeePerGasOverflow(#[from] PayloadError),
    /// The block has an invalid hash.
    #[error("Invalid block hash. Expected: {expected}, Received: {received}")]
    BlockHash {
        /// The expected block hash.
        expected: B256,
        /// The received block hash.
        received: B256,
    },
    /// The block has an invalid signature.
    #[error("Invalid signature.")]
    Signature,
    /// The block has an invalid signer.
    #[error("Invalid signer, expected: {expected}, received: {received}")]
    Signer {
        /// The expected signer.
        expected: Address,
        /// The received signer.
        received: Address,
    },
    /// Invalid block.
    #[error(transparent)]
    InvalidBlock(#[from] BasePayloadError),
    /// The block timestamp does not match the absolute Denim schedule.
    #[error(transparent)]
    InvalidBaseTimeSchedule(#[from] BaseTimeScheduleError),
    /// The block's L1 origin and sequence number cannot be read from its L1-info deposit.
    #[error(transparent)]
    InvalidL2BlockInfo(#[from] FromBlockError),
    /// The block has an invalid parent beacon block root.
    #[error("Payload is on v3+ topic, but has empty parent beacon root")]
    ParentBeaconRoot,
    /// The block has an invalid blob gas used.
    #[error("Payload is on v3+ topic, but has non-zero blob gas used")]
    BlobGasUsed,
    /// The block has an invalid excess blob gas.
    #[error("Payload is on v3+ topic, but has non-zero excess blob gas")]
    ExcessBlobGas,
    /// The block has an invalid withdrawals root.
    #[error("Payload is on v4+ topic, but has non-empty withdrawals root")]
    WithdrawalsRoot,
    /// Too many blocks were validated for the same height.
    #[error("Too many blocks seen for height {height}")]
    TooManyBlocks {
        /// The height of the block.
        height: u64,
    },
    /// The block has already been seen.
    #[error("Block seen before")]
    BlockSeen {
        /// The hash of the block.
        block_hash: B256,
    },
}

impl From<BlockInvalidError> for MessageAcceptance {
    fn from(value: BlockInvalidError) -> Self {
        // We only want to ignore blocks that we have already seen.
        match value {
            BlockInvalidError::BlockSeen { block_hash: _ } => Self::Ignore,
            _ => Self::Reject,
        }
    }
}

impl BlockHandler {
    /// The maximum number of blocks to keep in the seen hashes map.
    ///
    /// Note: this value must be high enough to ensure we prevent replay attacks.
    /// Ie, the entries pruned must be old enough blocks to be considered invalid
    /// if new blocks for that height are received.
    ///
    /// This value is chosen to match the reference node validator's lru cache size.
    /// See: <https://github.com/ethereum-optimism/optimism/blob/836d50be5d5f4ae14ffb2ea6106720a2b080cdae/op-node/p2p/gossip.go#L266>
    pub const SEEN_HASH_CACHE_SIZE: usize = 1_000;

    /// The maximum number of blocks to keep per height.
    /// This value is chosen according to the Base specs:
    /// <https://specs.base.org/protocol/consensus/p2p#block-validation>
    const MAX_BLOCKS_TO_KEEP: usize = 5;

    /// Determines if a block is valid.
    ///
    /// We validate the block according to the rules defined here:
    /// <https://specs.base.org/protocol/consensus/p2p#block-validation>
    ///
    /// The block encoding/compression are assumed to be valid at this point (they are first checked
    /// in the handle).
    pub fn block_valid(
        &mut self,
        envelope: &NetworkPayloadEnvelope,
    ) -> Result<(), BlockInvalidError> {
        // Record total validation attempts
        Metrics::block_validation_total().increment(1);

        // Record block version distribution
        let version = match &envelope.payload {
            BaseExecutionPayload::V1(_) => "v1",
            BaseExecutionPayload::V2(_) => "v2",
            BaseExecutionPayload::V3(_) => "v3",
            BaseExecutionPayload::V4(_) => "v4",
        };
        Metrics::block_version(version).increment(1);

        let validation_result =
            base_metrics::time!(Metrics::block_validation_duration_seconds(), {
                self.validate_block_internal(envelope)
            });

        // Record success/failure metrics
        match &validation_result {
            Ok(()) => {
                Metrics::block_validation_success().increment(1);
            }
            Err(err) => {
                let reason = match err {
                    BlockInvalidError::Timestamp { current, received } => {
                        if *received > *current + 5 { "timestamp_future" } else { "timestamp_past" }
                    }
                    BlockInvalidError::BlockHash { .. } => "invalid_hash",
                    BlockInvalidError::Signature => "invalid_signature",
                    BlockInvalidError::Signer { .. } => "invalid_signer",
                    BlockInvalidError::TooManyBlocks { .. } => "too_many_blocks",
                    BlockInvalidError::BlockSeen { .. } => "block_seen",
                    BlockInvalidError::InvalidBlock(_)
                    | BlockInvalidError::BaseFeePerGasOverflow(_) => "invalid_block",
                    BlockInvalidError::InvalidBaseTimeSchedule(_) => "invalid_base_time_schedule",
                    BlockInvalidError::InvalidL2BlockInfo(_) => "invalid_l2_block_info",
                    BlockInvalidError::ParentBeaconRoot => "parent_beacon_root",
                    BlockInvalidError::BlobGasUsed => "blob_gas_used",
                    BlockInvalidError::ExcessBlobGas => "excess_blob_gas",
                    BlockInvalidError::WithdrawalsRoot => "withdrawals_root",
                };
                Metrics::block_validation_failed(reason).increment(1);
            }
        }

        validation_result
    }

    /// Internal validation logic extracted for cleaner metrics instrumentation.
    fn validate_block_internal(
        &mut self,
        envelope: &NetworkPayloadEnvelope,
    ) -> Result<(), BlockInvalidError> {
        let current_timestamp =
            SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();

        // The timestamp is at most 5 seconds in the future.
        let is_future = envelope.payload.timestamp() > current_timestamp + 5;
        // The timestamp is at most 60 seconds in the past.
        let is_past =
            envelope.payload.timestamp() < current_timestamp.saturating_sub(Self::MAX_BLOCK_AGE);

        // CHECK: The timestamp is not too far in the future or past.
        if is_future || is_past {
            return Err(BlockInvalidError::Timestamp {
                current: current_timestamp,
                received: envelope.payload.timestamp(),
            });
        }

        // CHECK: The signature is valid before doing expensive block conversion and hashing work.
        let msg = envelope.payload_hash.signature_message(self.rollup_config.l2_chain_id.id());
        let block_signer = *self.signer_recv.borrow();

        // The block has a valid signature.
        let Ok(msg_signer) = envelope.signature.recover_address_from_prehash(&msg) else {
            return Err(BlockInvalidError::Signature);
        };

        // The block is signed by the expected signer (the unsafe block signer).
        if msg_signer != block_signer {
            return Err(BlockInvalidError::Signer { expected: block_signer, received: msg_signer });
        }

        // CHECK: Short-circuit already-seen blocks and over-limit heights before expensive
        // payload conversion and header hashing, now that the unsafe block signer is verified.
        if let Some(seen_hashes_at_height) = self.seen_hashes.get(&envelope.payload.block_number())
        {
            // CHECK: If the block has already been seen, ignore it without penalty even when
            // [`Self::MAX_BLOCKS_TO_KEEP`] distinct blocks have already been seen for this height.
            if seen_hashes_at_height.contains(&envelope.payload.block_hash()) {
                return Err(BlockInvalidError::BlockSeen {
                    block_hash: envelope.payload.block_hash(),
                });
            }

            // CHECK: If [`Self::MAX_BLOCKS_TO_KEEP`] different blocks have already been received
            // for the same height, reject the block.
            if seen_hashes_at_height.len() >= Self::MAX_BLOCKS_TO_KEEP {
                return Err(BlockInvalidError::TooManyBlocks {
                    height: envelope.payload.block_number(),
                });
            }
        }

        // CHECK: Ensure the block hash is valid.
        let expected = envelope.payload.block_hash();
        let mut block: Block<BaseTxEnvelope> = envelope.payload.clone().try_into_block()?;
        block.header.parent_beacon_block_root = envelope.parent_beacon_block_root;
        // If isthmus is active, set the requests hash to the empty hash.
        if self.rollup_config.is_feature_active_cascading(
            BaseFeature::EmptyRequestsHash,
            envelope.payload.timestamp(),
        ) {
            block.header.requests_hash = Some(EMPTY_REQUESTS_HASH);
        }
        let received = block.header.hash_slow();
        if received != expected {
            return Err(BlockInvalidError::BlockHash { expected, received });
        }

        // CHECK: The payload is valid for the specific version of this block.
        self.validate_version_specific_payload(envelope)?;

        // Before gossip acceptance, forwarding, or recording as seen, reject blocks the engine
        // refuses to import: the first transaction must be a decodable L1-info deposit, and the
        // timestamp must follow the Denim schedule.
        L2BlockInfo::from_block_and_genesis(&block, &self.rollup_config.genesis)?;
        BaseTimeUpdateTx::validate_block_timestamp(
            &self.rollup_config,
            &block.body.transactions,
            block.header.number,
            block.header.timestamp,
        )?;

        self.record_seen(envelope.payload.block_number(), envelope.payload.block_hash());

        Ok(())
    }

    /// Records a block hash as seen at the given height, evicting the oldest height once the
    /// cache reaches [`Self::SEEN_HASH_CACHE_SIZE`].
    pub fn record_seen(&mut self, block_number: u64, block_hash: B256) {
        self.seen_hashes.entry(block_number).or_default().insert(block_hash);

        if self.seen_hashes.len() >= Self::SEEN_HASH_CACHE_SIZE {
            self.seen_hashes.pop_first();
        }
    }

    /// Validate version specific contents of the payload.
    fn validate_version_specific_payload(
        &self,
        envelope: &NetworkPayloadEnvelope,
    ) -> Result<(), BlockInvalidError> {
        // Validation for v1 payloads are mostly ensured by type-safety, by decoding the
        // payload to the ExecutionPayloadV1 type:
        // 1. The block should not have any withdrawals
        // 2. The block should not have any withdrawals list
        // 3. The block should not have any blob gas used
        // 4. The block should not have any excess blob gas
        // 5. The block should not have any withdrawals root
        // 6. The block should not have any parent beacon block root (validated because ignored by
        //    the decoder, this causes a hash mismatch. See tests)

        // Same as v1, except:
        // 1. The block should have an empty withdrawals list. This is checked during the call to
        //    [`BaseExecutionPayload::try_into_block`].

        // Same as v2, except:
        // 1. The block should have a zero blob gas used
        // 2. The block should have a zero excess blob gas
        // 3. The block should have a non empty parent beacon block root
        fn validate_v3(
            rollup_config: &RollupConfig,
            block: &ExecutionPayloadV3,
            parent_beacon_block_root: Option<B256>,
        ) -> Result<(), BlockInvalidError> {
            // If Jovian is not active, the blob gas used should be zero.
            if !rollup_config
                .is_feature_active_cascading(BaseFeature::DaFootprint, block.timestamp())
                && block.blob_gas_used != 0
            {
                return Err(BlockInvalidError::BlobGasUsed);
            }

            if block.excess_blob_gas != 0 {
                return Err(BlockInvalidError::ExcessBlobGas);
            }

            if parent_beacon_block_root.is_none() {
                return Err(BlockInvalidError::ParentBeaconRoot);
            }

            Ok(())
        }

        // Same as v3, except:
        // 1. The block should have an non-empty withdrawals root (checked by type-safety)
        fn validate_v4(
            rollup_config: &RollupConfig,
            block: &BaseExecutionPayloadV4,
            parent_beacon_block_root: Option<B256>,
        ) -> Result<(), BlockInvalidError> {
            validate_v3(rollup_config, &block.payload_inner, parent_beacon_block_root)
        }

        match &envelope.payload {
            BaseExecutionPayload::V1(_) | BaseExecutionPayload::V2(_) => Ok(()),
            BaseExecutionPayload::V3(payload) => {
                validate_v3(&self.rollup_config, payload, envelope.parent_beacon_block_root)
            }
            BaseExecutionPayload::V4(payload) => {
                validate_v4(&self.rollup_config, payload, envelope.parent_beacon_block_root)
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {

    use alloy_chains::Chain;
    use alloy_consensus::{Block, EMPTY_OMMER_ROOT_HASH, Signed, TxEip1559};
    use alloy_eips::{eip2718::Encodable2718, eip4895::Withdrawal};
    use alloy_primitives::{Address, B256, Bytes, Signature, U256, uint};
    use alloy_rlp::BufMut;
    use alloy_rpc_types_engine::{ExecutionPayloadV1, ExecutionPayloadV2, ExecutionPayloadV3};
    use arbitrary::{Arbitrary, Unstructured};
    use base_common_consensus::{BaseTxEnvelope, TxDeposit};
    use base_common_genesis::RollupConfig;
    use base_common_rpc_types_engine::{BaseExecutionPayload, BaseExecutionPayloadV4, PayloadHash};
    use base_protocol::L1BlockInfoBedrock;
    use rstest::{fixture, rstest};

    use super::*;

    /// A decodable L1-info deposit, as every non-genesis L2 block starts with.
    pub fn l1_info_deposit() -> BaseTxEnvelope {
        TxDeposit { input: L1BlockInfoBedrock::default().encode_calldata(), ..Default::default() }
            .into()
    }

    fn valid_block() -> Block<BaseTxEnvelope> {
        // Simulate some random data
        let mut data = vec![0; 1024 * 1024];
        let mut rng = rand::rng();
        rand::Rng::fill(&mut rng, &mut data[..]);

        // Create unstructured data with the random bytes
        let u = Unstructured::new(&data);

        // Generate a random instance of MyStruct
        let mut block: Block<BaseTxEnvelope> = Block::arbitrary_take_rest(u).unwrap();
        block.body.transactions.insert(0, l1_info_deposit());

        let transactions: Vec<Bytes> =
            block.body.transactions().map(|tx| tx.encoded_2718().into()).collect();

        let transactions_root =
            alloy_consensus::proofs::ordered_trie_root_with_encoder(&transactions, |item, buf| {
                buf.put_slice(item)
            });

        block.header.transactions_root = transactions_root;

        // We always need to set the base fee per gas to a positive value to ensure the block is
        // valid.
        block.header.base_fee_per_gas =
            Some(block.header.base_fee_per_gas.unwrap_or_default().saturating_add(1));

        let current_timestamp =
            SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        block.header.timestamp = current_timestamp;

        block
    }

    /// Make the block v1 compatible
    fn v1_valid_block() -> Block<BaseTxEnvelope> {
        let mut block = valid_block();
        block.header.withdrawals_root = None;
        block.header.blob_gas_used = None;
        block.header.excess_blob_gas = None;
        block.header.parent_beacon_block_root = None;
        block.header.requests_hash = None;
        block.header.ommers_hash = EMPTY_OMMER_ROOT_HASH;
        block.header.difficulty = Default::default();
        block.header.nonce = Default::default();

        block
    }

    /// Make the block v2 compatible
    pub fn v2_valid_block() -> Block<BaseTxEnvelope> {
        let mut block = v1_valid_block();

        block.body.withdrawals = Some(vec![].into());
        let withdrawals_root = alloy_consensus::proofs::calculate_withdrawals_root(
            &block.body.withdrawals.clone().unwrap_or_default(),
        );

        block.header.withdrawals_root = Some(withdrawals_root);

        block
    }

    /// Make the block v3 compatible
    pub fn v3_valid_block() -> Block<BaseTxEnvelope> {
        let mut block = valid_block();

        block.body.withdrawals = Some(vec![].into());
        let withdrawals_root = alloy_consensus::proofs::calculate_withdrawals_root(
            &block.body.withdrawals.clone().unwrap_or_default(),
        );
        block.header.withdrawals_root = Some(withdrawals_root);

        block.header.blob_gas_used = Some(0);
        block.header.excess_blob_gas = Some(0);
        block.header.parent_beacon_block_root =
            Some(block.header.parent_beacon_block_root.unwrap_or_default());

        block.header.requests_hash = None;
        block.header.ommers_hash = EMPTY_OMMER_ROOT_HASH;
        block.header.difficulty = Default::default();
        block.header.nonce = Default::default();

        block
    }

    /// Make the block v4 compatible
    pub fn v4_valid_block() -> Block<BaseTxEnvelope> {
        v3_valid_block()
    }

    /// Uses a synthetic signature over a zero payload hash; encoding and decoding recompute the hash.
    #[fixture]
    pub fn envelope(
        #[default(1)] version: u8,
        #[default(false)] isthmus_active: bool,
    ) -> NetworkPayloadEnvelope {
        let mut block = match version {
            1 => v1_valid_block(),
            2 => v2_valid_block(),
            3 => v3_valid_block(),
            4 => v4_valid_block(),
            _ => unreachable!(),
        };
        if isthmus_active {
            block.header.requests_hash = Some(EMPTY_REQUESTS_HASH);
        }
        let payload = match version {
            1 => BaseExecutionPayload::V1(ExecutionPayloadV1::from_block_slow(&block)),
            2 => BaseExecutionPayload::V2(ExecutionPayloadV2::from_block_slow(&block)),
            3 => BaseExecutionPayload::V3(ExecutionPayloadV3::from_block_slow(&block)),
            4 => BaseExecutionPayload::V4(BaseExecutionPayloadV4::from_v3_with_withdrawals_root(
                ExecutionPayloadV3::from_block_slow(&block),
                block.withdrawals_root.unwrap(),
            )),
            _ => unreachable!(),
        };
        NetworkPayloadEnvelope {
            payload,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: block.header.parent_beacon_block_root,
        }
    }

    /// Expects the synthetic envelope signer on Base mainnet with no scheduled Base upgrades.
    #[fixture]
    pub fn block_handler() -> BlockHandler {
        let msg = PayloadHash(B256::ZERO).signature_message(8453);
        let signer = Signature::test_signature().recover_address_from_prehash(&msg).unwrap();
        let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
        BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            unsafe_signer,
        )
    }

    #[rstest]
    #[case::valid_v1(1, |_: &mut NetworkPayloadEnvelope, _: &mut BlockHandler| {}, |result: &Result<(), BlockInvalidError>| result.is_ok())]
    #[case::valid_v2(2, |_: &mut NetworkPayloadEnvelope, _: &mut BlockHandler| {}, |result: &Result<(), BlockInvalidError>| result.is_ok())]
    #[case::valid_v3(3, |_: &mut NetworkPayloadEnvelope, _: &mut BlockHandler| {}, |result: &Result<(), BlockInvalidError>| result.is_ok())]
    #[case::valid_v4(4, |_: &mut NetworkPayloadEnvelope, _: &mut BlockHandler| {}, |result: &Result<(), BlockInvalidError>| result.is_ok())]
    #[case::timestamp_too_old(1, |envelope: &mut NetworkPayloadEnvelope, _: &mut BlockHandler| {
        envelope.payload.as_v1_mut().timestamp -= 61;
    }, |result: &Result<(), BlockInvalidError>| matches!(result, Err(BlockInvalidError::Timestamp { .. })))]
    #[case::timestamp_too_far_in_future(1, |envelope: &mut NetworkPayloadEnvelope, _: &mut BlockHandler| {
        envelope.payload.as_v1_mut().timestamp += 60;
    }, |result: &Result<(), BlockInvalidError>| matches!(result, Err(BlockInvalidError::Timestamp { .. })))]
    #[case::invalid_hash(1, |envelope: &mut NetworkPayloadEnvelope, _: &mut BlockHandler| {
        envelope.payload.as_v1_mut().block_hash = B256::ZERO;
    }, |result: &Result<(), BlockInvalidError>| matches!(result, Err(BlockInvalidError::BlockHash { .. })))]
    #[case::already_seen(1, |envelope: &mut NetworkPayloadEnvelope, handler: &mut BlockHandler| {
        assert!(handler.block_valid(envelope).is_ok());
    }, |result: &Result<(), BlockInvalidError>| matches!(result, Err(BlockInvalidError::BlockSeen { .. })))]
    #[case::already_seen_precedes_payload_validation(1, |envelope: &mut NetworkPayloadEnvelope, handler: &mut BlockHandler| {
        assert!(handler.block_valid(envelope).is_ok());
        envelope.payload.as_v1_mut().transactions = vec![Bytes::from_static(&[0xff])];
    }, |result: &Result<(), BlockInvalidError>| matches!(result, Err(BlockInvalidError::BlockSeen { .. })))]
    #[case::invalid_signature(1, |envelope: &mut NetworkPayloadEnvelope, _: &mut BlockHandler| {
        let mut signature_bytes = envelope.signature.as_bytes();
        signature_bytes[0] = !signature_bytes[0];
        envelope.signature = Signature::from_raw_array(&signature_bytes).unwrap();
    }, |result: &Result<(), BlockInvalidError>| matches!(result, Err(BlockInvalidError::Signature)))]
    #[case::invalid_signature_precedes_hash_validation(1, |envelope: &mut NetworkPayloadEnvelope, _: &mut BlockHandler| {
        envelope.payload.as_v1_mut().block_hash = B256::ZERO;
        let mut signature_bytes = envelope.signature.as_bytes();
        signature_bytes[0] = !signature_bytes[0];
        envelope.signature = Signature::from_raw_array(&signature_bytes).unwrap();
    }, |result: &Result<(), BlockInvalidError>| matches!(result, Err(BlockInvalidError::Signature)))]
    #[case::invalid_signer(1, |_: &mut NetworkPayloadEnvelope, handler: &mut BlockHandler| {
        let (_, unsafe_signer) = tokio::sync::watch::channel(Address::default());
        handler.signer_recv = unsafe_signer;
    }, |result: &Result<(), BlockInvalidError>| matches!(result, Err(BlockInvalidError::Signer { .. })))]
    fn test_block_validity(
        #[case] _version: u8,
        #[with(_version)] mut envelope: NetworkPayloadEnvelope,
        #[from(block_handler)] mut handler: BlockHandler,
        #[case] prepare: fn(&mut NetworkPayloadEnvelope, &mut BlockHandler),
        #[case] expected: fn(&Result<(), BlockInvalidError>) -> bool,
    ) {
        assert!(handler.seen_hashes.is_empty());
        prepare(&mut envelope, &mut handler);
        let result = handler.block_valid(&envelope);
        assert!(expected(&result), "unexpected validation result: {result:?}");
    }

    /// A signed, correctly hashed block the engine cannot import must not be accepted.
    #[rstest]
    #[case::l1_info_deposit(vec![l1_info_deposit()], |result: &Result<(), BlockInvalidError>| result.is_ok())]
    #[case::undecodable_l1_info_calldata(
        vec![TxDeposit {
            input: L1BlockInfoBedrock::default().encode_calldata().slice(..36),
            ..Default::default()
        }
        .into()],
        |result: &Result<(), BlockInvalidError>| matches!(
            result,
            Err(BlockInvalidError::InvalidL2BlockInfo(FromBlockError::BlockInfoDecodeError(_)))
        )
    )]
    #[case::first_transaction_not_a_deposit(
        vec![Signed::new_unhashed(TxEip1559::default(), Signature::test_signature()).into()],
        |result: &Result<(), BlockInvalidError>| matches!(
            result,
            Err(BlockInvalidError::InvalidL2BlockInfo(FromBlockError::FirstTxNonDeposit(2)))
        )
    )]
    #[case::no_transactions(
        vec![],
        |result: &Result<(), BlockInvalidError>| matches!(
            result,
            Err(BlockInvalidError::InvalidL2BlockInfo(FromBlockError::MissingL1InfoDeposit(_)))
        )
    )]
    fn test_first_transaction_must_be_l1_info_deposit(
        #[from(block_handler)] mut handler: BlockHandler,
        #[case] transactions: Vec<BaseTxEnvelope>,
        #[case] expected: fn(&Result<(), BlockInvalidError>) -> bool,
    ) {
        let mut block = v4_valid_block();
        block.body.transactions = transactions;
        block.header.transactions_root =
            alloy_consensus::proofs::calculate_transaction_root(&block.body.transactions);
        let envelope = NetworkPayloadEnvelope {
            payload: BaseExecutionPayload::V4(
                BaseExecutionPayloadV4::from_v3_with_withdrawals_root(
                    ExecutionPayloadV3::from_block_slow(&block),
                    block.header.withdrawals_root.unwrap(),
                ),
            ),
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: block.header.parent_beacon_block_root,
        };

        let result = handler.block_valid(&envelope);
        assert!(expected(&result), "unexpected validation result: {result:?}");
        // Rejected blocks are not recorded as seen, so they cannot suppress a valid one.
        assert_eq!(handler.seen_hashes.is_empty(), result.is_err());
    }

    #[test]
    fn test_cannot_have_too_many_blocks_for_the_same_height() {
        let first_block = v1_valid_block();

        let initial_height = first_block.header.number;

        let v1 = ExecutionPayloadV1::from_block_slow(&first_block);

        let payload = BaseExecutionPayload::V1(v1);
        let envelope = NetworkPayloadEnvelope {
            payload,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: None,
        };

        let msg = envelope.payload_hash.signature_message(8453);
        let signer = envelope.signature.recover_address_from_prehash(&msg).unwrap();
        let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
        let mut handler = BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            unsafe_signer,
        );

        assert!(handler.block_valid(&envelope).is_ok());

        let next_payloads = (0..BlockHandler::MAX_BLOCKS_TO_KEEP)
            .map(|_| {
                let mut block = v1_valid_block();
                // The blocks have the same height
                block.header.number = initial_height;

                let v1 = ExecutionPayloadV1::from_block_slow(&block);

                let payload = BaseExecutionPayload::V1(v1);
                NetworkPayloadEnvelope {
                    payload,
                    signature: Signature::test_signature(),
                    payload_hash: PayloadHash(B256::ZERO),
                    parent_beacon_block_root: None,
                }
            })
            .collect::<Vec<_>>();

        for envelope in &next_payloads[..next_payloads.len() - 1] {
            assert!(handler.block_valid(envelope).is_ok());
        }

        // The last envelope should fail
        assert!(matches!(
            handler.block_valid(next_payloads.last().unwrap()),
            Err(BlockInvalidError::TooManyBlocks { .. })
        ));

        // Already-seen blocks at a full height are ignored as duplicates rather than rejected.
        assert!(matches!(
            handler.block_valid(&envelope),
            Err(BlockInvalidError::BlockSeen { block_hash })
                if block_hash == envelope.payload.block_hash()
        ));
    }

    #[test]
    fn test_high_s_twin_short_circuits_at_block_seen() {
        const SECP256K1_N: U256 =
            uint!(0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256);

        let block = v4_valid_block();
        let payload =
            BaseExecutionPayload::V4(BaseExecutionPayloadV4::from_v3_with_withdrawals_root(
                ExecutionPayloadV3::from_block_slow(&block),
                block.header.withdrawals_root.unwrap(),
            ));
        let low_s = Signature::test_signature().normalized_s();
        assert!(low_s.normalize_s().is_none());
        let high_s = Signature::new(low_s.r(), SECP256K1_N - low_s.s(), !low_s.v());
        assert!(high_s.normalize_s().is_some());

        let low_wire = NetworkPayloadEnvelope {
            payload: payload.clone(),
            signature: low_s,
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: block.header.parent_beacon_block_root,
        }
        .encode_v4()
        .unwrap();
        let decoded_low = NetworkPayloadEnvelope::decode_v4(&low_wire).unwrap();

        let high_wire = NetworkPayloadEnvelope {
            payload,
            signature: high_s,
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: block.header.parent_beacon_block_root,
        }
        .encode_v4()
        .unwrap();
        let decoded_high = NetworkPayloadEnvelope::decode_v4(&high_wire).unwrap();
        assert_eq!(decoded_low.payload_hash, decoded_high.payload_hash);

        let msg = decoded_low.payload_hash.signature_message(8453);
        let signer = decoded_low.signature.recover_address_from_prehash(&msg).unwrap();
        assert_eq!(decoded_high.signature.recover_address_from_prehash(&msg).unwrap(), signer);

        let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
        let mut handler = BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            unsafe_signer,
        );

        assert!(handler.block_valid(&decoded_low).is_ok());
        assert!(matches!(
            handler.block_valid(&decoded_high),
            Err(BlockInvalidError::BlockSeen { block_hash })
                if block_hash == decoded_low.payload.block_hash()
        ));
    }

    /// If we specify a non empty parent beacon block root for blocks with v1/v2 payloads we
    /// get a hash mismatch error because the decoder enforces that these versions of the execution
    /// payload don't contain the parent beacon block root.
    #[test]
    fn test_v1_v2_block_invalid_parent_beacon_block_root() {
        let block = v1_valid_block();

        let v1 = ExecutionPayloadV1::from_block_slow(&block);

        let payload = BaseExecutionPayload::V1(v1);
        let envelope = NetworkPayloadEnvelope {
            payload,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: Some(B256::ZERO),
        };

        let msg = envelope.payload_hash.signature_message(8453);
        let signer = envelope.signature.recover_address_from_prehash(&msg).unwrap();
        let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
        let mut handler = BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            unsafe_signer,
        );

        assert!(matches!(handler.block_valid(&envelope), Err(BlockInvalidError::BlockHash { .. })));

        let block = v2_valid_block();

        let v2 = ExecutionPayloadV2::from_block_slow(&block);

        let payload = BaseExecutionPayload::V2(v2);
        let envelope = NetworkPayloadEnvelope {
            payload,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: Some(B256::ZERO),
        };

        let msg = envelope.payload_hash.signature_message(8453);
        let signer = envelope.signature.recover_address_from_prehash(&msg).unwrap();
        let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
        let mut handler = BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            unsafe_signer,
        );

        assert!(matches!(handler.block_valid(&envelope), Err(BlockInvalidError::BlockHash { .. })));
    }

    #[test]
    fn test_v2_non_empty_withdrawals() {
        let mut block = v2_valid_block();
        block.body.withdrawals = Some(vec![Withdrawal::default()].into());
        let withdrawals_root = alloy_consensus::proofs::calculate_withdrawals_root(
            &block.body.withdrawals.clone().unwrap_or_default(),
        );
        block.header.withdrawals_root = Some(withdrawals_root);

        let v2 = ExecutionPayloadV2::from_block_slow(&block);

        let payload = BaseExecutionPayload::V2(v2);
        let envelope = NetworkPayloadEnvelope {
            payload,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: None,
        };

        let msg = envelope.payload_hash.signature_message(8453);
        let signer = envelope.signature.recover_address_from_prehash(&msg).unwrap();
        let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
        let mut handler = BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            unsafe_signer,
        );

        assert!(matches!(
            handler.block_valid(&envelope),
            Err(BlockInvalidError::InvalidBlock(BasePayloadError::NonEmptyL1Withdrawals))
        ));
    }

    #[test]
    fn test_v3_non_empty_withdrawals() {
        let mut block = v3_valid_block();
        block.body.withdrawals = Some(vec![Withdrawal::default()].into());
        let withdrawals_root = alloy_consensus::proofs::calculate_withdrawals_root(
            &block.body.withdrawals.clone().unwrap_or_default(),
        );
        block.header.withdrawals_root = Some(withdrawals_root);

        let v3 = ExecutionPayloadV3::from_block_slow(&block);

        let payload = BaseExecutionPayload::V3(v3);
        let envelope = NetworkPayloadEnvelope {
            payload,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: Some(
                block.header.parent_beacon_block_root.unwrap_or_default(),
            ),
        };

        let msg = envelope.payload_hash.signature_message(8453);
        let signer = envelope.signature.recover_address_from_prehash(&msg).unwrap();
        let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
        let mut handler = BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            unsafe_signer,
        );

        assert!(matches!(
            handler.block_valid(&envelope),
            Err(BlockInvalidError::InvalidBlock(BasePayloadError::NonEmptyL1Withdrawals))
        ));
    }

    #[test]
    fn test_v3_gas_params() {
        let mut block = v3_valid_block();
        block.header.blob_gas_used = Some(1);

        let v3 = ExecutionPayloadV3::from_block_slow(&block);

        let payload = BaseExecutionPayload::V3(v3);
        let envelope = NetworkPayloadEnvelope {
            payload,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: Some(
                block.header.parent_beacon_block_root.unwrap_or_default(),
            ),
        };

        let msg = envelope.payload_hash.signature_message(8453);
        let signer = envelope.signature.recover_address_from_prehash(&msg).unwrap();
        let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
        let mut handler = BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            unsafe_signer,
        );

        assert!(matches!(handler.block_valid(&envelope), Err(BlockInvalidError::BlobGasUsed)));

        block.header.blob_gas_used = Some(0);
        block.header.excess_blob_gas = Some(1);

        let v3 = ExecutionPayloadV3::from_block_slow(&block);

        let payload = BaseExecutionPayload::V3(v3);
        let envelope = NetworkPayloadEnvelope {
            payload,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: Some(
                block.header.parent_beacon_block_root.unwrap_or_default(),
            ),
        };

        assert!(matches!(handler.block_valid(&envelope), Err(BlockInvalidError::ExcessBlobGas)));
    }

    #[test]
    #[cfg(feature = "metrics")]
    fn test_metrics_instrumentation() {
        // This test verifies that metrics code compiles and doesn't panic
        // The actual metric values would require a metrics registry setup in a real test
        // environment

        let block = v1_valid_block();
        let v1 = ExecutionPayloadV1::from_block_slow(&block);
        let payload = BaseExecutionPayload::V1(v1);
        let envelope = NetworkPayloadEnvelope {
            payload,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: None,
        };

        let msg = envelope.payload_hash.signature_message(8453);
        let signer = envelope.signature.recover_address_from_prehash(&msg).unwrap();
        let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
        let mut handler = BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            unsafe_signer,
        );

        // Test successful validation metrics
        assert!(handler.block_valid(&envelope).is_ok());

        // Test failed validation metrics
        let mut invalid_block = v1_valid_block();
        invalid_block.header.timestamp = 0; // Invalid timestamp

        let v1_invalid = ExecutionPayloadV1::from_block_slow(&invalid_block);
        let payload_invalid = BaseExecutionPayload::V1(v1_invalid);
        let envelope_invalid = NetworkPayloadEnvelope {
            payload: payload_invalid,
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: None,
        };

        // This should increment failure metrics
        assert!(handler.block_valid(&envelope_invalid).is_err());
    }
}
