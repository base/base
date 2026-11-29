//! L1 access: the execution JSON-RPC client (blocks, headers, receipts, batched calls), the beacon
//! client for blobs, and the prefetcher that reads both ahead of the derivation pipeline.

mod beacon;
pub use beacon::{Beacon, BeaconError, blob_versioned_hash};

mod prefetch;
pub(crate) use prefetch::BlobSchedule;
pub use prefetch::{Prefetched, Prefetcher};
#[cfg(test)]
pub(crate) use prefetch::tests as prefetch_tests;

use std::time::Duration;

use alloy_consensus::{Header, Receipt, TxEnvelope};
use alloy_eips::BlockId;
use alloy_primitives::{Address, B256};
use alloy_rpc_types_eth::Log;
use base_protocol::BlockInfo;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use crate::http::Http;

/// The deadline of one L1 request, as base-consensus's `L1_RPC_TIMEOUT`.
pub const L1_RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// A block to read: by number, or the head the node labels latest, safe or finalized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockTag {
    /// The block at this number on the node's canonical chain.
    Number(u64),
    /// The chain head.
    Latest,
    /// The latest safe (justified) block.
    Safe,
    /// The latest finalized block.
    Finalized,
}

impl BlockTag {
    fn param(self) -> Value {
        match self {
            Self::Number(number) => Value::String(format!("{number:#x}")),
            Self::Latest => "latest".into(),
            Self::Safe => "safe".into(),
            Self::Finalized => "finalized".into(),
        }
    }
}

/// An L1 block: its header, the header's hash (computed, never taken from the RPC), and its
/// transactions when they were asked for.
#[derive(Debug, Clone)]
pub struct L1Block {
    /// The hash of `header`.
    pub hash: B256,
    /// The header.
    pub header: Header,
    /// The transactions, or none when the block was read without them.
    pub transactions: Vec<TxEnvelope>,
}

/// An error reading L1, in the cases base-consensus's chain provider distinguishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L1Error {
    /// The request failed, or the node answered with a JSON-RPC error or something unreadable.
    Transport(String),
    /// The node does not have the block.
    BlockNotFound(BlockId),
    /// The receipts of this block are not all Ethereum receipts.
    ReceiptsConversion(B256),
}

impl std::fmt::Display for L1Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "{error}"),
            Self::BlockNotFound(id) => write!(f, "Block not found: {id}"),
            Self::ReceiptsConversion(hash) => {
                write!(f, "Failed to convert RPC receipts into consensus receipts: {hash}")
            }
        }
    }
}

impl L1Block {
    /// The block's info.
    pub const fn info(&self) -> BlockInfo {
        BlockInfo {
            hash: self.hash,
            number: self.header.number,
            parent_hash: self.header.parent_hash,
            timestamp: self.header.timestamp,
        }
    }
}

/// One JSON-RPC reply in a batch; `result` is kept as raw JSON until its caller reads it.
#[derive(Deserialize)]
struct Reply<'a> {
    id: Option<u64>,
    #[serde(borrow, default)]
    result: Option<&'a RawValue>,
    #[serde(borrow, default)]
    error: Option<&'a RawValue>,
}

/// The L1 execution JSON-RPC endpoint and the beacon API. Clones share their connections.
#[derive(Debug, Clone)]
pub struct L1Client {
    rpc: Http,
    beacon: Beacon,
}

impl L1Client {
    /// An L1 client for the execution RPC at `rpc_url` and the beacon API at `beacon_url`.
    pub fn new(rpc_url: &str, beacon_url: &str) -> Result<Self, String> {
        Ok(Self {
            rpc: Http::new(rpc_url, L1_RPC_TIMEOUT)?,
            beacon: Beacon::new(Http::new(beacon_url, L1_RPC_TIMEOUT)?),
        })
    }

    /// The beacon API client.
    pub const fn beacon(&self) -> &Beacon {
        &self.beacon
    }

    /// Calls `method` with `params` and returns its result (`null` for a missing object).
    pub fn call(&self, method: &str, params: Value) -> Result<Value, L1Error> {
        let mut results = self.batch(&[(method, params)])?;
        assert_eq!(results.len(), 1);
        let result = results.pop().expect("one result")?;
        serde_json::from_str(result.get())
            .map_err(|error| L1Error::Transport(format!("{method}: reply: {error}")))
    }

