//! JSON-RPC methods on the HTTP port (and the auth port): block, transaction and state reads.

use std::sync::Arc;

use alloy_consensus::transaction::Recovered;
use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{Address, B256, U64, U256};
use alloy_serde::JsonStorageKey;
use alloy_rpc_types_eth::TransactionInfo;
use base_common_consensus::{BaseTransactionInfo, DepositInfo};
use base_common_base_tx::NonceManagerSlots;
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};

use crate::{FoundBlock, Node, RpcError, chain::StoredBlock};

/// JSON-RPC options, named and defaulted as base-reth's flags.
#[derive(Debug, Clone)]
pub struct RpcConfig {
    /// `--rpc.eth-proof-window`: how many blocks below the head `eth_getProof` serves (reth's
    /// default 0: the head only).
    pub eth_proof_window: u64,
    /// `--http.api`: the namespaces served over HTTP, which `rpc_modules` lists.
    pub http_api: Vec<String>,
    /// `--rollup.sequencer` (or `-http`, `-ws`): where `eth_sendRawTransaction` and
    /// `base_transactionStatus` go.
    pub sequencer: Option<String>,
    /// `--rpc.witness-blocks` (tiger's): how many recent blocks keep the witness built from
    /// their import, which `debug_executionWitness` serves while `debug` is selected.
    pub witness_blocks: usize,
    /// `--rpc.witness-max-lag` (tiger's): only blocks at most this many seconds behind the wall
    /// clock have their witness recorded and built (0: every block, as for an old test chain).
    pub witness_max_lag: u64,
}

impl Default for RpcConfig {
    fn default() -> Self {
        Self {
            eth_proof_window: 0,
            http_api: ["eth", "net", "web3"].map(str::to_owned).to_vec(),
            sequencer: None,
            witness_blocks: Self::WITNESS_BLOCKS,
            witness_max_lag: 60,
        }
    }
}

impl RpcConfig {
    /// reth's standard modules, which `--http.api all` selects.
    const ALL_MODULES: [&str; 14] = [
        "admin", "debug", "eth", "net", "trace", "txpool", "web3", "rpc", "reth", "ots", "flashbots", "miner",
        "mev", "testing",
    ];

    /// Sets `--http.api` as reth parses an `RpcModuleSelection`: `all` or `none` (any case) as
    /// the first entry, otherwise a comma-separated list of case-sensitive names.
    pub fn with_http_api(self, selection: &str) -> Self {
        if selection.is_empty() {
            return Self { http_api: Vec::new(), ..self };
        }
        let mut modules = selection.split(',').map(str::trim).peekable();
        let http_api = match modules.peek().map(|first| first.to_lowercase()).as_deref() {
            Some("all") => Self::ALL_MODULES.map(str::to_owned).to_vec(),
            Some("none") => Vec::new(),
            _ => {
                let mut selected: Vec<String> = Vec::new();
                for module in modules {
                    if !selected.iter().any(|known| known == module) {
                        selected.push(module.to_owned());
                    }
                }
                selected
            }
        };
        Self { http_api, ..self }
    }

    /// Whether HTTP serves `method`: its namespace is selected, or it is one base-reth always
    /// registers (`base_*`) or tiger's own fuzzing hook.
    pub fn serves(&self, method: &str) -> bool {
        let namespace = method.split_once('_').map_or(method, |(namespace, _)| namespace);
        matches!(namespace, "base" | "fuzz") || self.http_api.iter().any(|module| module == namespace)
    }

    /// The default `--rpc.witness-blocks`.
    pub const WITNESS_BLOCKS: usize = 128;

    /// reth's `MAX_ETH_PROOF_WINDOW`: 28 days of 2-second blocks.
    pub const MAX_ETH_PROOF_WINDOW: u64 = 28 * 24 * 60 * 60 / 2;

    /// Sets `--rpc.eth-proof-window`, rejecting values above reth's maximum as reth does.
    pub fn with_eth_proof_window(self, blocks: u64) -> Result<Self, String> {
        if blocks > Self::MAX_ETH_PROOF_WINDOW {
            return Err(format!(
                "--rpc.eth-proof-window {blocks}: value cannot be greater than {}",
                Self::MAX_ETH_PROOF_WINDOW
            ));
        }
        Ok(Self { eth_proof_window: blocks, ..self })
    }
}

mod admin;
mod base_tx;
mod account;
mod blocks;
mod call;
mod call_many;
mod config;
mod debug;
mod envelope;
pub use envelope::TracePermits;
mod fees;
mod filters;
pub use filters::RpcFilters;
mod misc;
mod params;
mod receipts;
mod sequencer;
mod shared;
mod simulate;
mod state;
mod trace;

/// Most times a request is answered again after a reorg dropped the block whose state it read.
const STATE_ATTEMPTS: usize = 3;

/// How long a request takes a state's parts again while the datadir keeps changing under them
/// (persistence commits, reorgs). Bounded by time, not count: chaos saw a burst of reorgs need 3
/// takes in 15 ms, and each take is cheap.
const STATE_OPEN_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

