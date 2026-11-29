//! The L1 a case runs on: blocks with receipts and blobs, the labels the harness moves between
//! ops, and the JSON-RPC and beacon API views both consensus clients read it through.

use std::{collections::HashMap, sync::Arc};

use alloy_consensus::{
    Header, ReceiptEnvelope, Transaction as _, TxEnvelope, transaction::SignerRecoverable,
};
use alloy_eips::{
    eip2718::{Decodable2718, Encodable2718},
    eip4844::Blob,
};
use alloy_primitives::{Address, B256, Bytes};
use alloy_rpc_types_eth::{
    Block as RpcBlock, BlockTransactions, Header as RpcHeader, Log as RpcLog,
    Transaction as RpcTransaction, TransactionReceipt,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::RpcError;

/// One L1 block as a case stores it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct L1BlockData {
    /// The header; the block hash is its hash.
    pub header: Header,
    /// EIP-2718 encoded transactions.
    pub txs: Vec<Bytes>,
    /// EIP-2718 encoded receipts, one per transaction.
    pub receipts: Vec<Bytes>,
    /// The blobs the beacon node serves for this block's slot, in transaction order.
    #[serde(default)]
    pub blobs: Vec<Bytes>,
    /// The beacon node has no block at this slot (it answers 404).
    #[serde(default)]
    pub beacon_missing: bool,
}

/// An L1 block with decoded contents.
#[derive(Clone, Debug)]
pub struct L1Block {
    /// The stored form.
    pub data: L1BlockData,
    /// The block hash.
    pub hash: B256,
    /// Decoded transactions.
    pub txs: Vec<TxEnvelope>,
    /// Transaction senders.
    pub senders: Vec<Address>,
    /// Decoded receipts.
    pub receipts: Vec<ReceiptEnvelope>,
}

