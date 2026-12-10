//! Copies of a sequencer on one chain, in one process: local nodes, each behind a relay the test
//! can cut, and a conductor that builds every block on the leader and imports it on every
//! follower, so all copies follow the same chain. The conductor sets each copy's leader bit, as
//! the leadership probe would from its consensus node, and can build on any parent: a reorg.
//!
//! One node with the new mempool off is the old side: the same conductor drives it alone.

use core::{
    net::Ipv4Addr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};
use std::{collections::HashMap, sync::Arc};

use alloy_consensus::{Transaction as _, TxEip1559};
use alloy_eips::{Encodable2718, eip7685::Requests};
use alloy_primitives::{Address, B64, B256, Bytes, TxHash, TxKind, U256, address};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_engine::{PayloadAttributes, PayloadStatusEnum};
use alloy_rpc_types_eth::Block;
use alloy_signer_local::PrivateKeySigner;
use base_builder_core::{
    BuilderApiExtension, BuilderApiExtensionArgs, BuilderApiExtensionConfig, BuilderConfig,
    MempoolFlag,
    test_utils::{
        DEFAULT_DENOMINATOR, DEFAULT_ELASTICITY, EngineApi, ExternalTransactionPool, Ipc,
        JOVIAN_DATA, LocalInstance, LocalInstanceBuilder, default_node_config, get_available_port,
        sign_base_tx,
    },
};
use base_common_consensus::{BaseTxEnvelope, BaseTypedTransaction, TxDeposit};
use base_common_network::Base;
use base_common_rpc_types::Transaction;
use base_common_rpc_types_engine::{BaseExecutionPayloadV4, BasePayloadAttributes};
use base_execution_payload_builder::BasePayloadBuilderAttributes;
use base_mempool::Config;
use base_mempool_actor::{Mempool, MempoolMode};
use base_txpool_rpc::{SendRawTransactionValidityConfig, SendRawTransactionValidityExtension};
use url::Url;

use crate::relay::Relay;

/// Most HTTP connections a node's server accepts: the ingress's own limit.
const MAX_CONNECTIONS: u32 = 4_096;
/// Gas a funding deposit takes, with margin: it uses 53k.
const FUNDING_GAS: u64 = 60_000;

/// What every node of a run shares.
#[derive(Debug, Clone)]
pub(crate) struct Setup {
    pub(crate) flag: MempoolFlag,
    /// Check workers of the new mempool.
    pub(crate) workers: usize,
    /// Most the node's database may grow, in gibibytes.
    pub(crate) db_gib: usize,
    /// The new pool's regular budget in transactions, and the old pool's counts, when lowered.
    pub(crate) regular_cap: Option<usize>,
    /// The new pool's validity budget in transactions, and the old pool's counts when the
    /// regular one is not lowered.
    pub(crate) validity_cap: Option<usize>,
}

/// One copy: a local node, its builder RPC on HTTP behind a relay, and its pool.
pub(crate) struct Node {
    pub(crate) instance: LocalInstance,
    /// The new mempool; `None` on the old side.
    pub(crate) mempool: Option<Mempool>,
    pub(crate) leader: Arc<AtomicBool>,
    pub(crate) relay: Relay,
    pub(crate) provider: RootProvider<Base>,
    /// The node's own HTTP port, behind the relay.
    pub(crate) port: u16,
}

impl Node {
    /// Starts a node as `setup` says, loading from `peers` on the new side. Its pools' caps are
    /// the production ones, 16 transactions per account, unless `setup` lowers a budget. The old
    /// pool's counts are raised above the new pool's, so neither side's limit is the old pool's
    /// subpools, unless `setup` lowers them.
    pub(crate) async fn start(setup: &Setup, peers: Vec<Url>, leader: bool) -> eyre::Result<Self> {
        let port = get_available_port();
        let relay = Relay::start(port).await?;
        Self::start_behind(setup, peers, leader, port, relay).await
    }