fn param<T: serde::de::DeserializeOwned>(params: &Value, index: usize) -> Result<T, RpcError> {
    let value = params.get(index).cloned().unwrap_or(Value::Null);
    serde_json::from_value(value).map_err(params::invalid_params)
}

impl Node {
    /// Answers one non-Engine JSON-RPC method, again when a reorg dropped the block whose state
    /// it read (see [`RpcError::REORGED`]), up to [`STATE_ATTEMPTS`] times, and while unwinds
    /// cut the history it reads ([`Node::across_unwinds`]). A block that stays dropped, as one
    /// named by a hash does, ends in that read's error.
    pub fn rpc(&self, method: &str, p: &Value) -> Result<Value, RpcError> {
        self.retrying(|| self.rpc_once(method, p))
    }

    /// [`Self::rpc`] serialized: the tracing methods serialize their traces directly, never as a
    /// `Value`, which for a large trace takes tens of times its printed size.
    pub fn rpc_raw(&self, method: &str, p: &Value) -> Result<Box<RawValue>, RpcError> {
        self.retrying(|| match self.rpc_trace(method, p) {
            Some(answer) => answer,
            None => self.rpc_once(method, p).map(|value| to_raw_value(&value).expect("JSON serializes")),
        })
    }

    /// `once` again on a reorg and across unwinds (see [`Self::rpc`]).
    fn retrying<T>(&self, once: impl Fn() -> Result<T, RpcError>) -> Result<T, RpcError> {
        let db = std::sync::Arc::clone(&self.chain.read().expect("chain lock").db);
        for _ in 1..STATE_ATTEMPTS {
            match Self::across_unwinds(&db, &once) {
                Err(error) if error.code == RpcError::REORGED => {}
                answer => return answer,
            }
        }
        Self::across_unwinds(&db, &once).map_err(|error| match error.code {
            RpcError::REORGED => RpcError::internal(error.message),
            _ => error,
        })
    }