    /// Calls every `(method, params)` in one JSON-RPC batch. Results come in the same order, each
    /// the raw JSON of its result or the JSON-RPC error the node answered it with.
    pub fn batch(&self, calls: &[(&str, Value)]) -> Result<Vec<Result<Box<RawValue>, L1Error>>, L1Error> {
        assert!(!calls.is_empty());
        let requests: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(id, (method, params))| {
                json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
            })
            .collect();
        // A single call goes unbatched: some nodes answer batches more slowly or not at all.
        let body = if calls.len() == 1 {
            serde_json::to_vec(&requests[0])
        } else {
            serde_json::to_vec(&requests)
        }
        .expect("JSON-RPC request serializes");
        let response = self
            .rpc
            .post_json(&body)
            .map_err(|error| L1Error::Transport(format!("{}: {error}", calls[0].0)))?;
        if response.status != 200 {
            let text = String::from_utf8_lossy(&response.body[..response.body.len().min(200)]).into_owned();
            return Err(L1Error::Transport(format!("{}: HTTP status {}: {text}", calls[0].0, response.status)));
        }
        let unreadable = |error: serde_json::Error| L1Error::Transport(format!("{}: reply: {error}", calls[0].0));
        let replies: Vec<Reply<'_>> = if calls.len() == 1 {
            vec![serde_json::from_slice(&response.body).map_err(unreadable)?]
        } else {
            serde_json::from_slice(&response.body).map_err(unreadable)?
        };
        let mut results: Vec<Option<Result<Box<RawValue>, L1Error>>> = vec![None; calls.len()];
        for reply in replies {
            let index = reply.id.and_then(|id| usize::try_from(id).ok()).filter(|id| *id < calls.len());
            let Some(index) = index else {
                return Err(L1Error::Transport("batch: reply with an unknown id".into()));
            };
            results[index] = Some(match (reply.error, reply.result) {
                (Some(error), _) => Err(L1Error::Transport(format!("{}: {}", calls[index].0, error.get()))),
                (None, Some(result)) => Ok(result.to_owned()),
                (None, None) => Ok(RawValue::from_string("null".into()).expect("null is JSON")),
            });
        }
        results
            .into_iter()
            .map(|result| result.ok_or_else(|| L1Error::Transport("batch: missing replies".into())))
            .collect()
    }

    /// The block at `tag`, with its transactions when `full`, or none when the node has none.
    pub fn block(&self, tag: BlockTag, full: bool) -> Result<Option<L1Block>, L1Error> {
        let result = self.call_raw("eth_getBlockByNumber", json!([tag.param(), full]))?;
        parse_block(&result)
    }

    /// The block with hash `hash`, with its transactions when `full`, or none when the node does
    /// not have it.
    pub fn block_by_hash(&self, hash: B256, full: bool) -> Result<Option<L1Block>, L1Error> {
        let result = self.call_raw("eth_getBlockByHash", json!([hash, full]))?;
        parse_block(&result)
    }

    /// The block info of the block at `tag`, or none when the node has none.
    pub fn block_info(&self, tag: BlockTag) -> Result<Option<BlockInfo>, L1Error> {
        Ok(self.block(tag, false)?.map(|block| block.info()))
    }

    /// The logs `address` emitted in block `hash` (`eth_getLogs` with a block hash filter).
    pub fn logs(&self, address: Address, hash: B256) -> Result<Vec<Log>, L1Error> {
        let result = self.call_raw("eth_getLogs", json!([{ "address": address, "blockHash": hash }]))?;
        serde_json::from_str(result.get()).map_err(|error| L1Error::Transport(format!("eth_getLogs: reply: {error}")))
    }

    /// The receipts of block `hash`, or none when the node does not have the block.
    pub fn receipts(&self, hash: B256) -> Result<Option<Vec<Receipt>>, L1Error> {
        let result = self.call_raw("eth_getBlockReceipts", json!([hash]))?;
        parse_receipts(&result, hash).map(|receipts| receipts.map(|(_, receipts)| receipts))
    }

    /// The chain head's number.
    pub fn block_number(&self) -> Result<u64, L1Error> {
        let result = self.call("eth_blockNumber", json!([]))?;
        result
            .as_str()
            .and_then(|hex| u64::from_str_radix(hex.trim_start_matches("0x"), 16).ok())
            .ok_or_else(|| L1Error::Transport(format!("eth_blockNumber: reply {result}")))
    }

    fn call_raw(&self, method: &str, params: Value) -> Result<Box<RawValue>, L1Error> {
        self.batch(&[(method, params)])?.pop().expect("one result")
    }
}

/// Reads a block result (`null` for none).
pub(crate) fn parse_block(raw: &RawValue) -> Result<Option<L1Block>, L1Error> {
    let block: Option<alloy_rpc_types_eth::Block> = serde_json::from_str(raw.get())
        .map_err(|error| L1Error::Transport(format!("block: {error}")))?;
    Ok(block.map(|block| {
        let block = block.into_consensus().map_transactions(|tx| tx.inner.into_inner());
        L1Block { hash: block.header.hash_slow(), header: block.header, transactions: block.body.transactions }
    }))
}

/// A block's receipts and the block hash they carry (none when there are no receipts).
pub(crate) type BlockReceipts = (Option<B256>, Vec<Receipt>);

/// Reads a block receipts result (`null` for none) for the block `expected` names (a hash, used
/// in the error), with the block hash the receipts carry.
pub(crate) fn parse_receipts(
    raw: &RawValue,
    expected: B256,
) -> Result<Option<BlockReceipts>, L1Error> {
    let receipts: Option<Vec<alloy_rpc_types_eth::TransactionReceipt>> = serde_json::from_str(raw.get())
        .map_err(|error| L1Error::Transport(format!("receipts: {error}")))?;
    let Some(receipts) = receipts else { return Ok(None) };
    let block_hash = receipts.first().and_then(|receipt| receipt.block_hash);
    let receipts = receipts
        .into_iter()
        .map(|receipt| receipt.inner.into_primitives_receipt().as_receipt().cloned())
        .collect::<Option<Vec<_>>>()
        .ok_or(L1Error::ReceiptsConversion(expected))?;
    Ok(Some((block_hash, receipts)))
}

/// Forkchoice resets read L1 through the engine driver's [`crate::L1Blocks`].
impl crate::L1Blocks for L1Client {
    fn block_by_number(&self, number: u64) -> Result<Option<BlockInfo>, String> {
        self.block_info(BlockTag::Number(number)).map_err(|error| error.to_string())
    }

    fn block_by_label(&self, label: crate::L1Label) -> Result<Option<BlockInfo>, String> {
        let tag = match label {
            crate::L1Label::Latest => BlockTag::Latest,
            crate::L1Label::Safe => BlockTag::Safe,
            crate::L1Label::Finalized => BlockTag::Finalized,
        };
        self.block_info(tag).map_err(|error| error.to_string())
    }

    fn logs(&self, address: Address, block_hash: B256) -> Result<Vec<alloy_primitives::Log>, String> {
        Self::logs(self, address, block_hash)
            .map(|logs| logs.into_iter().map(|log| log.inner).collect())
            .map_err(|error| error.to_string())
    }
}