    /// Starts a node on `port`, behind `relay`: a restarted copy keeps both, so the ingresses
    /// reach it where they reached the copy it replaces.
    async fn start_behind(
        setup: &Setup,
        peers: Vec<Url>,
        leader: bool,
        port: u16,
        relay: Relay,
    ) -> eyre::Result<Self> {
        let mut node = default_node_config();
        node.rpc.http = true;
        node.rpc.http_addr = Ipv4Addr::LOCALHOST.into();
        node.rpc.http_port = port;
        node.rpc.rpc_max_connections = MAX_CONNECTIONS.into();
        let old_cap = setup.regular_cap.or(setup.validity_cap).unwrap_or(200_000);
        node.txpool.pending_max_count = old_cap;
        node.txpool.basefee_max_count = old_cap;
        node.txpool.queued_max_count = old_cap;
        node.txpool.pending_max_size = 2_048;
        node.txpool.basefee_max_size = 2_048;
        node.txpool.queued_max_size = 2_048;
        node.txpool.max_account_slots = 16;
        // One build per block, as with one-shot building: the one at the forkchoice update.
        node.builder.interval = Duration::from_secs(60);
        let mut pool = Config::default();
        pool.regular.max_count = setup.regular_cap.unwrap_or(pool.regular.max_count);
        pool.validity.max_count = setup.validity_cap.unwrap_or(pool.validity.max_count);
        let mut config = BuilderConfig::for_tests()
            .with_mempool_flag(setup.flag)
            .with_mempool_peers(peers)
            .with_mempool_pool(pool);
        config.mempool_workers = setup.workers.try_into()?;
        let leader = Arc::new(AtomicBool::new(leader));
        let api = BuilderApiExtensionArgs::from(BuilderApiExtensionConfig::default())
            .with_mempool(Arc::clone(&config.mempool))
            .with_leader(Arc::clone(&leader));
        let instance = LocalInstanceBuilder::new(config)
            .with_node_config(node)
            .with_db_max_size(setup.db_gib << 30)
            .install_ext::<BuilderApiExtension>(api)
            .install_ext::<SendRawTransactionValidityExtension>(
                SendRawTransactionValidityConfig::default(),
            )
            .build()
            .await?;
        let mempool = match instance.builder_config().mempool.get() {
            Some(MempoolMode::On(mempool)) => Some(mempool.clone()),
            _ => None,
        };
        let provider = instance.provider().await?;
        Ok(Self { instance, mempool, leader, relay, provider, port })
    }

    /// The node's own HTTP URL, not through the relay.
    pub(crate) fn url(&self) -> Url {
        format!("http://127.0.0.1:{}", self.port).parse().expect("a valid URL")
    }

    /// The node's pooled transactions.
    pub(crate) fn pool_len(&self) -> usize {
        self.mempool.as_ref().map_or_else(|| self.old_pool().pool_size().total, Mempool::len)
    }

    /// The old side's pool.
    pub(crate) fn old_pool(&self) -> Arc<dyn ExternalTransactionPool> {
        self.instance.pool_handle()
    }

    /// Whether the node's pool holds `hash`. The old side does not tell, and holds none.
    pub(crate) fn holds(&self, hash: &TxHash) -> bool {
        self.mempool.as_ref().is_some_and(|mempool| mempool.get(hash).is_some())
    }
}

/// Imports `payload` through `engine` and makes it the head. Takes the engine API rather than
/// the node, as a node cannot be shared across threads.
async fn import(engine: &EngineApi<Ipc>, payload: &BaseExecutionPayloadV4) -> eyre::Result<()> {
    let status = engine.new_payload(payload.clone(), vec![], B256::ZERO, Requests::default());
    let status = status.await?.status;
    eyre::ensure!(status == PayloadStatusEnum::Valid, "payload not valid: {status:?}");
    let hash = payload.payload_inner.payload_inner.payload_inner.block_hash;
    // A zero safe and finalized hash leaves finality where it is, so a reorg is allowed.
    engine.update_forkchoice(B256::ZERO, hash, None).await?;
    Ok(())
}

/// The chain every copy follows, and the copies.
pub(crate) struct Chain {
    pub(crate) nodes: Vec<Node>,
    /// The copy that builds.
    pub(crate) leader: usize,
    pub(crate) head: Block<Transaction>,
    /// The head's number, read without the lock: the generator dates the expiry of each
    /// validity transaction from it as it sends it.
    pub(crate) number: Arc<AtomicU64>,
    pub(crate) gas_limit: u64,
    /// How long a build runs before the conductor takes its payload.
    pub(crate) build_wait: Duration,
    /// Every payload from block 1 on, to replay on a restarted copy, when kept.
    pub(crate) payloads: Option<Vec<BaseExecutionPayloadV4>>,
    /// The canonical block number of every included transaction.
    pub(crate) included: HashMap<TxHash, u64>,
    /// Transactions a canonical block included that an earlier canonical block had included.
    pub(crate) duplicated: usize,
}