    fn rpc_once(&self, method: &str, p: &Value) -> Result<Value, RpcError> {
        if let Some(result) = self.rpc_blocks(method, p).or_else(|| self.rpc_call(method, p)).or_else(|| self.rpc_filters(method, p)).or_else(|| self.rpc_fees(method, p)).or_else(|| self.rpc_sequencer(method, p)).or_else(|| self.rpc_config_method(method)).or_else(|| self.rpc_trace(method, p).map(|answer| answer.map(|raw| serde_json::from_str(raw.get()).expect("traces parse")))).or_else(|| self.rpc_simulate(method, p)).or_else(|| self.rpc_misc(method, p)).or_else(|| self.rpc_account(method, p)).or_else(|| self.rpc_debug(method, p)).or_else(|| self.rpc_admin(method, p)) {
            return result;
        }
        match method {
            "rpc_modules" => Ok(Value::Object(
                self.rpc_config.http_api.iter().map(|module| (module.clone(), json!("1.0"))).collect(),
            )),
            "eth_chainId" => Ok(json!(U64::from(self.spec.chain_id))),
            "net_version" => Ok(json!(self.spec.chain_id.to_string())),
            "web3_clientVersion" => Ok(json!(concat!("tiger/v", env!("CARGO_PKG_VERSION")))),
            "eth_syncing" => Ok(json!(false)),
            "eth_blockNumber" => {
                Ok(json!(U64::from(self.chain.read().expect("chain lock").head().number())))
            }
            "eth_getBlockByNumber" | "eth_getBlockByHash" | "eth_getHeaderByNumber" | "eth_getHeaderByHash" => {
                let header = method.starts_with("eth_getHeader");
                // reth parses every parameter before it resolves the block.
                let full: bool = if header { false } else { param(p, 1)? };
                let block = match self.block_by_hash_or_tag(method.ends_with("ByHash"), p.get(0))? {
                    Some(block) => Some(block),
                    None => self.block_below_start(p.get(0))?,
                };
                Ok(block.map_or(Value::Null, |block| {
                    let mut json = self.block_json(&block, full);
                    if header {
                        // The block's RPC form without its body; `size` stays the block's.
                        let object = json.as_object_mut().expect("blocks serialize to objects");
                        for body in ["uncles", "transactions", "withdrawals"] {
                            object.remove(body);
                        }
                    }
                    json
                }))
            }
            "eth_getTransactionCount" if param::<Option<U256>>(p, 2)?.is_some_and(|key| !key.is_zero()) => {
                let address: Address = param(p, 0)?;
                let key: U256 = param(p, 2)?;
                self.channel_nonce(address, key, p.get(1))
            }
            "eth_getBalance" | "eth_getTransactionCount" | "eth_getCode" => {
                let address: Address = param(p, 0)?;
                let block = self.state_block(p.get(1))?;
                let chain = self.chain.read().expect("chain lock");
                let state = self.rpc_state(&chain, &block)?;
                let account = state.account(&address)?;
                Ok(match method {
                    "eth_getBalance" => json!(account.map_or(U256::ZERO, |account| account.balance)),
                    "eth_getTransactionCount" => json!(U64::from(account.map_or(0, |account| account.nonce))),
                    _ => {
                        let code = match account {
                            Some(account) => state.code(&account.code_hash)?,
                            None => Default::default(),
                        };
                        json!(code)
                    }
                })
            }
            "eth_getStorageAt" => {
                let address: Address = param(p, 0)?;
                let slot = U256::from_be_bytes(param::<JsonStorageKey>(p, 1)?.as_b256().0);
                let block = self.state_block(p.get(2))?;
                let chain = self.chain.read().expect("chain lock");
                let state = self.rpc_state(&chain, &block)?;
                let value = state.storage(&address, &slot)?;
                Ok(json!(B256::from(value)))
            }
            // Served with the proofs history only, as base-reth registers it.
            "debug_proofsSyncStatus" if self.chain.read().expect("chain lock").proofs.is_some() => {
                let store = self.chain.read().expect("chain lock").proofs.clone().expect("checked above");
                let window = store.window().map_err(RpcError::internal)?;
                Ok(json!({ "earliest": window.map(|w| w.earliest.0), "latest": window.map(|w| w.latest.0) }))
            }
            "eth_getProof" => {
                let address: Address = param(p, 0)?;
                // Keys echo back in the form given: a 32-byte hash or a number.
                let keys: Vec<JsonStorageKey> = param(p, 1)?;
                // Bound first: an `if let` scrutinee's guard would live through the body, whose
                // own chain read then waits behind a queued writer forever (T14).
                let store = self.chain.read().expect("chain lock").proofs.clone();
                if let Some(store) = store {
                    return self.history_proof(&store, p.get(2), address, &keys);
                }
                self.ensure_within_proof_window(p.get(2))?;
                let block = self.state_block(p.get(2))?;
                self.proof(&block, address, &keys)
            }
            "eth_getTransactionByHash" => {
                let hash: B256 = param(p, 0)?;
                let (block, index) = {
                    let chain = self.chain.read().expect("chain lock");
                    let Some((number, index)) = chain.transaction(&hash) else { return Ok(Value::Null) };
                    (chain.canonical_block(number).expect("indexed transactions are canonical"), index)
                };
                Ok(self.transaction_json(&block, index))
            }
            "eth_getTransactionReceipt" => {
                let hash: B256 = param(p, 0)?;
                let block = {
                    let chain = self.chain.read().expect("chain lock");
                    let Some((number, index)) = chain.transaction(&hash) else { return Ok(Value::Null) };
                    (chain.canonical_block(number).expect("indexed transactions are canonical"), index)
                };
                self.transaction_receipt(&block.0, block.1)
            }
            "eth_getBlockReceipts" => match self.find_block(p.get(0))? {
                Some(block) => Ok(Value::Array(self.block_receipts(&block)?)),
                None => Ok(Value::Null),
            },
            #[cfg(feature = "edge-coverage")]
            "fuzz_coverage" => {
                let edges = crate::EdgeCounters::with_edges(Default::default());
                crate::EdgeCounters::reset();
                Ok(json!(edges))
            }
            _ => Err(RpcError::method_not_found(method)),
        }
    }

    /// The block a tag, number, hash or `{blockHash, requireCanonical}` object names; `None`
    /// for an unknown block. A missing tag is `latest`.
    pub fn find_block(&self, tag: Option<&Value>) -> Result<Option<Arc<StoredBlock>>, RpcError> {
        self.locate_block(tag)?.map_or(Ok(None), |found| found.load().map_err(RpcError::internal))
    }

    /// Where the block [`Self::find_block`] names is, without reading it from the datadir.
    pub fn locate_block(&self, tag: Option<&Value>) -> Result<Option<FoundBlock>, RpcError> {
        let chain = self.chain.read().expect("chain lock");
        let forkchoice = chain.forkchoice();
        let id: Option<BlockId> = match tag {
            None => None,
            Some(tag) => serde_json::from_value(tag.clone()).map_err(|error| RpcError::invalid_params(error.to_string()))?,
        };
        let expired = match id {
            Some(BlockId::Number(BlockNumberOrTag::Earliest)) => Self::is_pruned(&chain, 0).then_some(0),
            Some(BlockId::Number(BlockNumberOrTag::Number(number))) => {
                (Self::is_pruned(&chain, number) && number <= chain.head().number()).then_some(number)
            }
            Some(BlockId::Hash(hash)) => chain.expired(&hash.block_hash),
            _ => None,
        };
        if let Some(number) = expired {
            return Err(Self::pruned(number, chain.earliest()));
        }
        let found = match id {
            None => Some(FoundBlock::Memory(chain.head())),
            Some(BlockId::Number(tag)) => match tag {
                BlockNumberOrTag::Latest | BlockNumberOrTag::Pending => Some(FoundBlock::Memory(chain.head())),
                // reth's earliest block is number zero, whatever the genesis number.
                BlockNumberOrTag::Earliest => chain.find_canonical(0),
                BlockNumberOrTag::Safe => chain.find_block(&forkchoice.safe),
                BlockNumberOrTag::Finalized => chain.find_block(&forkchoice.finalized),
                BlockNumberOrTag::Number(number) => chain.find_canonical(number),
            },
            Some(BlockId::Hash(hash)) => chain
                .find_block(&hash.block_hash)
                .filter(|_| !hash.require_canonical.unwrap_or(false) || chain.is_canonical(&hash.block_hash)),
        };
        Ok(found)
    }

