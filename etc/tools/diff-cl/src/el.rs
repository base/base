//! A mock L2 execution layer. It speaks the Engine API and the `eth_getBlockBy*` calls a
//! consensus client makes, "executes" payload attributes deterministically (no state: the state
//! root chains the transaction roots), and records what the client asked of it.
//!
//! Building from attributes rejects (`INVALID`) attributes whose transactions do not decode or
//! whose user transactions have no valid signature, the way a real EL refuses them. In replay
//! mode, a built block whose transactions match the real block at that height becomes the real
//! block, so derivation continues on real hashes.

use std::{collections::HashMap, sync::Arc};

use alloy_consensus::{
    Block, BlockBody, EMPTY_OMMER_ROOT_HASH, EMPTY_ROOT_HASH, Header, proofs,
    transaction::{Recovered, SignerRecoverable},
};
use alloy_eips::{
    eip1559::BaseFeeParams,
    eip2718::{Decodable2718, Encodable2718},
    eip7685::{EMPTY_REQUESTS_HASH, Requests},
};
use alloy_primitives::{B256, Bytes, U256, keccak256};
use alloy_rpc_types_engine::{
    BlobsBundleV1, BlobsBundleV2, ExecutionPayloadEnvelopeV2, ExecutionPayloadFieldV2,
    ExecutionPayloadInputV2, ExecutionPayloadV3, ForkchoiceState, ForkchoiceUpdated, PayloadId,
    PayloadStatus, PayloadStatusEnum,
};
use alloy_rpc_types_eth::{Block as RpcBlock, BlockTransactions, Header as RpcHeader};
use base_common_consensus::BaseTxEnvelope;
use base_common_genesis::{BaseFeature, RollupConfig};
use base_common_rpc_types::Transaction as BaseRpcTransaction;
use base_common_rpc_types_engine::{
    BaseExecutionPayload, BaseExecutionPayloadEnvelope, BaseExecutionPayloadEnvelopeV3,
    BaseExecutionPayloadEnvelopeV4, BaseExecutionPayloadEnvelopeV5, BaseExecutionPayloadV4,
    BasePayloadAttributes, ExecutionData,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::RpcError;

/// An L2 block the EL holds.
#[derive(Clone, Debug)]
pub struct L2Block {
    /// The block.
    pub block: Block<BaseTxEnvelope>,
    /// Its hash.
    pub hash: B256,
}

impl L2Block {
    /// Seals `block`.
    pub fn new(block: Block<BaseTxEnvelope>) -> Self {
        let hash = block.header.hash_slow();
        Self { block, hash }
    }

    /// The block number.
    pub const fn number(&self) -> u64 {
        self.block.header.number
    }

    /// Decodes a stored block.
    pub fn from_known(known: &crate::KnownL2Block) -> eyre::Result<Self> {
        let transactions = known
            .txs
            .iter()
            .map(|tx| BaseTxEnvelope::decode_2718(&mut tx.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let withdrawals = known.header.withdrawals_root.map(|_| Default::default());
        Ok(Self::new(Block {
            header: known.header.clone(),
            body: BlockBody { transactions, ommers: vec![], withdrawals },
        }))
    }

    /// The block as a gossiped payload envelope.
    pub fn envelope(&self) -> BaseExecutionPayloadEnvelope {
        let (payload, _) = BaseExecutionPayload::from_block_unchecked(self.hash, &self.block);
        BaseExecutionPayloadEnvelope {
            parent_beacon_block_root: self.block.header.parent_beacon_block_root,
            execution_payload: payload,
        }
    }

    /// The block as `eth_getBlockBy*` returns it.
    pub fn rpc(&self, full: bool) -> Value {
        let number = self.number();
        let transactions = if full {
            BlockTransactions::Full(
                self.block
                    .body
                    .transactions
                    .iter()
                    .enumerate()
                    .map(|(i, tx)| {
                        let from = match tx {
                            BaseTxEnvelope::Deposit(d) => d.from,
                            tx => tx.recover_signer().unwrap_or_default(),
                        };
                        BaseRpcTransaction {
                            inner: alloy_rpc_types_eth::Transaction {
                                inner: Recovered::new_unchecked(tx.clone(), from),
                                block_hash: Some(self.hash),
                                block_number: Some(number),
                                block_timestamp: Some(self.block.header.timestamp),
                                effective_gas_price: Some(0),
                                transaction_index: Some(i as u64),
                            },
                            block_timestamp_ms: None,
                            deposit_nonce: None,
                            deposit_receipt_version: None,
                        }
                    })
                    .collect(),
            )
        } else {
            BlockTransactions::Hashes(
                self.block.body.transactions.iter().map(|tx| tx.tx_hash()).collect(),
            )
        };
        let block = RpcBlock {
            header: RpcHeader {
                hash: self.hash,
                inner: self.block.header.clone(),
                total_difficulty: Some(U256::ZERO),
                size: Some(U256::ZERO),
            },
            uncles: vec![],
            transactions,
            withdrawals: self.block.body.withdrawals.clone(),
        };
        serde_json::to_value(block).expect("block serializes")
    }
}

/// One thing a consensus client asked of the EL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum ElEvent {
    /// A block built from payload attributes (forkchoice update with attributes).
    Built {
        /// Engine API method.
        method: String,
        /// Parent block hash.
        parent: B256,
        /// Block number.
        number: u64,
        /// The attributes as sent.
        attributes: Value,
        /// Resulting block hash, or the rejection.
        result: String,
    },
    /// A payload inserted with `newPayload`.
    Inserted {
        /// Engine API method.
        method: String,
        /// Block number.
        number: u64,
        /// Block hash.
        hash: B256,
        /// Status returned.
        status: String,
    },
    /// A forkchoice update.
    Forkchoice {
        /// Engine API method.
        method: String,
        /// Head, safe, finalized.
        state: [B256; 3],
        /// Status returned.
        status: String,
    },
}

/// The mock EL.
#[derive(Debug)]
pub struct MockEl {
    cfg: Arc<RollupConfig>,
    blocks: HashMap<B256, Arc<L2Block>>,
    /// Canonical chain hashes indexed by `number - first`.
    canonical: Vec<B256>,
    first: u64,
    safe: B256,
    finalized: B256,
    payloads: HashMap<PayloadId, Arc<L2Block>>,
    known: HashMap<u64, Arc<L2Block>>,
    /// Every request recorded, drained by the harness after each op.
    pub events: Vec<ElEvent>,
}

impl MockEl {
    /// An EL whose chain is `chain` (oldest first, contiguous), with `safe` and `finalized`
    /// labels, and `known` real blocks to adopt in replay mode.
    pub fn new(
        cfg: Arc<RollupConfig>,
        chain: Vec<L2Block>,
        safe: B256,
        finalized: B256,
        known: Vec<L2Block>,
    ) -> Self {
        let first = chain.first().map(|b| b.number()).unwrap_or_default();
        let canonical = chain.iter().map(|b| b.hash).collect();
        let blocks = chain.into_iter().map(|b| (b.hash, Arc::new(b))).collect();
        let known = known.into_iter().map(|b| (b.number(), Arc::new(b))).collect();
        Self {
            cfg,
            blocks,
            canonical,
            first,
            safe,
            finalized,
            payloads: HashMap::new(),
            known,
            events: vec![],
        }
    }

    /// The head block.
    pub fn head(&self) -> Arc<L2Block> {
        Arc::clone(&self.blocks[self.canonical.last().expect("chain is never empty")])
    }

    /// The forkchoice: head, safe, finalized.
    pub fn forkchoice(&self) -> [B256; 3] {
        [self.head().hash, self.safe, self.finalized]
    }

    /// A block by hash.
    pub fn block(&self, hash: &B256) -> Option<Arc<L2Block>> {
        self.blocks.get(hash).cloned()
    }

    /// The canonical block at `number`.
    pub fn by_number(&self, number: u64) -> Option<Arc<L2Block>> {
        let i = number.checked_sub(self.first)?;
        self.canonical.get(i as usize).map(|h| Arc::clone(&self.blocks[h]))
    }

    fn set_head(&mut self, hash: B256) {
        let mut chain = vec![];
        let mut cursor = hash;
        loop {
            let block = &self.blocks[&cursor];
            let n = block.number();
            if n < self.first {
                break;
            }
            let i = (n - self.first) as usize;
            if self.canonical.get(i) == Some(&cursor) {
                self.canonical.truncate(i + 1);
                break;
            }
            chain.push(cursor);
            if n == self.first || !self.blocks.contains_key(&block.block.header.parent_hash) {
                self.canonical.truncate(i);
                break;
            }
            cursor = block.block.header.parent_hash;
        }
        self.canonical.extend(chain.into_iter().rev());
    }

    /// Builds the block `attributes` describe on top of `parent`, or says why the EL refuses.
    pub fn build(
        &self,
        parent: &L2Block,
        attributes: &BasePayloadAttributes,
    ) -> Result<L2Block, String> {
        let mut txs = vec![];
        for raw in attributes.transactions.iter().flatten() {
            let tx = BaseTxEnvelope::decode_2718_exact(raw.as_ref())
                .map_err(|e| format!("undecodable transaction: {e}"))?;
            if !tx.is_deposit() && tx.recover_signer().is_err() {
                return Err("invalid transaction signature".into());
            }
            txs.push(tx);
        }
        let pa = &attributes.payload_attributes;
        let number = parent.number() + 1;
        if let Some(real) = self.known.get(&number) {
            let real_txs: Vec<Bytes> =
                real.block.body.transactions.iter().map(|t| t.encoded_2718().into()).collect();
            if real.block.header.parent_hash == parent.hash
                && real.block.header.timestamp == pa.timestamp
                && attributes.transactions.as_deref().unwrap_or_default() == real_txs.as_slice()
            {
                return Ok((**real).clone());
            }
        }
        let transactions_root = proofs::ordered_trie_root_with_encoder(&txs, |tx, buf| {
            tx.encode_2718(buf);
        });
        let fee = &self.cfg.chain_op_config;
        let default_params = BaseFeeParams::new(
            fee.eip1559_denominator_canyon as u128,
            fee.eip1559_elasticity as u128,
        );
        let extra_data =
            if self.cfg.is_feature_active_cascading(BaseFeature::MinBaseFee, pa.timestamp) {
                attributes.get_jovian_extra_data(default_params).map_err(|e| e.to_string())?
            } else if self
                .cfg
                .is_feature_active_cascading(BaseFeature::DynamicBaseFeeParameters, pa.timestamp)
            {
                attributes.get_holocene_extra_data(default_params).map_err(|e| e.to_string())?
            } else {
                Bytes::new()
            };
        let isthmus =
            self.cfg.is_feature_active_cascading(BaseFeature::EmptyRequestsHash, pa.timestamp);
        let header = Header {
            parent_hash: parent.hash,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            beneficiary: pa.suggested_fee_recipient,
            state_root: keccak256([parent.block.header.state_root, transactions_root].concat()),
            transactions_root,
            receipts_root: EMPTY_ROOT_HASH,
            logs_bloom: Default::default(),
            difficulty: U256::ZERO,
            number,
            gas_limit: attributes.gas_limit.unwrap_or(parent.block.header.gas_limit),
            gas_used: 0,
            timestamp: pa.timestamp,
            extra_data,
            mix_hash: pa.prev_randao,
            nonce: Default::default(),
            base_fee_per_gas: Some(1),
            withdrawals_root: pa.withdrawals.as_ref().map(|_| EMPTY_ROOT_HASH),
            blob_gas_used: pa.parent_beacon_block_root.map(|_| 0),
            excess_blob_gas: pa.parent_beacon_block_root.map(|_| 0),
            parent_beacon_block_root: pa.parent_beacon_block_root,
            requests_hash: isthmus.then_some(EMPTY_REQUESTS_HASH),
            block_access_list_hash: None,
            slot_number: None,
        };
        Ok(L2Block::new(Block {
            header,
            body: BlockBody {
                transactions: txs,
                ommers: vec![],
                withdrawals: pa.withdrawals.clone().map(Into::into),
            },
        }))
    }

    /// Inserts a block (for the harness: unsafe payloads it builds itself).
    pub fn insert(&mut self, block: L2Block) {
        self.blocks.insert(block.hash, Arc::new(block));
    }

    fn forkchoice_updated(
        &mut self,
        method: &str,
        state: ForkchoiceState,
        attributes: Option<BasePayloadAttributes>,
    ) -> Result<ForkchoiceUpdated, RpcError> {
        let fcs = [state.head_block_hash, state.safe_block_hash, state.finalized_block_hash];
        let Some(head) = self.blocks.get(&state.head_block_hash).cloned() else {
            self.events.push(ElEvent::Forkchoice {
                method: method.into(),
                state: fcs,
                status: "SYNCING".into(),
            });
            return Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Syncing));
        };
        for label in [state.safe_block_hash, state.finalized_block_hash] {
            if !label.is_zero() && !self.blocks.contains_key(&label) {
                self.events.push(ElEvent::Forkchoice {
                    method: method.into(),
                    state: fcs,
                    status: "INVALID_FORKCHOICE_STATE".into(),
                });
                return Err(RpcError { code: -38002, message: "Invalid forkchoice state".into() });
            }
        }
        // As reth: the head becomes canonical first, then the finalized and then the safe label
        // must be canonical blocks, or the update fails there (keeping what it already applied).
        // A zero safe or finalized hash leaves that label where it is.
        self.set_head(head.hash);
        for (label, finalized) in
            [(state.finalized_block_hash, true), (state.safe_block_hash, false)]
        {
            if label.is_zero() {
                continue;
            }
            let number = self.blocks[&label].number();
            if self.by_number(number).is_none_or(|b| b.hash != label) {
                self.events.push(ElEvent::Forkchoice {
                    method: method.into(),
                    state: fcs,
                    status: "INVALID_FORKCHOICE_STATE".into(),
                });
                return Err(RpcError { code: -38002, message: "Invalid forkchoice state".into() });
            }
            if finalized {
                self.finalized = label;
            } else {
                self.safe = label;
            }
        }
        self.events.push(ElEvent::Forkchoice {
            method: method.into(),
            state: fcs,
            status: "VALID".into(),
        });
        let mut response = ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid)
            .with_latest_valid_hash(head.hash);
        if let Some(attributes) = attributes {
            let attributes_json = serde_json::to_value(&attributes).expect("attributes serialize");
            match self.build(&head, &attributes) {
                Ok(block) => {
                    let id = PayloadId::new(
                        keccak256([head.hash.as_slice(), block.hash.as_slice()].concat())[..8]
                            .try_into()
                            .expect("8 bytes"),
                    );
                    self.events.push(ElEvent::Built {
                        method: method.into(),
                        parent: head.hash,
                        number: block.number(),
                        attributes: attributes_json,
                        result: block.hash.to_string(),
                    });
                    self.payloads.insert(id, Arc::new(block));
                    response = response.with_payload_id(id);
                }
                Err(error) => {
                    self.events.push(ElEvent::Built {
                        method: method.into(),
                        parent: head.hash,
                        number: head.number() + 1,
                        attributes: attributes_json,
                        result: format!("INVALID: {error}"),
                    });
                    response = ForkchoiceUpdated::new(PayloadStatus::new(
                        PayloadStatusEnum::Invalid { validation_error: error },
                        Some(head.hash),
                    ));
                }
            }
        }
        Ok(response)
    }

    fn new_payload(&mut self, method: &str, data: ExecutionData) -> PayloadStatus {
        let hash = data.payload.block_hash();
        let number = data.payload.block_number();
        let status = if self.blocks.contains_key(&hash) {
            PayloadStatus::new(PayloadStatusEnum::Valid, Some(hash))
        } else if let Some(built) = self.payloads.values().find(|b| b.hash == hash).cloned() {
            self.blocks.insert(hash, built);
            PayloadStatus::new(PayloadStatusEnum::Valid, Some(hash))
        } else {
            match data.payload.clone().try_into_block_with_sidecar::<BaseTxEnvelope>(&data.sidecar)
            {
                Ok(block) if block.header.hash_slow() != hash => PayloadStatus::new(
                    PayloadStatusEnum::Invalid { validation_error: "block hash mismatch".into() },
                    None,
                ),
                Ok(block) => {
                    if self.blocks.contains_key(&block.header.parent_hash) {
                        self.blocks.insert(hash, Arc::new(L2Block { block, hash }));
                        PayloadStatus::new(PayloadStatusEnum::Valid, Some(hash))
                    } else {
                        PayloadStatus::from_status(PayloadStatusEnum::Syncing)
                    }
                }
                Err(e) => PayloadStatus::new(
                    PayloadStatusEnum::Invalid { validation_error: e.to_string() },
                    None,
                ),
            }
        };
        self.events.push(ElEvent::Inserted {
            method: method.into(),
            number,
            hash,
            status: status.status.as_str().to_string(),
        });
        status
    }

    fn get_payload(&self, method: &str, id: PayloadId) -> Result<Value, RpcError> {
        let block = self
            .payloads
            .get(&id)
            .ok_or_else(|| RpcError { code: -38001, message: "Unknown payload".into() })?;
        let (payload, _) = BaseExecutionPayload::from_block_unchecked(block.hash, &block.block);
        let beacon_root = block.block.header.parent_beacon_block_root.unwrap_or_default();
        let v3 = |p: &BaseExecutionPayload| match p {
            BaseExecutionPayload::V3(v3) => v3.clone(),
            BaseExecutionPayload::V4(v4) => v4.payload_inner.clone(),
            _ => ExecutionPayloadV3::from_block_unchecked(block.hash, &block.block),
        };
        let v4 = |p: &BaseExecutionPayload| match p {
            BaseExecutionPayload::V4(v4) => v4.clone(),
            p => BaseExecutionPayloadV4::from_v3_with_withdrawals_root(v3(p), EMPTY_ROOT_HASH),
        };
        Ok(match method {
            "engine_getPayloadV2" => serde_json::to_value(ExecutionPayloadEnvelopeV2 {
                execution_payload: match &payload {
                    BaseExecutionPayload::V1(v1) => ExecutionPayloadFieldV2::V1(v1.clone()),
                    p => ExecutionPayloadFieldV2::V2(v3(p).payload_inner),
                },
                block_value: U256::ZERO,
            }),
            "engine_getPayloadV3" => serde_json::to_value(BaseExecutionPayloadEnvelopeV3 {
                execution_payload: v3(&payload),
                block_value: U256::ZERO,
                blobs_bundle: BlobsBundleV1::empty(),
                should_override_builder: false,
                parent_beacon_block_root: beacon_root,
            }),
            "engine_getPayloadV4" => serde_json::to_value(BaseExecutionPayloadEnvelopeV4 {
                execution_payload: v4(&payload),
                block_value: U256::ZERO,
                blobs_bundle: BlobsBundleV1::empty(),
                should_override_builder: false,
                parent_beacon_block_root: beacon_root,
                execution_requests: vec![],
            }),
            _ => serde_json::to_value(BaseExecutionPayloadEnvelopeV5 {
                execution_payload: v4(&payload),
                block_value: U256::ZERO,
                blobs_bundle: BlobsBundleV2::empty(),
                should_override_builder: false,
                execution_requests: vec![],
            }),
        }
        .expect("payload serializes"))
    }

    fn label(&self, tag: &str) -> Result<Option<Arc<L2Block>>, RpcError> {
        Ok(match tag {
            "latest" | "pending" => Some(self.head()),
            "safe" => self.blocks.get(&self.safe).cloned(),
            "finalized" => self.blocks.get(&self.finalized).cloned(),
            "earliest" => self.by_number(self.first),
            n => self.by_number(crate::l1::parse_quantity(n)?),
        })
    }

    /// Answers one JSON-RPC call.
    pub fn handle(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let p = |i: usize| params.get(i).cloned().unwrap_or(Value::Null);
        fn to<T: Serialize>(v: &T) -> Value {
            serde_json::to_value(v).expect("serializes")
        }
        fn de<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, RpcError> {
            serde_json::from_value(v).map_err(|e| RpcError::invalid(&e.to_string()))
        }
        match method {
            "eth_chainId" => Ok(json!(format!("{:#x}", self.cfg.l2_chain_id.id()))),
            "eth_syncing" => Ok(json!(false)),
            "eth_blockNumber" => Ok(json!(format!("{:#x}", self.head().number()))),
            "eth_getBlockByNumber" => {
                let full = p(1).as_bool().unwrap_or(false);
                let tag = p(0);
                Ok(self
                    .label(tag.as_str().ok_or_else(|| RpcError::invalid("tag"))?)?
                    .map(|b| b.rpc(full))
                    .unwrap_or(Value::Null))
            }
            "eth_getBlockByHash" => {
                let full = p(1).as_bool().unwrap_or(false);
                let hash: B256 = de(p(0))?;
                Ok(self.blocks.get(&hash).map(|b| b.rpc(full)).unwrap_or(Value::Null))
            }
            "engine_forkchoiceUpdatedV1"
            | "engine_forkchoiceUpdatedV2"
            | "engine_forkchoiceUpdatedV3"
            | "engine_forkchoiceUpdatedV4" => {
                let state: ForkchoiceState = de(p(0))?;
                let attributes: Option<BasePayloadAttributes> = de(p(1))?;
                self.forkchoice_updated(method, state, attributes).map(|r| to(&r))
            }
            "engine_newPayloadV2" => {
                let payload: ExecutionPayloadInputV2 = de(p(0))?;
                Ok(to(&self.new_payload(method, ExecutionData::v2(payload))))
            }
            "engine_newPayloadV3" => {
                let payload: ExecutionPayloadV3 = de(p(0))?;
                let hashes: Vec<B256> = de(p(1))?;
                let root: B256 = de(p(2))?;
                Ok(to(&self.new_payload(method, ExecutionData::v3(payload, hashes, root))))
            }
            "engine_newPayloadV4" | "engine_newPayloadV5" => {
                let payload: BaseExecutionPayloadV4 = de(p(0))?;
                let hashes: Vec<B256> = de(p(1))?;
                let root: B256 = de(p(2))?;
                let requests: Vec<Bytes> = de(p(3)).unwrap_or_default();
                let data = ExecutionData::v4(payload, hashes, root, Requests::new(requests));
                Ok(to(&self.new_payload(method, data)))
            }
            "engine_getPayloadV2"
            | "engine_getPayloadV3"
            | "engine_getPayloadV4"
            | "engine_getPayloadV5" => self.get_payload(method, de(p(0))?),
            "engine_exchangeCapabilities" => Ok(p(0)),
            "engine_getClientVersionV1" => Ok(json!([{
                "code": "MK", "name": "mock-el", "version": "0", "commit": "00000000"
            }])),
            _ => Err(RpcError::method_not_found(method)),
        }
    }
}