impl Chain {
    /// Starts `copies` nodes as `setup` says, each loading from those before it, the first
    /// leading. With `keep`, the conductor keeps every payload, for restarts.
    pub(crate) async fn start(
        setup: &Setup,
        copies: usize,
        gas_limit: u64,
        build_wait: Duration,
        keep: bool,
    ) -> eyre::Result<Self> {
        let mut nodes: Vec<Node> = Vec::with_capacity(copies);
        for index in 0..copies {
            // The copies started before it, by their own port: the relays are the ingress's.
            let peers = nodes.iter().map(Node::url).collect();
            nodes.push(Node::start(setup, peers, index == 0).await?);
        }
        let provider = nodes[0].provider.clone();
        let head = provider.get_block_by_number(0.into()).full().await?;
        let head = head.ok_or_else(|| eyre::eyre!("no genesis"))?.map_header(|h| h.into_inner());
        Ok(Self {
            nodes,
            leader: 0,
            head,
            number: Arc::new(AtomicU64::new(0)),
            gas_limit,
            build_wait,
            payloads: keep.then(Vec::new),
            included: HashMap::new(),
            duplicated: 0,
        })
    }

    /// Builds a block on the head from the leader's pool, opening with `txs`.
    pub(crate) async fn build(&mut self, txs: Vec<Bytes>) -> eyre::Result<Block<Transaction>> {
        let parent = self.head.clone();
        self.build_on(&parent, txs, false).await
    }

    /// Builds a child of `parent` on the leader, opening with `txs`, from its pool unless
    /// `empty`, imports it on every copy and makes it the head: a reorg when `parent` is not the
    /// head.
    pub(crate) async fn build_on(
        &mut self,
        parent: &Block<Transaction>,
        txs: Vec<Bytes>,
        empty: bool,
    ) -> eyre::Result<Block<Transaction>> {
        let now = chrono::Utc::now().timestamp() as u64;
        let l1_info = l1_info(parent)?;
        let attributes = BasePayloadAttributes {
            payload_attributes: PayloadAttributes {
                // The job lives until this time: at least two seconds ahead of the clock, which
                // `now` truncates, so it outlives the build wait.
                timestamp: (parent.header.timestamp + 1).max(now + 3),
                parent_beacon_block_root: Some(B256::ZERO),
                withdrawals: Some(vec![]),
                ..Default::default()
            },
            transactions: Some([l1_info].into_iter().chain(txs).collect()),
            no_tx_pool: Some(empty),
            gas_limit: Some(self.gas_limit),
            eip_1559_params: Some(B64::from(
                (u64::from(DEFAULT_DENOMINATOR) << 32) | u64::from(DEFAULT_ELASTICITY),
            )),
            min_base_fee: Some(0),
        };
        let attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope>::try_new(
            parent.header.hash,
            attributes,
            3,
        )?;
        let engines: Vec<_> = self.nodes.iter().map(|node| node.instance.engine_api()).collect();
        let provider = self.nodes[self.leader].provider.clone();
        let engine = &engines[self.leader];
        let started =
            engine.update_forkchoice(B256::ZERO, parent.header.hash, Some(attributes)).await?;
        let id = started.payload_id.ok_or_else(|| eyre::eyre!("no payload job: {started:?}"))?;
        tokio::time::sleep(self.build_wait).await;
        let payload = engine.get_payload(id).await?.execution_payload;
        for engine in &engines {
            import(engine, &payload).await?;
        }
        let hash = payload.payload_inner.payload_inner.payload_inner.block_hash;
        if let Some(payloads) = &mut self.payloads {
            payloads.push(payload);
        }
        let block = provider.get_block_by_hash(hash).full().await?;
        let block = block.ok_or_else(|| eyre::eyre!("block {hash} is not served"))?;
        let block = block.map_header(|header| header.into_inner());
        let number = block.header.number;
        self.included.retain(|_, included| *included < number);
        // Leaves out the L1 info deposit, the same in every block whose L1 origin is the same.
        for hash in block.transactions.hashes().skip(1) {
            if self.included.insert(hash, number).is_some() {
                self.duplicated += 1;
            }
        }
        self.number.store(number, Ordering::Relaxed);
        self.head = block.clone();
        Ok(block)
    }

