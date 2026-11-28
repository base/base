//! Mainnet replay cases: a real Base mainnet safe block as the EL's starting point, the real L1
//! blocks (with receipts and the batcher's blobs) that carry the batches after it, and the real
//! L2 blocks the mock EL adopts when a client derives them exactly.

use std::{path::PathBuf, time::Duration};

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{B256, Bytes};
use base_common_genesis::RollupConfig;
use base_protocol::L2BlockInfo;
use serde_json::{Value, json};

use crate::{KnownL2Block, L1BlockData, Scenario, Step};

/// Ethereum mainnet beacon genesis time.
pub const MAINNET_BEACON_GENESIS: u64 = 1_606_824_023;

/// Fetches mainnet data over public RPCs, caching it on disk.
#[derive(Debug, Clone)]
pub struct MainnetFetcher {
    client: reqwest::Client,
    /// L1 JSON-RPC URLs, tried in order.
    pub l1: Vec<String>,
    /// Base mainnet JSON-RPC URLs, tried in order.
    pub l2: Vec<String>,
    /// Beacon API URL.
    pub beacon: String,
    /// Cache directory.
    pub cache: PathBuf,
}

impl MainnetFetcher {
    /// A fetcher over the given endpoints.
    pub fn new(l1: Vec<String>, l2: Vec<String>, beacon: String, cache: PathBuf) -> Self {
        let client =
            reqwest::Client::builder().timeout(Duration::from_secs(60)).build().expect("client");
        Self { client, l1, l2, beacon, cache }
    }