    /// The block a `*ByHash` method (a bare hash) or a `*ByNumber` method (a number or tag)
    /// names, parsed as reth's parameter types do.
    pub fn block_by_hash_or_tag(&self, by_hash: bool, param: Option<&Value>) -> Result<Option<Arc<StoredBlock>>, RpcError> {
        let param = param.cloned().unwrap_or_default();
        let invalid = |error: serde_json::Error| RpcError::invalid_params(error.to_string());
        if by_hash {
            let hash: B256 = serde_json::from_value(param).map_err(invalid)?;
            let chain = self.chain.read().expect("chain lock");
            if let Some(number) = chain.expired(&hash) {
                return Err(Self::pruned(number, chain.earliest()));
            }
            let found = chain.find_block(&hash);
            drop(chain);
            return found.map_or(Ok(None), |found| found.load().map_err(RpcError::internal));
        }
        let tag: BlockNumberOrTag = serde_json::from_value(param).map_err(invalid)?;
        self.find_block(Some(&json!(tag)))
    }

    /// A block below a stateless node's start block, which base-reth serves but the datadir does
    /// not hold: the upstream's, checked against its header, and by hash only if it is below the
    /// start block. base-consensus reads these when it resets: its sync start and derivation
    /// reset walk back by parent hash from the safe head, at first the start block. An unknown
    /// hash, or any hash the upstream fails to serve, is `None`.
    fn block_below_start(&self, param: Option<&Value>) -> Result<Option<Arc<StoredBlock>>, RpcError> {
        let Some(upstream) = &self.upstream else { return Ok(None) };
        let first = self.chain.read().expect("chain lock").first();
        let id = param.cloned().map(serde_json::from_value::<BlockId>).transpose().map_err(|error| RpcError::invalid_params(error.to_string()))?;
        let block = match id {
            Some(BlockId::Hash(hash)) => {
                let block = crate::Chain::fetch_block(upstream, &hash.block_hash.to_string(), &self.spec).ok();
                block.filter(|block| block.hash == hash.block_hash && block.number() < first)
            }
            Some(BlockId::Number(tag @ (BlockNumberOrTag::Number(_) | BlockNumberOrTag::Earliest))) => {
                // reth's earliest block is number zero, whatever the genesis number.
                let number = tag.as_number().unwrap_or(0);
                if number >= first {
                    return Ok(None);
                }
                let block = crate::Chain::fetch_block(upstream, &format!("{number:#x}"), &self.spec)
                    .map_err(|error| RpcError::internal(format!("block {number} below the stateless start: {error}")))?;
                if block.number() != number {
                    return Err(RpcError::internal(format!("the upstream served block {} for block {number}", block.number())));
                }
                Some(block)
            }
            _ => None,
        };
        Ok(block.map(Arc::new))
    }

    /// Whether block `number` was pruned: the datadir starts with the genesis or start block
    /// but holds bodies only from a later block. Blocks below the first block (a nonzero genesis,
    /// a stateless start) are not pruned: below a nonzero genesis they do not exist, as in
    /// base-reth, and below a stateless start only the upstream holds them.
    pub fn is_pruned(chain: &crate::Chain, number: u64) -> bool {
        chain.earliest() > chain.first() && number < chain.earliest()
    }

    /// reth's `PrunedHistoryUnavailable` (EIP-4444): block `requested` is below the first block
    /// whose body the datadir holds.
    pub fn pruned(requested: u64, earliest: u64) -> RpcError {
        RpcError::new(4444, format!("pruned history unavailable: requested {requested}, earliest available {earliest}"))
    }

    /// The block whose post-state a state read uses. An unknown block is reth's state provider
    /// error, which drops `requireCanonical` and names `earliest` by its number (0).
    pub fn state_block(&self, tag: Option<&Value>) -> Result<Arc<StoredBlock>, RpcError> {
        self.find_block(tag)?.ok_or_else(|| {
            let id = tag.and_then(|tag| serde_json::from_value::<BlockId>(tag.clone()).ok()).unwrap_or_default();
            let id = match id {
                BlockId::Number(BlockNumberOrTag::Earliest) => BlockId::number(0),
                BlockId::Hash(hash) => BlockId::hash(hash.block_hash),
                id => id,
            };
            RpcError::new(-32001, format!("block not found: {id}"))
        })
    }