    /// Funds `addresses` with `amount` wei each, in as many blocks as their deposits take.
    pub(crate) async fn fund(&mut self, addresses: &[Address], amount: u128) -> eyre::Result<()> {
        for chunk in addresses.chunks((self.gas_limit / FUNDING_GAS) as usize) {
            let deposits = chunk.iter().map(|address| deposit(*address, amount)).collect();
            self.build(deposits).await?;
        }
        Ok(())
    }

    /// Deploys `runtime` from `deployer`, whose next nonce is `nonce`, and returns its address.
    pub(crate) async fn deploy(
        &mut self,
        deployer: &PrivateKeySigner,
        nonce: u64,
        chain_id: u64,
        runtime: &[u8],
    ) -> eyre::Result<Address> {
        let tx = TxEip1559 {
            chain_id,
            nonce,
            gas_limit: 200_000,
            max_fee_per_gas: 100_000_000_000,
            max_priority_fee_per_gas: 0,
            to: TxKind::Create,
            input: crate::mix::init_code(runtime),
            ..Default::default()
        };
        let tx = sign_base_tx(deployer, BaseTypedTransaction::Eip1559(tx))?;
        self.build(vec![tx.encoded_2718().into()]).await?;
        let address = deployer.address().create(nonce);
        let provider = self.nodes[self.leader].provider.clone();
        let code = provider.get_code_at(address).await?;
        eyre::ensure!(code.as_ref() == runtime, "the contract at {address} is not deployed");
        Ok(address)
    }

    /// Makes copy `next` the leader: the old leader's bit goes down, then `next`'s goes up.
    pub(crate) fn flip(&mut self, next: usize) {
        self.nodes[self.leader].leader.store(false, Ordering::Relaxed);
        self.nodes[next].leader.store(true, Ordering::Relaxed);
        self.leader = next;
    }

    /// Restarts copy `index`, a follower: a new node on a fresh database, which replays the
    /// kept payloads and loads its pool from the other copies. Returns once it is at the head;
    /// its pool may still be loading.
    pub(crate) async fn restart(&mut self, setup: &Setup, index: usize) -> eyre::Result<()> {
        assert_ne!(index, self.leader, "only a follower restarts");
        let peers = (0..self.nodes.len())
            .filter(|peer| *peer != index)
            .map(|peer| self.nodes[peer].url())
            .collect();
        let old = self.nodes.remove(index);
        let (port, relay) = (old.port, old.relay);
        drop(old.instance);
        let node = Node::start_behind(setup, peers, false, port, relay).await?;
        let engine = node.instance.engine_api();
        for payload in self.payloads.as_ref().expect("restarts need kept payloads") {
            import(&engine, payload).await?;
        }
        self.nodes.insert(index, node);
        Ok(())
    }
}

/// The L1 info deposit of `parent`'s child: the same as `parent`'s, or the driver's for the
/// genesis block's child.
fn l1_info(parent: &Block<Transaction>) -> eyre::Result<Bytes> {
    let input = parent
        .transactions
        .txns()
        .next()
        .map_or_else(|| Bytes::from_static(JOVIAN_DATA), |info| info.input().clone());
    let deposit = TxDeposit {
        source_hash: B256::default(),
        from: address!("DeaDDEaDDeAdDeAdDEAdDEaddeAddEAdDEAd0001"),
        to: TxKind::Call(address!("4200000000000000000000000000000000000015")),
        mint: 0,
        value: U256::ZERO,
        gas_limit: 210_000,
        is_system_transaction: false,
        input,
    };
    let deposit = BaseTypedTransaction::Deposit(deposit);
    Ok(sign_base_tx(&PrivateKeySigner::random(), deposit)?.encoded_2718().into())
}

/// A deposit that mints `amount` wei to `address`, sent from it.
fn deposit(address: Address, amount: u128) -> Bytes {
    let deposit = TxDeposit {
        source_hash: B256::default(),
        from: address,
        to: TxKind::Create,
        mint: amount,
        value: U256::ZERO,
        gas_limit: 210_000,
        is_system_transaction: false,
        input: Bytes::new(),
    };
    let deposit = sign_base_tx(&PrivateKeySigner::random(), BaseTypedTransaction::Deposit(deposit));
    deposit.expect("signs").encoded_2718().into()
}