    async fn rpc(&self, urls: &[String], method: &str, params: Value) -> eyre::Result<Value> {
        let key = alloy_primitives::keccak256(format!("{method}{params}").as_bytes());
        let path = self.cache.join(format!("{key}.json"));
        if let Ok(bytes) = std::fs::read(&path) {
            return Ok(serde_json::from_slice(&bytes)?);
        }
        let mut last = eyre::eyre!("no endpoints");
        for attempt in 0..6 {
            let url = &urls[attempt % urls.len()];
            let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            match self.client.post(url).json(&request).send().await {
                Ok(response) => match response.json::<Value>().await {
                    Ok(body) if body.get("result").is_some_and(|r| !r.is_null()) => {
                        let result = body["result"].clone();
                        std::fs::create_dir_all(&self.cache)?;
                        std::fs::write(&path, serde_json::to_vec(&result)?)?;
                        return Ok(result);
                    }
                    Ok(body) => last = eyre::eyre!("{url} {method}: {body}"),
                    Err(e) => last = eyre::eyre!("{url} {method}: {e}"),
                },
                Err(e) => last = eyre::eyre!("{url} {method}: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
        Err(last)
    }

    /// The headers and L1-info deposits of L2 blocks `from..to`, which is all a CL reads of the
    /// blocks below its safe head (the pipeline's reset walks back a channel timeout of them).
    async fn l2_ancestors(&self, from: u64, to: u64) -> eyre::Result<Vec<KnownL2Block>> {
        let mut out = vec![];
        let mut n = from;
        while n < to {
            let end = (n + 50).min(to);
            let key = format!("ancestors-{n}-{end}");
            let path = self.cache.join(format!("{key}.json"));
            let batch: Vec<Value> = if let Ok(bytes) = std::fs::read(&path) {
                serde_json::from_slice(&bytes)?
            } else {
                let mut request = vec![];
                for (i, b) in (n..end).enumerate() {
                    request.push(json!({"jsonrpc":"2.0","id":2*i,"method":"eth_getBlockByNumber","params":[format!("{b:#x}"), false]}));
                    request.push(json!({"jsonrpc":"2.0","id":2*i+1,"method":"eth_getTransactionByBlockNumberAndIndex","params":[format!("{b:#x}"), "0x0"]}));
                }
                let mut last = eyre::eyre!("no endpoints");
                let mut got = None;
                for attempt in 0..6 {
                    let url = &self.l2[attempt % self.l2.len()];
                    match self.client.post(url).json(&request).send().await {
                        Ok(r) => match r.json::<Vec<Value>>().await {
                            Ok(mut v)
                                if v.len() == request.len()
                                    && v.iter()
                                        .all(|x| x.get("result").is_some_and(|r| !r.is_null())) =>
                            {
                                v.sort_by_key(|x| x["id"].as_u64());
                                got = Some(
                                    v.into_iter().map(|x| x["result"].clone()).collect::<Vec<_>>(),
                                );
                                break;
                            }
                            Ok(_) => last = eyre::eyre!("{url}: incomplete batch"),
                            Err(e) => last = eyre::eyre!("{url}: {e}"),
                        },
                        Err(e) => last = eyre::eyre!("{url}: {e}"),
                    }
                    tokio::time::sleep(Duration::from_millis(1000 * (attempt as u64 + 1))).await;
                }
                let got = got.ok_or(last)?;
                std::fs::create_dir_all(&self.cache)?;
                std::fs::write(&path, serde_json::to_vec(&got)?)?;
                got
            };
            for pair in batch.chunks(2) {
                let header: alloy_rpc_types_eth::Header = serde_json::from_value(pair[0].clone())?;
                let tx: base_common_rpc_types::Transaction =
                    serde_json::from_value(pair[1].clone())?;
                eyre::ensure!(
                    header.inner.hash_slow() == header.hash,
                    "L2 ancestor does not hash to its hash"
                );
                out.push(KnownL2Block {
                    header: header.inner,
                    txs: vec![Bytes::from(tx.inner.inner.into_inner().encoded_2718())],
                });
            }
            n = end;
        }
        Ok(out)
    }

    async fn blobs(&self, slot: u64, hashes: &[B256]) -> eyre::Result<Vec<Bytes>> {
        let list = hashes.iter().map(|h| h.to_string()).collect::<Vec<_>>().join(",");
        let path = self
            .cache
            .join(format!("blobs-{slot}-{}.json", alloy_primitives::keccak256(list.as_bytes())));
        if let Ok(bytes) = std::fs::read(&path) {
            return Ok(serde_json::from_slice(&bytes)?);
        }
        let url = format!("{}/eth/v1/beacon/blobs/{slot}?versioned_hashes={list}", self.beacon);
        let mut last = eyre::eyre!("unreachable");
        for attempt in 0..5 {
            match self.client.get(&url).send().await {
                Ok(r) if r.status().is_success() => {
                    let body: Value = r.json().await?;
                    let blobs: Vec<Bytes> = serde_json::from_value(body["data"].clone())?;
                    std::fs::create_dir_all(&self.cache)?;
                    std::fs::write(&path, serde_json::to_vec(&blobs)?)?;
                    return Ok(blobs);
                }
                Ok(r) => last = eyre::eyre!("beacon {url}: {}", r.status()),
                Err(e) => last = eyre::eyre!("beacon {url}: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
        Err(last)
    }

    /// The latest Base mainnet block number.
    pub async fn l2_head(&self) -> eyre::Result<u64> {
        let v = self
            .client
            .post(&self.l2[0])
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}))
            .send()
            .await?
            .json::<Value>()
            .await?;
        Ok(u64::from_str_radix(v["result"].as_str().unwrap_or("0x0").trim_start_matches("0x"), 16)?)
    }

    async fn l2_block(&self, number: u64) -> eyre::Result<KnownL2Block> {
        let v = self
            .rpc(&self.l2, "eth_getBlockByNumber", json!([format!("{number:#x}"), true]))
            .await?;
        let block: alloy_rpc_types_eth::Block<base_common_rpc_types::Transaction> =
            serde_json::from_value(v)?;
        let header = block.header.inner.clone();
        eyre::ensure!(
            header.hash_slow() == block.header.hash,
            "L2 #{number}: header does not hash to its hash"
        );
        let txs = block
            .transactions
            .into_transactions()
            .map(|tx| Bytes::from(tx.inner.inner.into_inner().encoded_2718()))
            .collect();
        Ok(KnownL2Block { header, txs })
    }

    async fn l1_block(&self, number: u64, cfg: &RollupConfig) -> eyre::Result<L1BlockData> {
        let v = self
            .rpc(&self.l1, "eth_getBlockByNumber", json!([format!("{number:#x}"), true]))
            .await?;
        let block: alloy_rpc_types_eth::Block = serde_json::from_value(v)?;
        let hash = block.header.hash;
        let header = block.header.inner.clone();
        eyre::ensure!(header.hash_slow() == hash, "L1 #{number}: header does not hash to its hash");
        let receipts: Vec<alloy_rpc_types_eth::TransactionReceipt> = serde_json::from_value(
            self.rpc(&self.l1, "eth_getBlockReceipts", json!([format!("{number:#x}")])).await?,
        )?;
        let txs: Vec<alloy_consensus::TxEnvelope> =
            block.transactions.into_transactions().map(|tx| tx.inner.into_inner()).collect();
        eyre::ensure!(txs.len() == receipts.len(), "L1 #{number}: receipt count");
        // Blobs: only the batch inbox's (the only ones a CL asks for); others stay empty.
        let mut all_hashes = vec![];
        let mut wanted = vec![];
        for tx in &txs {
            use alloy_consensus::Transaction as _;
            if let Some(hashes) = tx.blob_versioned_hashes() {
                for h in hashes {
                    if tx.to() == Some(cfg.batch_inbox_address) {
                        wanted.push(*h);
                    }
                    all_hashes.push(*h);
                }
            }
        }
        let mut blobs = vec![Bytes::new(); all_hashes.len()];
        if !wanted.is_empty() {
            let slot = (header.timestamp - MAINNET_BEACON_GENESIS) / 12;
            let fetched = self.blobs(slot, &wanted).await?;
            // The beacon node returns them in index order, which is the order in `wanted`.
            let mut it = fetched.into_iter();
            for (i, h) in all_hashes.iter().enumerate() {
                if wanted.contains(h) {
                    blobs[i] = it.next().unwrap_or_default();
                }
            }
        }
        Ok(L1BlockData {
            header,
            txs: txs.iter().map(|t| Bytes::from(t.encoded_2718())).collect(),
            receipts: receipts
                .into_iter()
                .map(|r| Bytes::from(r.inner.into_primitives_receipt().encoded_2718()))
                .collect(),
            blobs,
            beacon_missing: false,
        })
    }

    /// A replay case: derive `count` blocks after Base mainnet block `start`.
    pub async fn case(
        &self,
        start: u64,
        count: u64,
        lookback: u64,
        forward_secs: u64,
    ) -> eyre::Result<Scenario> {
        let cfg = base_common_chains::ChainConfig::mainnet().rollup_config();
        let mut l1_cfg = base_common_chains::Mainnet::l1_config();
        l1_cfg.terminal_total_difficulty = None;
        let mut l2 = vec![];
        for n in start..=start + count + 1 {
            l2.push(self.l2_block(n).await?);
        }
        let first = &l2[0];
        let first_block = alloy_consensus::Block::<base_common_consensus::BaseTxEnvelope> {
            header: first.header.clone(),
            body: alloy_consensus::BlockBody {
                transactions: first
                    .txs
                    .iter()
                    .map(|t| alloy_eips::eip2718::Decodable2718::decode_2718(&mut t.as_ref()))
                    .collect::<Result<_, _>>()?,
                ommers: vec![],
                withdrawals: None,
            },
        };
        let info = L2BlockInfo::from_block_and_genesis(&first_block, &cfg.genesis)?;
        // The pipeline's reset walks back until the L1 origin is a channel timeout behind; serve
        // that many ancestors (block time can be 200ms, so estimate from the timestamps).
        let timeout = cfg.channel_timeout(first.header.timestamp);
        let span_secs = (timeout + 4) * 12;
        let block_ms =
            cfg.l2_block_timestamp_millis(start) - cfg.l2_block_timestamp_millis(start - 1);
        let ancestors_count = span_secs * 1000 / block_ms.max(1) + 50;
        let ancestors = self.l2_ancestors(start - ancestors_count, start).await?;
        let end_time = l2.last().expect("blocks").header.timestamp + forward_secs;
        let mut l1_blocks = vec![];
        let mut n = info.l1_origin.number.saturating_sub(lookback);
        loop {
            let block = self.l1_block(n, &cfg).await?;
            let done = block.header.timestamp > end_time;
            l1_blocks.push(block);
            if done {
                break;
            }
            n += 1;
        }
        let mut steps = vec![Step::Unsafe {
            envelope: Box::new(crate::L2Block::from_known(&l2[1])?.envelope()),
        }];
        let origin_index = lookback.min(info.l1_origin.number) as usize;
        for (i, b) in l1_blocks.iter().enumerate().skip(origin_index) {
            steps.push(Step::L1Head { hash: b.header.hash_slow() });
            if i % 8 == 0 && i >= 2 {
                steps.push(Step::L1Finalized { hash: l1_blocks[i - 2].header.hash_slow() });
            }
        }
        let tip = l1_blocks.len() - 1;
        steps.push(Step::L1Finalized { hash: l1_blocks[tip].header.hash_slow() });
        Ok(Scenario {
            name: format!("mainnet {start}+{count}"),
            rollup_config: cfg,
            l1_chain_config: l1_cfg,
            beacon_genesis: MAINNET_BEACON_GENESIS,
            l1_blocks,
            l2_chain: ancestors.into_iter().chain([l2[0].clone()]).collect(),
            l2_safe: Some(l2[0].header.hash_slow()),
            l2_finalized: Some(l2[0].header.hash_slow()),
            known_l2: l2[1..].to_vec(),
            sequenced_to: start + count,
            steps,
        })
    }
}