    /// base-reth's `ChannelNonceReader`: the Base transaction channel nonce of `address` under
    /// a nonzero `key`, read from the nonce manager's storage after Everest.
    fn channel_nonce(&self, address: Address, key: U256, tag: Option<&Value>) -> Result<Value, RpcError> {
        let block = self.everest_gate(tag)?;
        if key == U256::MAX {
            return Err(RpcError::invalid_params(
                "nonce_key NONCE_KEY_MAX selects the expiring-nonce channel which has no per-channel counter".into(),
            ));
        }
        let slot = NonceManagerSlots::nonce_slot(address, key).expect("the key is not the protocol key");
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &block)?;
        let word = state.storage(&NonceManagerSlots::ADDRESS, &slot)?;
        Ok(json!(word & U256::from(u64::MAX)))
    }

    /// reth's `ensure_within_proof_window`: the block `tag` names is at most
    /// `--rpc.eth-proof-window` blocks below the head. It checks a number before looking the
    /// block up.
    fn ensure_within_proof_window(&self, tag: Option<&Value>) -> Result<(), RpcError> {
        let target = match tag.map(|tag| serde_json::from_value::<BlockId>(tag.clone())) {
            Some(Ok(BlockId::Number(BlockNumberOrTag::Number(number)))) => number,
            Some(Ok(BlockId::Number(BlockNumberOrTag::Earliest))) => 0,
            // The provider has no pending block.
            Some(Ok(BlockId::Number(BlockNumberOrTag::Pending))) => {
                return Err(RpcError::new(-32001, "block not found: pending"));
            }
            // A hash is looked up as given, so an unknown one keeps `canonical`.
            _ => self.find_block(tag)?.ok_or_else(|| Self::block_not_found(tag))?.number(),
        };
        let head = self.chain.read().expect("chain lock").head().number();
        if head.saturating_sub(target) > self.rpc_config.eth_proof_window {
            return Err(RpcError::invalid_params("distance to target block exceeds maximum proof window".into()));
        }
        Ok(())
    }

    /// `eth_getProof` at the post-state of `block`.
    /// The state is opened after the chain lock is released: a proof below the head walks the
    /// in-memory blocks it reverts or overlays, many at a deep in-memory layer.
    pub(super) fn proof(&self, block: &StoredBlock, address: Address, keys: &[JsonStorageKey]) -> Result<Value, RpcError> {
        let deadline = std::time::Instant::now() + STATE_OPEN_WINDOW;
        while std::time::Instant::now() < deadline {
            let parts = {
                let chain = self.chain.read().expect("chain lock");
                Self::check_state_held(&chain, block)?;
                chain.state_parts(block).map_err(|error| Self::state_error(&chain, block, error))?
            };
            if let Some(local) = parts.open().map_err(RpcError::internal)? {
                return self.rpc_state_of(local, block).proof_json(address, keys);
            }
        }
        Err(RpcError::internal("the datadir kept changing under eth_getProof".into()))
    }


    /// The RPC form of transaction `index` of `block`. Takes the chain lock for a deposit.
    pub fn transaction_json(&self, block: &StoredBlock, index: usize) -> Value {
        let tx = block.transactions[index].clone();
        // base-reth's `BaseTxInfoMapper` reads a deposit's nonce and receipt version from the
        // receipt its hash indexes, not from `block`: a deposit hash included again later (or a
        // deposit in a side block) shows that other inclusion's receipt, or none.
        let indexed;
        let receipt = if tx.is_deposit() {
            let chain = self.chain.read().expect("chain lock");
            indexed = chain.transaction(&block.tx_hashes[index]).map(|(number, at)| {
                chain.canonical_block(number).expect("indexed transactions are canonical").receipts[at].clone()
            });
            indexed.as_ref()
        } else {
            Some(&block.receipts[index])
        };
        let info = BaseTransactionInfo::new(
            TransactionInfo {
                hash: Some(block.tx_hashes[index]),
                index: Some(index as u64),
                block_hash: Some(block.hash),
                block_number: Some(block.number()),
                block_timestamp: Some(block.header.timestamp),
                base_fee: block.header.base_fee_per_gas,
            },
            DepositInfo {
                deposit_nonce: receipt.and_then(|receipt| receipt.deposit_nonce()),
                deposit_receipt_version: receipt.and_then(|receipt| receipt.deposit_receipt_version()),
            },
        );
        let recovered = Recovered::new_unchecked(tx, block.senders[index]);
        let mut transaction = base_common_rpc_types::Transaction::from_transaction(recovered, info);
        transaction.block_timestamp_ms = Self::timestamp_ms(block);
        json!(transaction)
    }

    /// The RPC form of `block`, with full transactions or their hashes.
    pub fn block_json(&self, block: &StoredBlock, full: bool) -> Value {
        let header = &block.header;
        let size = alloy_rlp::Encodable::length(&Self::consensus_block(block));
        let transactions: Vec<Value> = if full {
            (0..block.transactions.len()).map(|index| self.transaction_json(block, index)).collect()
        } else {
            block.tx_hashes.iter().map(|hash| json!(hash)).collect()
        };
        let mut value = json!(alloy_rpc_types_eth::Header {
            hash: block.hash,
            inner: header.clone(),
            total_difficulty: None,
            size: Some(U256::from(size)),
        });
        let object = value.as_object_mut().expect("headers serialize to objects");
        if let Some(timestamp_ms) = Self::timestamp_ms(block) {
            object.insert("timestampMs".into(), json!(U64::from(timestamp_ms)));
        }
        object.insert("uncles".into(), json!([]));
        object.insert("transactions".into(), Value::Array(transactions));
        if header.withdrawals_root.is_some() {
            object.insert("withdrawals".into(), json!([]));
        }
        value
    }
}