impl L1Block {
    /// Decodes a stored block.
    pub fn new(data: L1BlockData) -> eyre::Result<Self> {
        let hash = data.header.hash_slow();
        let txs = data
            .txs
            .iter()
            .map(|tx| TxEnvelope::decode_2718(&mut tx.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let senders = txs.iter().map(|tx| tx.recover_signer().unwrap_or_default()).collect();
        let receipts = data
            .receipts
            .iter()
            .map(|r| ReceiptEnvelope::decode_2718(&mut r.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { data, hash, txs, senders, receipts })
    }

    /// The block number.
    pub const fn number(&self) -> u64 {
        self.data.header.number
    }

    /// The block as `eth_getBlockBy*` returns it.
    pub fn rpc(&self, full: bool) -> Value {
        let transactions = if full {
            BlockTransactions::Full(
                self.txs
                    .iter()
                    .zip(&self.senders)
                    .enumerate()
                    .map(|(i, (tx, from))| self.rpc_tx(i, tx, *from))
                    .collect(),
            )
        } else {
            BlockTransactions::Hashes(self.txs.iter().map(|tx| *tx.tx_hash()).collect())
        };
        let size = alloy_rlp::encode(&self.data.header).len() as u64;
        let block = RpcBlock {
            header: RpcHeader {
                hash: self.hash,
                inner: self.data.header.clone(),
                total_difficulty: Some(Default::default()),
                size: Some(alloy_primitives::U256::from(size)),
            },
            uncles: vec![],
            transactions,
            withdrawals: self.data.header.withdrawals_root.map(|_| Default::default()),
        };
        serde_json::to_value(block).expect("block serializes")
    }

    fn rpc_tx(&self, index: usize, tx: &TxEnvelope, from: Address) -> RpcTransaction {
        let base_fee = self.data.header.base_fee_per_gas;
        RpcTransaction {
            inner: alloy_consensus::transaction::Recovered::new_unchecked(tx.clone(), from),
            block_hash: Some(self.hash),
            block_number: Some(self.number()),
            block_timestamp: Some(self.data.header.timestamp),
            transaction_index: Some(index as u64),
            effective_gas_price: Some(tx.effective_gas_price(base_fee)),
        }
    }

    /// The receipt of transaction `index` as `eth_getTransactionReceipt` returns it.
    pub fn rpc_receipt(&self, index: usize) -> Value {
        let tx = &self.txs[index];
        let tx_hash = *tx.tx_hash();
        let mut log_index = self.receipts[..index].iter().map(|r| r.logs().len() as u64).sum();
        let gas_before =
            if index == 0 { 0 } else { self.receipts[index - 1].cumulative_gas_used() };
        let receipt = &self.receipts[index];
        let inner = receipt.clone().map_logs(|log| {
            let rpc = RpcLog {
                inner: log,
                block_hash: Some(self.hash),
                block_number: Some(self.number()),
                block_timestamp: Some(self.data.header.timestamp),
                transaction_hash: Some(tx_hash),
                transaction_index: Some(index as u64),
                log_index: Some(log_index),
                removed: false,
            };
            log_index += 1;
            rpc
        });
        let blob_gas_used = tx.blob_versioned_hashes().map(|h| h.len() as u64 * 131072);
        let receipt = TransactionReceipt {
            inner,
            transaction_hash: tx_hash,
            transaction_index: Some(index as u64),
            block_hash: Some(self.hash),
            block_number: Some(self.number()),
            gas_used: receipt.cumulative_gas_used().saturating_sub(gas_before),
            effective_gas_price: tx.effective_gas_price(self.data.header.base_fee_per_gas),
            blob_gas_used,
            blob_gas_price: blob_gas_used.map(|_| 1),
            from: self.senders[index],
            to: tx.to(),
            contract_address: None,
        };
        serde_json::to_value(receipt).expect("receipt serializes")
    }
}

/// The L1 as one client sees it: every block ever produced (reorged-out ones stay readable by
/// hash), the canonical chain ending at the head, and the safe and finalized labels.
#[derive(Clone, Debug, Default)]
pub struct L1View {
    /// Every block, by hash.
    pub blocks: HashMap<B256, Arc<L1Block>>,
    /// The canonical chain by number, ending at the head.
    pub canonical: Vec<B256>,
    /// Number of the first block in `canonical`.
    pub first: u64,
    /// Safe label.
    pub safe: Option<B256>,
    /// Finalized label.
    pub finalized: Option<B256>,
    /// Beacon genesis time.
    pub beacon_genesis: u64,
    /// L1 chain id.
    pub chain_id: u64,
    /// A pending branch switch on a by-number read (see `ReadSwitch`).
    pub switch: Option<ReadSwitch>,
    /// This client's requests about the switch's blocks and slot, once a switch is armed.
    pub trace: Vec<String>,
}

/// Switches the canonical chain to `to` right after the `reads`th header read of `block` (an
/// `eth_getBlockByNumber` by quantity, not tag, without full transactions): the client got
/// `block`'s header and its next read, such as the blob fetch, already sees the other branch.
/// Each client has its own count.
#[derive(Clone, Debug)]
pub struct ReadSwitch {
    /// The block whose reads are counted.
    pub block: Arc<L1Block>,
    /// The by-number read that fires the switch, from 1.
    pub reads: u32,
    /// The head of the branch served after it.
    pub to: Arc<L1Block>,
    /// Reads of `block` so far.
    pub seen: u32,
    /// How long the server holds the answer to the read that fires the switch, serving other
    /// requests from the old branch meanwhile, before it switches and answers. Zero switches
    /// at once.
    pub hold: std::time::Duration,
    /// Whether the switch fired.
    pub fired: bool,
    /// The switch fired with a hold and waits for the server to apply it.
    pub pending: bool,
    /// The CL was told `block` is the head; the next head move disarms an unfired switch.
    pub reported: bool,
    /// When the switch was armed, for the trace.
    pub armed: std::time::Instant,
}

/// Seconds per beacon slot.
pub const SECONDS_PER_SLOT: u64 = 12;

impl L1View {
    /// Builds a view over `blocks` with no head yet.
    pub fn new(
        blocks: impl IntoIterator<Item = Arc<L1Block>>,
        beacon_genesis: u64,
        chain_id: u64,
    ) -> Self {
        let blocks = blocks.into_iter().map(|b| (b.hash, b)).collect();
        Self { blocks, beacon_genesis, chain_id, ..Default::default() }
    }

    /// Moves the head to `hash`; the canonical chain becomes its ancestry.
    pub fn set_head(&mut self, hash: B256) -> eyre::Result<()> {
        let mut chain = vec![];
        let mut cursor = Some(hash);
        while let Some(h) = cursor {
            let Some(block) = self.blocks.get(&h) else { break };
            chain.push(h);
            cursor = (block.number() > 0).then_some(block.data.header.parent_hash);
        }
        eyre::ensure!(!chain.is_empty(), "unknown L1 head {hash}");
        chain.reverse();
        self.first = self.blocks[&chain[0]].number();
        self.canonical = chain;
        Ok(())
    }

    /// Answers one L1 JSON-RPC call, counting and tracing it for an armed `ReadSwitch`.
    pub fn serve(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let result = self.handle(method, params);
        let Some(switch) = self.switch.as_mut() else { return result };
        let number = format!("{:#x}", switch.block.number());
        let block = format!("{:#x}", switch.block.hash);
        let side = format!("{:#x}", switch.to.hash);
        let text = params.to_string();
        let by_number = params.get(0).and_then(Value::as_str) == Some(number.as_str());
        if !by_number && !text.contains(&block) && !text.contains(&side) {
            return result;
        }
        let answer = match &result {
            Ok(Value::Array(items)) => format!("{} items", items.len()),
            Ok(v) => v.get("hash").and_then(Value::as_str).map_or_else(
                || if v.is_null() { "null".into() } else { "ok".into() },
                |h| match h {
                    h if h == block => "X".into(),
                    h if h == side => "side tip".into(),
                    h => h[..10].to_string(),
                },
            ),
            Err(e) => format!("error {e:?}"),
        };
        // Header reads only: a prefetcher's full-block read is not the traversal's header read.
        let fire = method == "eth_getBlockByNumber"
            && by_number
            && params.get(1).and_then(Value::as_bool) != Some(true)
            && !switch.fired
            && answer == "X"
            && {
                switch.seen += 1;
                switch.seen == switch.reads
            };
        self.trace.push(format!(
            "{:>6}ms {method} {text} -> {answer}{}",
            switch.armed.elapsed().as_millis(),
            if fire { "  [switch]" } else { "" }
        ));
        if fire {
            switch.fired = true;
            if switch.hold.is_zero() {
                self.apply_switch();
            } else {
                switch.pending = true;
            }
        }
        result
    }

    /// Takes a fired switch's hold, leaving the switch for `apply_switch`.
    pub fn take_pending_switch(&mut self) -> Option<std::time::Duration> {
        let switch = self.switch.as_mut().filter(|s| s.pending)?;
        switch.pending = false;
        Some(switch.hold)
    }

    /// Serves the switch's branch.
    pub fn apply_switch(&mut self) {
        let Some(switch) = &self.switch else { return };
        let to = switch.to.hash;
        let elapsed = switch.armed.elapsed().as_millis();
        self.set_head(to).expect("side branch is known");
        self.safe = Some(to);
        self.trace.push(format!("{elapsed:>6}ms (switched to the side branch)"));
    }

    /// Answers one beacon API GET, tracing requests for the slot of an armed `ReadSwitch`.
    pub fn serve_beacon(&mut self, path: &str, query: Option<&str>) -> (u16, Value) {
        let answer = self.beacon(path, query);
        if let Some(switch) = &self.switch {
            let slot =
                (switch.block.data.header.timestamp - self.beacon_genesis) / SECONDS_PER_SLOT;
            if path.trim_end_matches('/').ends_with(&format!("/{slot}")) {
                let blobs = answer.1.get("data").and_then(Value::as_array).map_or(0, Vec::len);
                self.trace.push(format!(
                    "{:>6}ms GET {path}{} -> {} with {blobs} blobs (canonical at #{}: {})",
                    switch.armed.elapsed().as_millis(),
                    query.map(|q| format!("?{q}")).unwrap_or_default(),
                    answer.0,
                    switch.block.number(),
                    match self.by_number(switch.block.number()) {
                        Some(b) if b.hash == switch.block.hash => "X",
                        Some(_) => "side",
                        None => "none",
                    },
                ));
            }
        }
        answer
    }

    /// The head block.
    pub fn head(&self) -> Option<&Arc<L1Block>> {
        self.canonical.last().map(|h| &self.blocks[h])
    }

    /// The canonical block at `number`.
    pub fn by_number(&self, number: u64) -> Option<&Arc<L1Block>> {
        let index = number.checked_sub(self.first)?;
        self.canonical.get(index as usize).map(|h| &self.blocks[h])
    }

    fn by_tag(&self, tag: &Value) -> Result<Option<&Arc<L1Block>>, RpcError> {
        let s = tag.as_str().ok_or_else(|| RpcError::invalid("block tag"))?;
        Ok(match s {
            "latest" | "pending" => self.head(),
            "safe" => self.safe.and_then(|h| self.blocks.get(&h)),
            "finalized" => self.finalized.and_then(|h| self.blocks.get(&h)),
            "earliest" => self.by_number(self.first),
            n => self.by_number(parse_quantity(n)?),
        })
    }

    fn block_ref(&self, param: &Value) -> Result<Option<&Arc<L1Block>>, RpcError> {
        // eth_getBlockReceipts takes a BlockId: a number, tag, hash, or {"blockHash": ..}.
        let param = param.get("blockHash").or_else(|| param.get("blockNumber")).unwrap_or(param);
        match param.as_str() {
            Some(s) if s.len() == 66 => Ok(self.blocks.get(&parse_hash(s)?)),
            _ => self.by_tag(param),
        }
    }

    /// Answers one L1 JSON-RPC call.
    pub fn handle(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let p = |i: usize| params.get(i).cloned().unwrap_or(Value::Null);
        match method {
            "eth_chainId" => Ok(json!(format!("{:#x}", self.chain_id))),
            "net_version" => Ok(json!(self.chain_id.to_string())),
            "eth_blockNumber" => {
                Ok(json!(format!("{:#x}", self.head().map(|b| b.number()).unwrap_or_default())))
            }
            "eth_syncing" => Ok(json!(false)),
            "eth_getBlockByNumber" => {
                let full = p(1).as_bool().unwrap_or(false);
                Ok(self.by_tag(&p(0))?.map(|b| b.rpc(full)).unwrap_or(Value::Null))
            }
            "eth_getBlockByHash" => {
                let full = p(1).as_bool().unwrap_or(false);
                let hash = parse_hash(p(0).as_str().unwrap_or_default())?;
                Ok(self.blocks.get(&hash).map(|b| b.rpc(full)).unwrap_or(Value::Null))
            }
            "eth_getBlockReceipts" => Ok(self
                .block_ref(&p(0))?
                .map(|b| Value::Array((0..b.txs.len()).map(|i| b.rpc_receipt(i)).collect()))
                .unwrap_or(Value::Null)),
            "eth_getTransactionReceipt" | "eth_getTransactionByHash" => {
                let hash = parse_hash(p(0).as_str().unwrap_or_default())?;
                for block_hash in &self.canonical {
                    let block = &self.blocks[block_hash];
                    if let Some(i) = block.txs.iter().position(|tx| *tx.tx_hash() == hash) {
                        return Ok(if method == "eth_getTransactionReceipt" {
                            block.rpc_receipt(i)
                        } else {
                            serde_json::to_value(block.rpc_tx(i, &block.txs[i], block.senders[i]))
                                .expect("tx serializes")
                        });
                    }
                }
                Ok(Value::Null)
            }
            _ => Err(RpcError::method_not_found(method)),
        }
    }

    /// Answers one beacon API GET. Returns the HTTP status and body.
    pub fn beacon(&self, path: &str, query: Option<&str>) -> (u16, Value) {
        let path = path.trim_start_matches('/');
        if path == "eth/v1/config/spec" {
            return (200, json!({"data": {"SECONDS_PER_SLOT": SECONDS_PER_SLOT.to_string()}}));
        }
        if path == "eth/v1/beacon/genesis" {
            return (
                200,
                json!({"data": {
                    "genesis_time": self.beacon_genesis.to_string(),
                    "genesis_validators_root": B256::ZERO,
                    "genesis_fork_version": "0x00000000",
                }}),
            );
        }
        let (blobs_only, slot) = if let Some(slot) = path.strip_prefix("eth/v1/beacon/blobs/") {
            (true, slot)
        } else if let Some(slot) = path.strip_prefix("eth/v1/beacon/blob_sidecars/") {
            (false, slot)
        } else {
            return (404, json!({"code": 404, "message": "not found"}));
        };
        let Ok(slot) = slot.parse::<u64>() else {
            return (400, json!({"code": 400, "message": "bad slot"}));
        };
        // Blobs of reorged-out blocks are gone with their beacon blocks, as on a real node.
        let timestamp = self.beacon_genesis + slot * SECONDS_PER_SLOT;
        let Some(block) = self
            .canonical
            .iter()
            .map(|h| &self.blocks[h])
            .find(|b| b.data.header.timestamp == timestamp && !b.data.beacon_missing)
        else {
            return (404, json!({"code": 404, "message": "slot not found"}));
        };
        let wanted: Option<Vec<B256>> = query.and_then(|q| {
            q.split('&')
                .find_map(|kv| kv.strip_prefix("versioned_hashes="))
                .map(|v| v.split(',').filter_map(|h| h.parse().ok()).collect())
        });
        let hashes: Vec<B256> = block
            .txs
            .iter()
            .filter_map(|tx| tx.blob_versioned_hashes())
            .flatten()
            .copied()
            .collect();
        let blobs: Vec<(usize, &Bytes)> = block
            .data
            .blobs
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                wanted.as_ref().is_none_or(|w| hashes.get(*i).is_some_and(|h| w.contains(h)))
            })
            .collect();
        if blobs_only {
            (
                200,
                json!({"execution_optimistic": false, "finalized": false,
                "data": blobs.iter().map(|(_, b)| b).collect::<Vec<_>>()}),
            )
        } else {
            let sidecars: Vec<Value> =
                blobs.iter().map(|(i, b)| json!({"index": i.to_string(), "blob": b})).collect();
            (200, json!({"data": sidecars}))
        }
    }
}

/// Parses a `0x` quantity.
pub fn parse_quantity(s: &str) -> Result<u64, RpcError> {
    u64::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|_| RpcError::invalid("quantity"))
}

/// Parses a 32-byte hash.
pub fn parse_hash(s: &str) -> Result<B256, RpcError> {
    s.parse().map_err(|_| RpcError::invalid("hash"))
}

/// Encodes `blob` bytes, padding or truncating to the blob size.
pub fn blob_bytes(blob: &Blob) -> Bytes {
    Bytes::copy_from_slice(blob.as_slice())
}

/// Encodes a transaction for storage.
pub fn encode_tx(tx: &TxEnvelope) -> Bytes {
    tx.encoded_2718().into()
}