#[cfg(test)]
pub(super) mod test_utils {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::{Value, json};

    use crate::{Genesis, Node};

    /// A contract that reverts with the single byte `0xaa`.
    pub(crate) const REVERTER: &str = "0x00000000000000000000000000000000000000aa";

    /// A node on a fresh datadir whose genesis (block 0, every fork through Jovian active) holds
    /// [`REVERTER`] and a funded account `0x…01`.
    pub(crate) fn node() -> Node {
        node_at(0)
    }

    /// [`node`] with its genesis at block `number`.
    pub(crate) fn node_at(number: u64) -> Node {
        node_with(number, json!({}))
    }

    /// [`node_at`] with `overrides` applied to its genesis: accounts under `alloc` are added, other
    /// top-level fields replaced.
    pub(crate) fn node_with(number: u64, overrides: serde_json::Value) -> Node {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Test nodes run concurrently: 64 GiB maps keep them inside the user address space.
        base_tiger_store::Env::set_max_size(64 << 30);
        let dir = std::env::temp_dir()
            .join(format!("tiger-rpc-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        open(&dir, number, &overrides)
    }

    /// `node` closed and opened again on its datadir, as after a restart. `number` is the
    /// genesis block number it was made with.
    pub(crate) fn reopen(node: Node, number: u64) -> Node {
        let dir = node.chain.read().expect("chain lock").db.datadir.path.clone();
        drop(node);
        open(&dir, number, &json!({}))
    }

    pub(crate) fn open(dir: &std::path::Path, number: u64, overrides: &Value) -> Node {
        let mut genesis = genesis();
        genesis["number"] = json!(format!("{number:#x}"));
        for (field, value) in overrides.as_object().expect("overrides are an object") {
            if field == "alloc" {
                for (address, account) in value.as_object().expect("alloc is an object") {
                    genesis["alloc"][address] = account.clone();
                }
            } else {
                genesis[field] = value.clone();
            }
        }
        let genesis = Genesis::parse(&genesis.to_string(), &[]).expect("test genesis parses");
        Node::open(dir, genesis, None).expect("test node opens")
    }

    /// The test genesis at block 0, before [`node_with`]'s overrides.
    pub(crate) fn genesis() -> Value {
        json!({
            "config": {
                "chainId": 8453, "homesteadBlock": 0, "eip150Block": 0, "eip155Block": 0, "eip158Block": 0,
                "byzantiumBlock": 0, "constantinopleBlock": 0, "petersburgBlock": 0, "istanbulBlock": 0,
                "muirGlacierBlock": 0, "berlinBlock": 0, "londonBlock": 0, "arrowGlacierBlock": 0,
                "grayGlacierBlock": 0, "mergeNetsplitBlock": 0, "bedrockBlock": 0, "regolithTime": 0,
                "canyonTime": 0, "deltaTime": 0, "ecotoneTime": 0, "fjordTime": 0, "graniteTime": 0,
                "holoceneTime": 0, "isthmusTime": 0, "jovianTime": 0, "blockTime": 2,
                "terminalTotalDifficulty": 0, "terminalTotalDifficultyPassed": true,
                "optimism": { "eip1559Elasticity": 6, "eip1559Denominator": 50, "eip1559DenominatorCanyon": 250 }
            },
            "number": "0x0", "nonce": "0x0", "timestamp": "0x0", "extraData": "0x000000000100000006", "gasLimit": "0x1c9c380",
            "difficulty": "0x0", "mixHash": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "coinbase": "0x4200000000000000000000000000000000000011", "baseFeePerGas": "0x1",
            "excessBlobGas": "0x0", "blobGasUsed": "0x0",
            "alloc": {
                REVERTER: { "balance": "0x0", "code": "0x60aa60005360016000fd" },
                "0x0000000000000000000000000000000000000001": { "balance": "0xde0b6b3a7640000" }
            }
        })
    }

    /// Builds the next block on `node`'s head (made with Jovian extra data, as [`node_with`]'s
    /// `"extraData": "0x0100000032000000060000000000000000"`) from `transactions`, imports it through validation
    /// and makes it canonical.
    pub(crate) fn advance(node: &Node, transactions: &[alloy_primitives::Bytes]) {
        let chain = node.chain.read().expect("chain lock");
        let parent = chain.head();
        let timestamp = parent.header.timestamp + 2;
        let template = alloy_consensus::Header {
            parent_hash: parent.hash,
            number: parent.number() + 1,
            timestamp,
            gas_limit: parent.header.gas_limit,
            base_fee_per_gas: base_tiger_evm::BlockRules { chain: &node.spec }.next_base_fee(&parent.header, timestamp),
            beneficiary: parent.header.beneficiary,
            parent_beacon_block_root: Some(alloy_primitives::B256::ZERO),
            ..Default::default()
        };
        let mut extra = vec![1, 0, 0, 0, 50, 0, 0, 0, 6];
        extra.extend_from_slice(&[0; 8]);
        let state = chain.state_after(&parent).expect("head state");
        let built = crate::BlockExecution { chain: &node.spec }
            .build(&crate::BlockExecution::env(&template), extra.into(), Some(0), transactions, false, &state)
            .expect("the block builds");
        drop(state);
        drop(chain);
        let header = built.executed.expect("the block builds").header;
        let hash = header.hash_slow();
        let validated = node.validate_block(&header, hash, transactions).expect("validates").expect("valid");
        let mut engine = node.engine.lock().expect("engine lock");
        let imported = node.store_validated(&mut engine, header, hash, validated).expect("imports");
        assert!(matches!(imported, crate::Imported::Valid), "{imported:?}");
        drop(engine);
        node.chain.write().expect("chain lock").set_canonical(hash).expect("canonical");
    }

    /// The node's reply to `body`.
    pub(crate) fn reply(node: &Node, body: &str) -> Option<Value> {
        node.handle_body(body.as_bytes(), false).map(|text| serde_json::from_str(&text).expect("replies are JSON"))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};

    use serde_json::json;

    use super::{RpcConfig, test_utils::{advance, node, node_at, node_with, reply}};

    #[test]
    fn deposit_views_take_the_nonce_of_the_receipt_their_hash_indexes() {
        // One deposit included in blocks 1 and 2: executed at sender nonces 0 and 1.
        let deposit = base_common_consensus::TxDeposit {
            source_hash: alloy_primitives::B256::with_last_byte(1),
            from: alloy_primitives::Address::with_last_byte(0x10),
            to: alloy_primitives::TxKind::Call(alloy_primitives::Address::with_last_byte(0x20)),
            mint: 1,
            gas_limit: 100_000,
            ..Default::default()
        };
        let raw: alloy_primitives::Bytes = alloy_eips::eip2718::Encodable2718::encoded_2718(
            &base_common_consensus::BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(deposit)),
        )
        .into();
        let node = node_with(0, json!({ "extraData": "0x0100000032000000060000000000000000" }));
        advance(&node, std::slice::from_ref(&raw));
        let call = |method: &str, params: serde_json::Value| {
            let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
            reply(&node, &body.to_string()).expect("answered")["result"].clone()
        };
        let in_block_one = || call("eth_getTransactionByBlockNumberAndIndex", json!(["0x1", "0x0"]))["nonce"].clone();
        assert_eq!(in_block_one(), json!("0x0"));
        advance(&node, std::slice::from_ref(&raw));
        // base-reth's transaction views look the receipt up by hash, which now finds block 2's.
        assert_eq!(in_block_one(), json!("0x1"));
        assert_eq!(call("eth_getBlockByNumber", json!(["0x1", true]))["transactions"][0]["nonce"], json!("0x1"));
    }

    #[test]
    fn proofs_echo_the_first_spelling_of_a_slot() {
        let node = node();
        let word = format!("0x{:064x}", 5);
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "eth_getProof",
            "params": ["0x0000000000000000000000000000000000000001", ["0x5", word, "0x6"], "latest"] });
        let reply = reply(&node, &body.to_string()).expect("answered");
        let keys: Vec<_> = reply["result"]["storageProof"].as_array().expect("proofs").iter().map(|proof| proof["key"].clone()).collect();
        assert_eq!(keys, [json!("0x5"), json!("0x5"), json!("0x6")]);
        // Byte for byte as base-reth: alloy's field order.
        let fields: Vec<&str> = reply["result"].as_object().expect("a proof").keys().map(String::as_str).collect();
        assert_eq!(fields, ["address", "balance", "codeHash", "nonce", "storageHash", "accountProof", "storageProof"]);
    }

    #[test]
    fn http_api_selects_namespaces_as_reth() {
        let mut node = node();
        let modules = r#"{"jsonrpc":"2.0","id":1,"method":"rpc_modules","params":[]}"#;
        let raw_header = r#"{"jsonrpc":"2.0","id":1,"method":"debug_getRawHeader","params":["latest"]}"#;
        // reth's default selection serves neither `rpc_` nor `debug_`.
        assert_eq!(reply(&node, modules).unwrap()["error"]["code"], json!(-32601));
        assert_eq!(reply(&node, raw_header).unwrap()["error"]["code"], json!(-32601));
        node.rpc_config = RpcConfig::default().with_http_api("eth,net,web3,debug,admin,rpc");
        assert!(reply(&node, raw_header).unwrap()["result"].is_string());
        let listed = reply(&node, modules).unwrap()["result"].clone();
        assert_eq!(
            listed,
            json!({ "eth": "1.0", "net": "1.0", "web3": "1.0", "debug": "1.0", "admin": "1.0", "rpc": "1.0" })
        );
        assert_eq!(RpcConfig::default().with_http_api("ALL").http_api.len(), 14);
        assert!(RpcConfig::default().with_http_api("none").http_api.is_empty());
        assert!(RpcConfig::default().with_http_api("Eth").serves("base_transactionStatus"));
        assert!(!RpcConfig::default().with_http_api("Eth").serves("eth_chainId"), "names are case-sensitive");
    }

    /// A datadir read that fails while the datadir heals (an unwind) runs again; one that fails
    /// without a heal, or for another reason, does not.
    #[test]
    fn reads_overlapping_an_unwind_run_again() {
        let node = node();
        let db = std::sync::Arc::clone(&node.chain.read().unwrap().db);
        let runs = std::cell::Cell::new(0);
        let healing = crate::Node::across_unwinds(&db, || {
            runs.set(runs.get() + 1);
            if runs.get() == 1 {
                db.datadir.heal().unwrap();
                return Err(crate::RpcError::internal("the datadir unwound during the read".into()));
            }
            Ok(runs.get())
        });
        assert_eq!(healing.unwrap(), 2);
        runs.set(0);
        let failing = crate::Node::across_unwinds(&db, || -> Result<(), _> {
            runs.set(runs.get() + 1);
            Err(crate::RpcError::internal("broken".into()))
        });
        assert_eq!((failing.unwrap_err().message, runs.get()), ("broken".to_owned(), 1));
        runs.set(0);
        let invalid = crate::Node::across_unwinds(&db, || -> Result<(), _> {
            runs.set(runs.get() + 1);
            db.datadir.heal().unwrap();
            Err(crate::RpcError::invalid_params("bad".into()))
        });
        assert_eq!((invalid.unwrap_err().code, runs.get()), (-32602, 1));
    }

    #[test]
    fn blocks_below_a_nonzero_genesis_do_not_exist() {
        let node = node_at(1_000);
        let call = |method: &str, params: serde_json::Value| {
            let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
            reply(&node, &body.to_string()).expect("a request is answered")
        };
        // Below the genesis is unknown, not pruned (reth's earliest is block 0).
        assert_eq!(call("eth_getBlockByNumber", json!(["0x0", false]))["result"], json!(null));
        assert_eq!(call("eth_getBlockByNumber", json!(["earliest", false]))["result"], json!(null));
        assert_eq!(call("eth_getBlockTransactionCountByNumber", json!(["0x5"]))["result"], json!(null));
        let address = "0x0000000000000000000000000000000000000001";
        assert_eq!(call("eth_getBalance", json!([address, "earliest"]))["error"]["code"], json!(-32001));
        assert_eq!(call("eth_getLogs", json!([{ "fromBlock": "0x0", "toBlock": "0x14" }]))["result"], json!([]));
        // Every parameter is parsed before the block is resolved.
        assert_eq!(call("eth_getBlockByNumber", json!(["earliest", "false"]))["error"]["code"], json!(-32602));
        assert!(call("eth_getBlockByNumber", json!(["0x3e8", false]))["result"].is_object());
    }

    /// A stateless node serves the blocks below its first block from the upstream, as base-reth
    /// does from its history: base-consensus walks back to them by parent hash when it resets.
    #[test]
    fn blocks_below_the_first_block_come_from_the_upstream() {
        let header = alloy_consensus::Header {
            number: 999,
            transactions_root: alloy_trie::EMPTY_ROOT_HASH,
            receipts_root: alloy_trie::EMPTY_ROOT_HASH,
            ..Default::default()
        };
        let hash = header.hash_slow();
        let block = alloy_consensus::Block::<base_common_consensus::BaseTxEnvelope> { header, body: Default::default() };
        let raw_block = alloy_primitives::Bytes::from(alloy_rlp::encode(&block));
        // An upstream that serves block 999 for every block it is asked for.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut length = 0;
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    line.clear();
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let result = match request["method"].as_str() {
                    Some("debug_getRawBlock") => json!(raw_block),
                    _ => json!([]),
                };
                let reply = json!({ "jsonrpc": "2.0", "id": 1, "result": result }).to_string();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", reply.len());
                let mut stream = reader.into_inner();
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        let mut node = node_at(1_000);
        node.upstream = Some(crate::Upstream::new(&url).unwrap());
        let call = |method: &str, params: serde_json::Value| {
            let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
            reply(&node, &body.to_string()).expect("a request is answered")["result"].clone()
        };
        assert_eq!(call("eth_getBlockByNumber", json!(["0x3e7", true]))["hash"], json!(hash));
        assert_eq!(call("eth_getBlockByHash", json!([hash, true]))["number"], json!("0x3e7"));
        // The upstream's answer must be the block asked for.
        assert_eq!(call("eth_getBlockByHash", json!([alloy_primitives::B256::repeat_byte(1), false])), json!(null));
        assert_eq!(call("eth_getBlockByNumber", json!(["0x3e9", false])), json!(null));
    }

}
