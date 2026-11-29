//! The case generator: it simulates an L1 chain, a sequencer that builds L2 blocks on it with
//! base-consensus's own attributes builder, and a batcher that posts those blocks back to L1 as
//! calldata and blob frames, then perturbs what reaches L1 (lost, duplicated, reordered, late
//! and garbage frames, invalid and misplaced batches, wrong signers, deposits, system config
//! updates, reorgs) and the ops the clients see (head steps, finality, unsafe payloads, restarts).

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use alloy_consensus::{
    Block, BlockBody, EMPTY_OMMER_ROOT_HASH, EMPTY_ROOT_HASH, Header, Receipt, ReceiptEnvelope,
    ReceiptWithBloom, SignableTransaction, TxEip1559, TxEip4844, TxEip4844Variant, TxEnvelope,
    TxLegacy, TxReceipt, proofs,
};
use alloy_eips::{
    BlockNumHash,
    eip2718::Encodable2718,
    eip4844::{Blob, env_settings::EnvKzgSettings, kzg_to_versioned_hash},
    eip7685::EMPTY_REQUESTS_HASH,
};
use alloy_genesis::ChainConfig;
use alloy_primitives::{Address, B256, Bytes, Log, LogData, TxKind, U256, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use async_trait::async_trait;
use base_common_consensus::BaseBlock;
use base_common_genesis::{
    BaseFeature, ChainGenesis, RollupConfig, SystemConfig, SystemConfigUpdate,
};
use base_consensus_derive::{
    AttributesBuilder, ChainProvider, L2ChainProvider, PipelineError, PipelineErrorKind,
    StatefulAttributesBuilder,
};
use base_protocol::{
    Batch, BatchValidationProvider, BlockInfo, ChannelId, Deposits, Frame, L2BlockInfo,
    SingleBatch, SpanBatch, to_system_config,
};
use rand::{Rng, SeedableRng, rngs::StdRng};

use crate::{KnownL2Block, L1Block, L1BlockData, L2Block, MockEl, Scenario, Step};

/// Which slice of the upgrade history a case runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Everything through Everest active from genesis (singular batches only).
    Tip,
    /// Through Jovian/Azul..Cobalt from genesis, Denim (and Everest) activating mid-case.
    DenimTransition,
    /// Holocene through Cobalt, no Denim: span batches and strict ordering.
    Holocene,
    /// Granite/Fjord without Holocene: out-of-order frames, future batches.
    PreHolocene,
}

impl Profile {
    /// Picks a profile, weighted toward the tip.
    pub fn pick(rng: &mut impl Rng) -> Self {
        match rng.random_range(0..100) {
            0..55 => Self::Tip,
            55..75 => Self::DenimTransition,
            75..90 => Self::Holocene,
            _ => Self::PreHolocene,
        }
    }

    /// Short name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Tip => "tip",
            Self::DenimTransition => "denim-transition",
            Self::Holocene => "holocene",
            Self::PreHolocene => "pre-holocene",
        }
    }
}

const L1_GENESIS_TIME: u64 = 1_790_000_000;
const L1_CHAIN_ID: u64 = 1;
const L2_CHAIN_ID: u64 = 84_538_453;

fn key(seed: u64) -> PrivateKeySigner {
    let mut bytes = keccak256(seed.to_be_bytes()).0;
    bytes[0] = 1;
    PrivateKeySigner::from_bytes(&B256::from(bytes)).expect("valid key")
}

/// The L1 view the generator's sequencer reads through.
#[derive(Clone, Debug, Default)]
struct GenL1 {
    blocks: Arc<Mutex<HashMap<B256, Arc<L1Block>>>>,
    canonical: Arc<Mutex<Vec<B256>>>,
}

#[async_trait]
impl ChainProvider for GenL1 {
    type Error = PipelineErrorKind;

    async fn header_by_hash(&mut self, hash: B256) -> Result<Header, Self::Error> {
        let blocks = self.blocks.lock().expect("lock");
        blocks
            .get(&hash)
            .map(|b| b.data.header.clone())
            .ok_or(PipelineError::Provider(format!("no L1 {hash}")).temp())
    }

    async fn block_info_by_number(&mut self, number: u64) -> Result<BlockInfo, Self::Error> {
        let canonical = self.canonical.lock().expect("lock");
        let blocks = self.blocks.lock().expect("lock");
        let hash = canonical
            .get(number as usize)
            .ok_or(PipelineError::Provider(format!("no L1 #{number}")).temp())?;
        let header = &blocks[hash].data.header;
        Ok(BlockInfo::new(*hash, number, header.parent_hash, header.timestamp))
    }

    async fn receipts_by_hash(&mut self, hash: B256) -> Result<Vec<Receipt>, Self::Error> {
        let blocks = self.blocks.lock().expect("lock");
        let block =
            blocks.get(&hash).ok_or(PipelineError::Provider(format!("no L1 {hash}")).temp())?;
        Ok(block
            .receipts
            .iter()
            .map(|r| Receipt {
                status: r.status().into(),
                cumulative_gas_used: r.cumulative_gas_used(),
                logs: r.logs().to_vec(),
            })
            .collect())
    }

    async fn block_info_and_transactions_by_hash(
        &mut self,
        hash: B256,
    ) -> Result<(BlockInfo, Vec<TxEnvelope>), Self::Error> {
        let blocks = self.blocks.lock().expect("lock");
        let block =
            blocks.get(&hash).ok_or(PipelineError::Provider(format!("no L1 {hash}")).temp())?;
        let h = &block.data.header;
        Ok((BlockInfo::new(hash, h.number, h.parent_hash, h.timestamp), block.txs.clone()))
    }
}

/// The L2 view the generator's sequencer reads through: its own EL.
#[derive(Clone, Debug)]
struct GenL2 {
    el: Arc<Mutex<MockEl>>,
    cfg: Arc<RollupConfig>,
}

impl GenL2 {
    #[allow(clippy::result_large_err)]
    fn block(&self, number: u64) -> Result<Arc<L2Block>, PipelineErrorKind> {
        self.el
            .lock()
            .expect("lock")
            .by_number(number)
            .ok_or(PipelineError::Provider(format!("no L2 #{number}")).temp())
    }
}

#[async_trait]
impl BatchValidationProvider for GenL2 {
    type Error = PipelineErrorKind;

    async fn l2_block_info_by_number(&mut self, number: u64) -> Result<L2BlockInfo, Self::Error> {
        let block = self.block(number)?;
        L2BlockInfo::from_block_and_genesis(&block.block, &self.cfg.genesis)
            .map_err(|e| PipelineError::Provider(e.to_string()).crit())
    }

    async fn l2_block_info_by_hash(&mut self, hash: B256) -> Result<L2BlockInfo, Self::Error> {
        let block = self
            .el
            .lock()
            .expect("lock")
            .block(&hash)
            .ok_or(PipelineError::Provider(format!("no L2 {hash}")).temp())?;
        L2BlockInfo::from_block_and_genesis(&block.block, &self.cfg.genesis)
            .map_err(|e| PipelineError::Provider(e.to_string()).crit())
    }

    async fn block_by_number(&mut self, number: u64) -> Result<BaseBlock, Self::Error> {
        Ok(self.block(number)?.block.clone())
    }
}

#[async_trait]
impl L2ChainProvider for GenL2 {
    type Error = PipelineErrorKind;

    async fn system_config_by_l2_hash(
        &mut self,
        hash: B256,
        rollup_config: Arc<RollupConfig>,
    ) -> Result<SystemConfig, PipelineErrorKind> {
        let block = self
            .el
            .lock()
            .expect("lock")
            .block(&hash)
            .ok_or(PipelineError::Provider(format!("no L2 {hash}")).temp())?;
        to_system_config(&block.block, &rollup_config)
            .map_err(|e| PipelineError::Provider(e.to_string()).crit())
    }
}

/// A sequenced L2 block.
#[derive(Clone, Debug)]
struct Sequenced {
    block: Arc<L2Block>,
    info: L2BlockInfo,
}

/// A frame on its way to L1, with what the batcher does with it.
#[derive(Clone, Debug)]
struct Outgoing {
    data: Vec<u8>,
    /// Earliest L1 block to post it in.
    not_before: u64,
}

/// What a case may do wrong, rolled once per case.
#[derive(Clone, Debug, Default)]
struct Chaos {
    drop_frame: f64,
    dup_frame: f64,
    swap_frames: f64,
    delay_frame: f64,
    garbage_frame: f64,
    wrong_signer: f64,
    wrong_inbox: f64,
    bad_version: f64,
    failed_receipt: f64,
    bad_batch: f64,
    dup_batch: f64,
    skip_batch: f64,
    deposit: f64,
    bad_deposit: f64,
    sys_update: f64,
    reorg: f64,
    restart: f64,
    unsafe_ahead: f64,
    unsafe_conflict: f64,
    sequencer_lag: f64,
    slot_skip: f64,
    blob: f64,
    span: f64,
    brotli: f64,
    batcher_idle: f64,
    /// The served L1 switches to a short side branch, replacing a batcher block with blobs,
    /// before the CL is told; the head report follows some ops later.
    silent_reorg: f64,
    /// The served L1 switches to a twin of a batcher block with blobs (same slot, unrelated
    /// blobs) right after each CL's first by-number read of it, before its blob fetch.
    read_switch: f64,
}

impl Chaos {
    fn roll(rng: &mut StdRng) -> Self {
        let mut p = |max: f64| if rng.random_bool(0.5) { rng.random_range(0.0..max) } else { 0.0 };
        let mut chaos = Self {
            drop_frame: p(0.05),
            dup_frame: p(0.08),
            swap_frames: p(0.1),
            delay_frame: p(0.1),
            garbage_frame: p(0.05),
            wrong_signer: p(0.05),
            wrong_inbox: p(0.05),
            bad_version: p(0.03),
            failed_receipt: p(0.05),
            bad_batch: p(0.04),
            dup_batch: p(0.08),
            skip_batch: p(0.03),
            deposit: p(0.4),
            bad_deposit: p(0.03),
            sys_update: p(0.15),
            reorg: p(0.08),
            restart: p(0.05),
            unsafe_ahead: p(0.3),
            unsafe_conflict: p(0.05),
            sequencer_lag: p(0.5),
            slot_skip: p(0.15),
            blob: rng.random_range(0.0..1.0),
            span: rng.random_range(0.0..1.0),
            brotli: rng.random_range(0.0..1.0),
            batcher_idle: rng.random_range(0.0..0.7),
            silent_reorg: if rng.random_bool(0.3) { rng.random_range(0.0..0.3) } else { 0.0 },
            read_switch: if rng.random_bool(0.3) { rng.random_range(0.0..0.3) } else { 0.0 },
        };
        // A third of cases keep at most one knob that loses or corrupts batcher data, so the
        // derived chain follows the sequencer's for long stretches instead of splitting early.
        if rng.random_bool(0.35) {
            let keep = rng.random_range(0..9);
            let lossy = [
                &mut chaos.drop_frame,
                &mut chaos.garbage_frame,
                &mut chaos.wrong_signer,
                &mut chaos.wrong_inbox,
                &mut chaos.bad_version,
                &mut chaos.failed_receipt,
                &mut chaos.bad_batch,
                &mut chaos.skip_batch,
                &mut chaos.bad_deposit,
            ];
            for (i, knob) in lossy.into_iter().enumerate() {
                if i != keep {
                    *knob = 0.0;
                }
            }
        }
        chaos
    }
}

/// Generator state for one case.
pub struct Generator {
    rng: StdRng,
    profile: Profile,
    chaos: Chaos,
    cfg: Arc<RollupConfig>,
    l1_cfg: Arc<ChainConfig>,
    rt: tokio::runtime::Runtime,
    l1: GenL1,
    /// Main chain blocks in order.
    main: Vec<Arc<L1Block>>,
    /// Blocks of reorged-out branches.
    side: Vec<Arc<L1Block>>,
    el: Arc<Mutex<MockEl>>,
    builder: StatefulAttributesBuilder<GenL1, GenL2>,
    l2: Vec<Sequenced>,
    batched_to: usize,
    outgoing: VecDeque<Outgoing>,
    batcher: PrivateKeySigner,
    next_batcher: Option<(u64, PrivateKeySigner)>,
    batcher_nonce: u64,
    users: Vec<PrivateKeySigner>,
    user_nonce: HashMap<Address, u64>,
    steps: Vec<Step>,
    excess_blob_gas: u64,
    base_fee: u64,
    kzg_cache: HashMap<B256, B256>,
    notes: Vec<String>,
    /// The sequencer hit an error it cannot build past (an undecodable deposit).
    halted: bool,
    /// Batcher chaos has likely made the derived chain leave the sequencer's. A real sequencer
    /// then follows the derived chain; this one keeps its own, so its unsafe payloads would make
    /// every CL reset and re-derive on each one. Gossip ahead becomes rare after that.
    diverged: bool,
    /// The timestamp of the block the next `build_l1` twins: it takes that slot and carries one
    /// blob no batcher sent, so the beacon serves other blobs there.
    twin: Option<u64>,
    clean: bool,
}

impl std::fmt::Debug for Generator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Generator").field("profile", &self.profile).finish_non_exhaustive()
    }
}

impl Generator {
    /// A generator for case `seed` with nothing going wrong: every frame posted once, in order,
    /// no reorgs, deposits or config updates, no unsafe payloads beyond the bootstrap one.
    pub fn clean(seed: u64, profile: Option<Profile>) -> Self {
        let mut generator = Self::new(seed, profile);
        generator.clean = true;
        generator.chaos = Chaos {
            blob: generator.chaos.blob,
            span: generator.chaos.span,
            brotli: generator.chaos.brotli,
            ..Default::default()
        };
        generator
    }

    /// A generator for case `seed`.
    pub fn new(seed: u64, profile: Option<Profile>) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let profile = profile.unwrap_or_else(|| Profile::pick(&mut rng));
        let chaos = Chaos::roll(&mut rng);
        let batcher = key(seed.wrapping_mul(7).wrapping_add(1));
        let users = (0..6).map(|i| key(1000 + i)).collect();

        // L1 genesis.
        let l1_genesis = Header {
            number: 0,
            timestamp: L1_GENESIS_TIME,
            gas_limit: 60_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            withdrawals_root: Some(EMPTY_ROOT_HASH),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            requests_hash: Some(EMPTY_REQUESTS_HASH),
            ..Default::default()
        };
        let l1_genesis = Arc::new(
            L1Block::new(L1BlockData {
                header: l1_genesis,
                txs: vec![],
                receipts: vec![],
                blobs: vec![],
                beacon_missing: false,
            })
            .expect("genesis decodes"),
        );

        let mut cfg = RollupConfig {
            block_time: 2,
            max_sequencer_drift: 600,
            seq_window_size: rng.random_range(8..40),
            channel_timeout: rng.random_range(6..30),
            granite_channel_timeout: rng.random_range(4..20),
            l1_chain_id: L1_CHAIN_ID,
            l2_chain_id: L2_CHAIN_ID.into(),
            batch_inbox_address: Address::repeat_byte(0xff),
            deposit_contract_address: Address::repeat_byte(0xd0),
            l1_system_config_address: Address::repeat_byte(0x5c),
            protocol_versions_address: Address::repeat_byte(0x9a),
            ..Default::default()
        };
        let u = &mut cfg.upgrades;
        let zero = Some(0);
        u.regolith_time = zero;
        u.canyon_time = zero;
        u.delta_time = zero;
        u.ecotone_time = zero;
        u.fjord_time = zero;
        u.granite_time = zero;
        let later = |rng: &mut StdRng| Some(L1_GENESIS_TIME + rng.random_range(40..400));
        match profile {
            Profile::PreHolocene => {
                if rng.random_bool(0.3) {
                    u.granite_time = later(&mut rng);
                }
                if rng.random_bool(0.3) {
                    u.holocene_time = later(&mut rng);
                }
            }
            Profile::Holocene | Profile::DenimTransition | Profile::Tip => {
                u.holocene_time = zero;
                u.pectra_blob_schedule_time = zero;
                u.isthmus_time = zero;
                u.jovian_time = zero;
                u.base.azul = zero;
                u.base.beryl = zero;
                u.base.cobalt = zero;
                if profile == Profile::Holocene && rng.random_bool(0.3) {
                    u.jovian_time = later(&mut rng);
                    u.base.azul = u.jovian_time;
                    u.base.beryl = u.jovian_time;
                    u.base.cobalt = u.jovian_time;
                }
                if profile == Profile::DenimTransition {
                    u.base.denim = later(&mut rng).map(|t| t - t % 2);
                    if rng.random_bool(0.5) {
                        u.base.everest = u.base.denim.map(|t| t + 2 * rng.random_range(0..40));
                    }
                }
                if profile == Profile::Tip {
                    u.base.denim = zero;
                    u.base.everest = zero;
                }
            }
        }
        cfg.genesis = ChainGenesis {
            l1: BlockNumHash::new(0, l1_genesis.hash),
            l2: Default::default(),
            l2_time: L1_GENESIS_TIME,
            system_config: Some(SystemConfig {
                batcher_address: batcher.address(),
                overhead: U256::ZERO,
                scalar: U256::from_be_bytes({
                    let mut s = [0u8; 32];
                    s[0] = 1;
                    s[24..28].copy_from_slice(&800_000u32.to_be_bytes());
                    s[28..32].copy_from_slice(&2_000u32.to_be_bytes());
                    s
                }),
                gas_limit: 150_000_000,
                base_fee_scalar: None,
                blob_base_fee_scalar: None,
                eip1559_denominator: Some(250),
                eip1559_elasticity: Some(6),
                operator_fee_scalar: Some(0),
                operator_fee_constant: Some(0),
                min_base_fee: Some(0),
                da_footprint_gas_scalar: None,
            }),
        };

        // L2 genesis block.
        let mut genesis = Header {
            number: 0,
            timestamp: L1_GENESIS_TIME,
            gas_limit: 150_000_000,
            base_fee_per_gas: Some(1),
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            transactions_root: EMPTY_ROOT_HASH,
            receipts_root: EMPTY_ROOT_HASH,
            state_root: keccak256(seed.to_be_bytes()),
            withdrawals_root: Some(EMPTY_ROOT_HASH),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        };
        if cfg.is_feature_active_cascading(BaseFeature::DynamicBaseFeeParameters, 0) {
            genesis.extra_data = Bytes::from_static(&[0, 0, 0, 0, 250, 0, 0, 0, 6]);
        }
        if cfg.is_feature_active_cascading(BaseFeature::MinBaseFee, L1_GENESIS_TIME) {
            genesis.extra_data =
                Bytes::from_static(&[1, 0, 0, 0, 250, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        if cfg.is_feature_active_cascading(BaseFeature::EmptyRequestsHash, L1_GENESIS_TIME) {
            genesis.requests_hash = Some(EMPTY_REQUESTS_HASH);
        }
        let genesis = L2Block::new(Block {
            header: genesis,
            body: BlockBody {
                transactions: vec![],
                ommers: vec![],
                withdrawals: Some(Default::default()),
            },
        });
        cfg.genesis.l2 = BlockNumHash::new(0, genesis.hash);
        let cfg = Arc::new(cfg);
        let mut l1_cfg = base_common_chains::Mainnet::l1_config();
        l1_cfg.terminal_total_difficulty = None;
        let l1_cfg = Arc::new(l1_cfg);

        let el = Arc::new(Mutex::new(MockEl::new(
            Arc::clone(&cfg),
            vec![genesis.clone()],
            genesis.hash,
            genesis.hash,
            vec![],
        )));
        let l1 = GenL1::default();
        l1.blocks.lock().expect("lock").insert(l1_genesis.hash, Arc::clone(&l1_genesis));
        l1.canonical.lock().expect("lock").push(l1_genesis.hash);
        let builder = StatefulAttributesBuilder::new(
            Arc::clone(&cfg),
            Arc::clone(&l1_cfg),
            GenL2 { el: Arc::clone(&el), cfg: Arc::clone(&cfg) },
            l1.clone(),
        );
        let info = L2BlockInfo::from_block_and_genesis(&genesis.block, &cfg.genesis)
            .expect("genesis info");
        Self {
            rng,
            profile,
            chaos,
            cfg,
            l1_cfg,
            rt: tokio::runtime::Builder::new_current_thread().build().expect("runtime"),
            l1,
            main: vec![l1_genesis],
            side: vec![],
            el,
            builder,
            l2: vec![Sequenced { block: Arc::new(genesis), info }],
            batched_to: 1,
            outgoing: VecDeque::new(),
            batcher,
            next_batcher: None,
            batcher_nonce: 0,
            users,
            user_nonce: HashMap::new(),
            steps: vec![],
            excess_blob_gas: 0,
            base_fee: 1_000_000_000,
            kzg_cache: HashMap::new(),
            notes: vec![],
            halted: false,
            diverged: false,
            twin: None,
            clean: false,
        }
    }

    fn l2_head(&self) -> &Sequenced {
        self.l2.last().expect("genesis")
    }

    fn user_tx(&mut self) -> Bytes {
        let i = self.rng.random_range(0..self.users.len());
        let signer = self.users[i].clone();
        let nonce = self.user_nonce.entry(signer.address()).or_default();
        let n = *nonce;
        *nonce += 1;
        let to = Address::from(self.rng.random::<[u8; 20]>());
        let input: Vec<u8> =
            (0..self.rng.random_range(0..200)).map(|_| self.rng.random()).collect();
        let tx = if self.rng.random_bool(0.2) {
            let tx = TxLegacy {
                chain_id: Some(L2_CHAIN_ID),
                nonce: n,
                gas_price: 1_000_000,
                gas_limit: 100_000,
                to: TxKind::Call(to),
                value: U256::from(self.rng.random::<u32>()),
                input: input.into(),
            };
            let sig = signer.sign_hash_sync(&tx.signature_hash()).expect("sign");
            TxEnvelope::Legacy(tx.into_signed(sig))
        } else {
            let tx = TxEip1559 {
                chain_id: L2_CHAIN_ID,
                nonce: n,
                gas_limit: 100_000,
                max_fee_per_gas: 2_000_000,
                max_priority_fee_per_gas: 1_000,
                to: TxKind::Call(to),
                value: U256::from(self.rng.random::<u32>()),
                access_list: Default::default(),
                input: input.into(),
            };
            let sig = signer.sign_hash_sync(&tx.signature_hash()).expect("sign");
            TxEnvelope::Eip1559(tx.into_signed(sig))
        };
        tx.encoded_2718().into()
    }

    /// Sequences one L2 block, picking its L1 origin among the L1 blocks built so far.
    fn sequence(&mut self) -> eyre::Result<()> {
        let parent = self.l2_head().clone();
        let number = parent.info.block_info.number + 1;
        let timestamp = self.cfg.l2_block_timestamp(number);
        let origin_number = parent.info.l1_origin.number;
        let next = self.main.get(origin_number as usize + 1).cloned();
        let same_second =
            self.cfg.is_feature_active_cascading(BaseFeature::SubsecondBlocks, timestamp)
                && timestamp == parent.info.block_info.timestamp;
        let drift =
            self.cfg.max_sequencer_drift(self.main[origin_number as usize].data.header.timestamp);
        let past_drift =
            timestamp > self.main[origin_number as usize].data.header.timestamp + drift;
        let mut advance = false;
        if let Some(next) = &next
            && next.data.header.timestamp <= timestamp
            && !same_second
        {
            advance = past_drift || !self.rng.random_bool(self.chaos.sequencer_lag);
        }
        let origin = if advance {
            next.expect("checked")
        } else {
            Arc::clone(&self.main[origin_number as usize])
        };
        let epoch = BlockNumHash::new(origin.number(), origin.hash);
        let mut attributes = self
            .rt
            .block_on(self.builder.prepare_payload_attributes(parent.info, epoch))
            .map_err(|e| eyre::eyre!("sequencer attributes: {e}"))?;
        let deposits_only = timestamp
            > origin.data.header.timestamp
                + self.cfg.max_sequencer_drift(origin.data.header.timestamp);
        if !deposits_only && self.rng.random_bool(0.7) {
            let count = self.rng.random_range(1..5);
            let txs: Vec<Bytes> = (0..count).map(|_| self.user_tx()).collect();
            attributes.transactions.get_or_insert_default().extend(txs);
        }
        attributes.no_tx_pool = Some(true);
        let block = {
            let el = self.el.lock().expect("lock");
            el.build(&parent.block, &attributes).map_err(|e| eyre::eyre!("sequencer build: {e}"))?
        };
        let info = L2BlockInfo::from_block_and_genesis(&block.block, &self.cfg.genesis)?;
        let block = Arc::new(block);
        {
            let mut el = self.el.lock().expect("lock");
            el.insert((*block).clone());
            let hash = block.hash;
            el.handle(
                "engine_forkchoiceUpdatedV3",
                &serde_json::json!([{"headBlockHash": hash, "safeBlockHash": hash, "finalizedBlockHash": hash}]),
            )
            .map_err(|e| eyre::eyre!("sequencer fcu: {}", e.message))?;
            el.events.clear();
        }
        self.l2.push(Sequenced { block, info });
        Ok(())
    }

    fn single_batch(&self, s: &Sequenced) -> SingleBatch {
        SingleBatch {
            parent_hash: s.block.block.header.parent_hash,
            epoch_num: s.info.l1_origin.number,
            epoch_hash: s.info.l1_origin.hash,
            timestamp: s.block.block.header.timestamp,
            transactions: s
                .block
                .block
                .body
                .transactions
                .iter()
                .filter(|tx| !tx.is_deposit())
                .map(|tx| tx.encoded_2718().into())
                .collect(),
        }
    }

    fn encode_batch(batch: &Batch) -> Vec<u8> {
        let mut payload = vec![];
        batch.encode(&mut payload).expect("batch encodes");
        let mut out = vec![];
        alloy_rlp::Header { list: false, payload_length: payload.len() }.encode(&mut out);
        out.extend(payload);
        out
    }

    /// Turns pending L2 blocks into a channel's frames.
    fn batch_up(&mut self, l1_number: u64) {
        let pending = self.l2.len() - self.batched_to;
        if pending == 0 || self.rng.random_bool(self.chaos.batcher_idle) {
            return;
        }
        let take =
            if self.rng.random_bool(0.5) { pending } else { self.rng.random_range(1..=pending) };
        let blocks: Vec<Sequenced> = self.l2[self.batched_to..self.batched_to + take].to_vec();
        self.batched_to += take;

        let first_ts = blocks[0].block.block.header.timestamp;
        let span_allowed =
            !self.cfg.is_feature_active_cascading(BaseFeature::SubsecondBlocks, first_ts)
                || self.rng.random_bool(0.03);
        // Per-batch odds are tuned for 2s blocks; Denim's 200ms blocks get a tenth of them.
        let scale = if self.cfg.is_feature_active_cascading(BaseFeature::SubsecondBlocks, first_ts)
        {
            0.1
        } else {
            1.0
        };
        let mut batches: Vec<Batch> = vec![];
        if span_allowed && self.rng.random_bool(self.chaos.span) {
            let mut span = SpanBatch {
                genesis_timestamp: self.cfg.genesis.l2_time,
                chain_id: L2_CHAIN_ID,
                ..Default::default()
            };
            for s in &blocks {
                if span.append_singular_batch(self.single_batch(s), s.info.seq_num).is_err() {
                    break;
                }
            }
            batches.push(Batch::Span(span));
        } else {
            for s in &blocks {
                let mut single = self.single_batch(s);
                if self.rng.random_bool(self.chaos.skip_batch * scale) {
                    self.notes.push(format!("skipped batch for L2 #{}", s.info.block_info.number));
                    self.diverged = true;
                    continue;
                }
                if self.rng.random_bool(self.chaos.bad_batch * scale) {
                    match self.rng.random_range(0..6) {
                        0 => single.parent_hash = B256::random_with(&mut self.rng),
                        1 => single.epoch_hash = B256::random_with(&mut self.rng),
                        2 => single.timestamp += self.cfg.block_time * self.rng.random_range(1..4),
                        3 => {
                            single.timestamp = single.timestamp.saturating_sub(self.cfg.block_time)
                        }
                        4 => single.transactions.push(Bytes::from_static(&[0x7e, 0xc0])),
                        _ => single.transactions.push(Bytes::new()),
                    }
                    self.notes.push(format!("bad batch for L2 #{}", s.info.block_info.number));
                    self.diverged = true;
                }
                let dup = self.rng.random_bool(self.chaos.dup_batch * scale);
                batches.push(Batch::Single(single.clone()));
                if dup {
                    batches.push(Batch::Single(single));
                }
            }
        }
        let raw: Vec<u8> = batches.iter().flat_map(Self::encode_batch).collect();
        let fjord = self.cfg.is_feature_active_cascading(
            BaseFeature::BrotliCompression,
            self.main[l1_number as usize - 1].data.header.timestamp,
        );
        let compressed = if fjord && self.rng.random_bool(self.chaos.brotli) {
            base_comp::BrotliLevel::Brotli9.compress_channel(&raw).expect("brotli")
        } else {
            miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6)
        };
        let id: ChannelId = self.rng.random();
        let max = if self.clean || self.rng.random_bool(0.5) {
            120_000
        } else {
            self.rng.random_range(40..2_000)
        };
        let chunks: Vec<&[u8]> = compressed.chunks(max).collect();
        let mut frames: Vec<Vec<u8>> = chunks
            .iter()
            .enumerate()
            .map(|(i, c)| Frame::new(id, i as u16, c.to_vec(), i + 1 == chunks.len()).encode())
            .collect();
        if frames.len() > 1 && self.rng.random_bool(self.chaos.swap_frames) {
            let i = self.rng.random_range(0..frames.len() - 1);
            frames.swap(i, i + 1);
            self.notes.push("swapped frames".into());
        }
        for frame in frames {
            if self.rng.random_bool(self.chaos.drop_frame) {
                self.notes.push("dropped frame".into());
                self.diverged = true;
                continue;
            }
            let delay = if self.rng.random_bool(self.chaos.delay_frame) {
                self.rng.random_range(1..40)
            } else {
                0
            };
            let dup = self.rng.random_bool(self.chaos.dup_frame);
            self.outgoing
                .push_back(Outgoing { data: frame.clone(), not_before: l1_number + delay });
            if dup {
                let later = l1_number + self.rng.random_range(0..5);
                self.outgoing.push_back(Outgoing { data: frame, not_before: later });
            }
        }
        if self.rng.random_bool(self.chaos.garbage_frame) {
            let len = self.rng.random_range(1..300);
            let data = (0..len).map(|_| self.rng.random()).collect();
            self.outgoing.push_back(Outgoing { data, not_before: l1_number });
        }
    }

    fn kzg_hash(&mut self, blob: &Blob) -> B256 {
        let key = keccak256(blob.as_slice());
        if let Some(h) = self.kzg_cache.get(&key) {
            return *h;
        }
        let settings = EnvKzgSettings::Default;
        let commitment =
            settings.get().blob_to_kzg_commitment(&c_kzg::Blob::new(blob.0)).expect("commitment");
        let hash = kzg_to_versioned_hash(commitment.as_slice());
        self.kzg_cache.insert(key, hash);
        hash
    }

    fn sign_l1(&self, signer: &PrivateKeySigner, tx: TxEip1559OrBlob) -> TxEnvelope {
        match tx {
            TxEip1559OrBlob::Plain(tx) => {
                let sig = signer.sign_hash_sync(&tx.signature_hash()).expect("sign");
                TxEnvelope::Eip1559(tx.into_signed(sig))
            }
            TxEip1559OrBlob::Blob(tx) => {
                let sig = signer.sign_hash_sync(&tx.signature_hash()).expect("sign");
                TxEnvelope::Eip4844(tx.into_signed(sig).convert::<TxEip4844Variant>())
            }
        }
    }

    /// Builds L1 block `number` on `parent`, posting due frames when `with_batches`.
    fn build_l1(
        &mut self,
        parent: &Arc<L1Block>,
        with_batches: bool,
        side: bool,
    ) -> eyre::Result<Arc<L1Block>> {
        let number = parent.number() + 1;
        let skip = if self.rng.random_bool(self.chaos.slot_skip) {
            12 * self.rng.random_range(1..3)
        } else {
            0
        };
        let twin = self.twin.take();
        let timestamp = twin.unwrap_or(parent.data.header.timestamp + 12 + skip);
        let mut txs: Vec<TxEnvelope> = vec![];
        let mut statuses: Vec<bool> = vec![];
        let mut logs: Vec<Vec<Log>> = vec![];
        let mut blobs: Vec<Blob> = vec![];
        let mut versioned: Vec<B256> = vec![];
        let noise = key(99);
        let mut noise_nonce = number * 100;

        // Deposits.
        if self.rng.random_bool(self.chaos.deposit) {
            for _ in 0..self.rng.random_range(1..4) {
                let from = Address::from(self.rng.random::<[u8; 20]>());
                let to = Address::from(self.rng.random::<[u8; 20]>());
                let mut opaque = vec![];
                opaque.extend(U256::from(self.rng.random::<u64>()).to_be_bytes::<32>());
                opaque.extend(U256::from(self.rng.random::<u32>()).to_be_bytes::<32>());
                opaque.extend(self.rng.random_range(21_000u64..500_000).to_be_bytes());
                opaque.push(u8::from(self.rng.random_bool(0.1)));
                opaque.extend((0..self.rng.random_range(0..100)).map(|_| self.rng.random::<u8>()));
                let mut data = vec![];
                data.extend(U256::from(32).to_be_bytes::<32>());
                data.extend(U256::from(opaque.len()).to_be_bytes::<32>());
                data.extend(&opaque);
                data.resize(data.len().div_ceil(32) * 32, 0);
                let mut version = Deposits::EVENT_VERSION_0;
                if self.rng.random_bool(self.chaos.bad_deposit) {
                    version = B256::with_last_byte(1);
                    self.notes.push(format!("bad deposit version at L1 #{number}"));
                }
                let log = Log {
                    address: self.cfg.deposit_contract_address,
                    data: LogData::new_unchecked(
                        vec![Deposits::EVENT_ABI_HASH, from.into_word(), to.into_word(), version],
                        data.into(),
                    ),
                };
                let tx = TxEip1559 {
                    chain_id: L1_CHAIN_ID,
                    nonce: noise_nonce,
                    gas_limit: 200_000,
                    max_fee_per_gas: 100_000_000_000,
                    max_priority_fee_per_gas: 1,
                    to: TxKind::Call(self.cfg.deposit_contract_address),
                    value: U256::ZERO,
                    access_list: Default::default(),
                    input: Bytes::new(),
                };
                noise_nonce += 1;
                txs.push(self.sign_l1(&noise, TxEip1559OrBlob::Plain(tx)));
                let ok = !self.rng.random_bool(self.chaos.failed_receipt);
                statuses.push(ok);
                logs.push(if ok { vec![log] } else { vec![] });
            }
        }

        // System config updates.
        if self.rng.random_bool(self.chaos.sys_update) {
            let (kind, payload): (u8, Vec<u8>) = match self.rng.random_range(0..8) {
                0 if !side && self.next_batcher.is_none() => {
                    let new = key(self.rng.random());
                    let word = new.address().into_word().to_vec();
                    self.next_batcher = Some((number, new));
                    self.notes.push(format!("batcher change at L1 #{number}"));
                    (0, word)
                }
                1 => {
                    let mut s = [0u8; 32];
                    s[0] = 1;
                    s[24..28].copy_from_slice(&self.rng.random::<u32>().to_be_bytes());
                    s[28..32].copy_from_slice(&self.rng.random::<u32>().to_be_bytes());
                    let mut p = U256::from(self.rng.random::<u16>()).to_be_bytes::<32>().to_vec();
                    p.extend(s);
                    (1, p)
                }
                2 => (
                    2,
                    U256::from(self.rng.random_range(30_000_000u64..300_000_000))
                        .to_be_bytes::<32>()
                        .to_vec(),
                ),
                3 => (3, Address::repeat_byte(3).into_word().to_vec()),
                4 => {
                    let v = ((self.rng.random_range(0u64..500)) << 32)
                        | self.rng.random_range(0u64..20);
                    (4, U256::from(v).to_be_bytes::<32>().to_vec())
                }
                5 => {
                    let mut s = [0u8; 32];
                    s[20..24].copy_from_slice(&self.rng.random::<u32>().to_be_bytes());
                    s[24..32].copy_from_slice(&self.rng.random::<u64>().to_be_bytes());
                    (5, s.to_vec())
                }
                6 => (
                    6,
                    U256::from(self.rng.random_range(0u64..1_000_000)).to_be_bytes::<32>().to_vec(),
                ),
                _ => (7, U256::from(self.rng.random::<u16>()).to_be_bytes::<32>().to_vec()),
            };
            let mut data = vec![];
            data.extend(U256::from(32).to_be_bytes::<32>());
            data.extend(U256::from(payload.len()).to_be_bytes::<32>());
            data.extend(payload);
            let log = Log {
                address: self.cfg.l1_system_config_address,
                data: LogData::new_unchecked(
                    vec![
                        SystemConfigUpdate::TOPIC,
                        SystemConfigUpdate::EVENT_VERSION_0,
                        B256::with_last_byte(kind),
                    ],
                    data.into(),
                ),
            };
            let tx = TxEip1559 {
                chain_id: L1_CHAIN_ID,
                nonce: noise_nonce,
                gas_limit: 100_000,
                max_fee_per_gas: 100_000_000_000,
                max_priority_fee_per_gas: 1,
                to: TxKind::Call(self.cfg.l1_system_config_address),
                value: U256::ZERO,
                access_list: Default::default(),
                input: Bytes::new(),
            };
            noise_nonce += 1;
            txs.push(self.sign_l1(&noise, TxEip1559OrBlob::Plain(tx)));
            statuses.push(true);
            logs.push(vec![log]);
        }

        // Batcher transactions.
        if with_batches {
            if let Some((at, _)) = &self.next_batcher
                && *at < number
                && let Some((_, new)) = self.next_batcher.take()
            {
                self.batcher = new;
                self.batcher_nonce = 0;
            }
            let mut due = vec![];
            let mut rest = VecDeque::new();
            while let Some(o) = self.outgoing.pop_front() {
                if o.not_before <= number && due.len() < 12 {
                    due.push(o.data)
                } else {
                    rest.push_back(o)
                }
            }
            self.outgoing = rest;
            let mut groups: Vec<Vec<Vec<u8>>> = vec![];
            for frame in due {
                if groups.last().is_some_and(|g| g.len() < 4) && self.rng.random_bool(0.3) {
                    groups.last_mut().expect("checked").push(frame);
                } else {
                    groups.push(vec![frame]);
                }
            }
            for group in groups {
                let mut data = vec![0u8];
                if self.rng.random_bool(self.chaos.bad_version) {
                    data[0] = 1;
                    self.notes.push("bad derivation version".into());
                }
                for f in &group {
                    data.extend(f);
                }
                let signer = if self.rng.random_bool(self.chaos.wrong_signer) {
                    self.notes.push("wrong batcher signer".into());
                    self.diverged = true;
                    key(424242)
                } else {
                    self.batcher.clone()
                };
                let to = if self.rng.random_bool(self.chaos.wrong_inbox) {
                    self.notes.push("wrong inbox".into());
                    Address::repeat_byte(0xee)
                } else {
                    self.cfg.batch_inbox_address
                };
                let as_blob = self.rng.random_bool(self.chaos.blob)
                    && data.len() <= base_common_blobs::BlobEncoder::BLOB_MAX_DATA_SIZE;
                let nonce = self.batcher_nonce;
                self.batcher_nonce += 1;
                let tx = if as_blob {
                    let blob =
                        *base_common_blobs::BlobEncoder::encode(&data).expect("blob encodes");
                    let hash = self.kzg_hash(&blob);
                    blobs.push(blob);
                    versioned.push(hash);
                    TxEip1559OrBlob::Blob(TxEip4844 {
                        chain_id: L1_CHAIN_ID,
                        nonce,
                        gas_limit: 21_000,
                        max_fee_per_gas: 100_000_000_000,
                        max_priority_fee_per_gas: 1,
                        to,
                        value: U256::ZERO,
                        access_list: Default::default(),
                        blob_versioned_hashes: vec![hash],
                        max_fee_per_blob_gas: 1_000_000_000,
                        input: Bytes::new(),
                    })
                } else {
                    TxEip1559OrBlob::Plain(TxEip1559 {
                        chain_id: L1_CHAIN_ID,
                        nonce,
                        gas_limit: 1_000_000,
                        max_fee_per_gas: 100_000_000_000,
                        max_priority_fee_per_gas: 1,
                        to: TxKind::Call(to),
                        value: U256::ZERO,
                        access_list: Default::default(),
                        input: data.into(),
                    })
                };
                txs.push(self.sign_l1(&signer, tx));
                statuses.push(!self.rng.random_bool(self.chaos.failed_receipt));
                logs.push(vec![]);
            }
        }

        if twin.is_some() {
            let data: Vec<u8> = (0..64).map(|_| self.rng.random()).collect();
            let blob = *base_common_blobs::BlobEncoder::encode(&data).expect("blob encodes");
            let hash = self.kzg_hash(&blob);
            blobs.push(blob);
            versioned.push(hash);
            let tx = TxEip4844 {
                chain_id: L1_CHAIN_ID,
                nonce: noise_nonce,
                gas_limit: 21_000,
                max_fee_per_gas: 100_000_000_000,
                max_priority_fee_per_gas: 1,
                to: Address::from(self.rng.random::<[u8; 20]>()),
                value: U256::ZERO,
                access_list: Default::default(),
                blob_versioned_hashes: vec![hash],
                max_fee_per_blob_gas: 1_000_000_000,
                input: Bytes::new(),
            };
            noise_nonce += 1;
            txs.push(self.sign_l1(&noise, TxEip1559OrBlob::Blob(tx)));
            statuses.push(true);
            logs.push(vec![]);
        }

        // Noise.
        for _ in 0..self.rng.random_range(0..3) {
            let tx = TxEip1559 {
                chain_id: L1_CHAIN_ID,
                nonce: noise_nonce,
                gas_limit: 21_000,
                max_fee_per_gas: 100_000_000_000,
                max_priority_fee_per_gas: 1,
                to: TxKind::Call(Address::from(self.rng.random::<[u8; 20]>())),
                value: U256::from(1),
                access_list: Default::default(),
                input: Bytes::new(),
            };
            noise_nonce += 1;
            txs.push(self.sign_l1(&noise, TxEip1559OrBlob::Plain(tx)));
            statuses.push(true);
            logs.push(vec![]);
        }

        let mut cumulative = 0;
        let receipts: Vec<ReceiptEnvelope> = txs
            .iter()
            .zip(statuses.iter().zip(logs))
            .map(|(tx, (ok, logs))| {
                cumulative += 21_000;
                let receipt = ReceiptWithBloom::from(Receipt {
                    status: (*ok).into(),
                    cumulative_gas_used: cumulative,
                    logs,
                });
                match tx {
                    TxEnvelope::Eip4844(_) => ReceiptEnvelope::Eip4844(receipt),
                    TxEnvelope::Legacy(_) => ReceiptEnvelope::Legacy(receipt),
                    _ => ReceiptEnvelope::Eip1559(receipt),
                }
            })
            .collect();
        let blob_gas_used = versioned.len() as u64 * 131_072;
        self.excess_blob_gas = (self.excess_blob_gas + self.rng.random_range(0..3 * 131_072))
            .saturating_sub(self.rng.random_range(0..3 * 131_072));
        self.base_fee = (self.base_fee * self.rng.random_range(90..112) / 100).max(7);
        let header = Header {
            parent_hash: parent.hash,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            beneficiary: Address::repeat_byte(0xbe),
            state_root: B256::random_with(&mut self.rng),
            transactions_root: proofs::calculate_transaction_root(&txs),
            receipts_root: proofs::calculate_receipt_root(&receipts),
            logs_bloom: receipts.iter().fold(Default::default(), |mut b, r| {
                b |= r.bloom();
                b
            }),
            difficulty: U256::ZERO,
            number,
            gas_limit: 60_000_000,
            gas_used: cumulative,
            timestamp,
            extra_data: Bytes::new(),
            mix_hash: B256::random_with(&mut self.rng),
            nonce: Default::default(),
            base_fee_per_gas: Some(self.base_fee),
            withdrawals_root: Some(EMPTY_ROOT_HASH),
            blob_gas_used: Some(blob_gas_used),
            excess_blob_gas: Some(self.excess_blob_gas),
            parent_beacon_block_root: Some(B256::random_with(&mut self.rng)),
            requests_hash: Some(EMPTY_REQUESTS_HASH),
            block_access_list_hash: None,
            slot_number: None,
        };
        let data = L1BlockData {
            header,
            txs: txs.iter().map(|t| t.encoded_2718().into()).collect(),
            receipts: receipts.iter().map(|r| r.encoded_2718().into()).collect(),
            blobs: blobs.iter().map(|b| Bytes::copy_from_slice(b.as_slice())).collect(),
            beacon_missing: false,
        };
        Ok(Arc::new(L1Block::new(data)?))
    }

    fn push_main(&mut self, block: Arc<L1Block>) {
        self.l1.blocks.lock().expect("lock").insert(block.hash, Arc::clone(&block));
        self.l1.canonical.lock().expect("lock").push(block.hash);
        self.main.push(block);
    }

    /// Makes read switches (see `Chaos::read_switch`) likely, for targeted cases.
    pub const fn with_read_switches(mut self) -> Self {
        self.chaos.read_switch = 0.5;
        self
    }

    /// Makes silent reorgs (see `Chaos::silent_reorg`) likely, for targeted cases.
    pub const fn with_silent_reorgs(mut self) -> Self {
        self.chaos.silent_reorg = 0.5;
        self
    }

    /// Checks that every finalized label is an ancestor of the L1 head the CLs were last shown,
    /// as on a real L1.
    fn check_finality(&self) -> eyre::Result<()> {
        let blocks = self.l1.blocks.lock().expect("lock");
        let mut head = self.main[0].hash;
        for step in &self.steps {
            match step {
                Step::L1Head { hash } | Step::L1Silent { hash } => head = *hash,
                Step::L1Finalized { hash } => {
                    let mut cursor = head;
                    while cursor != *hash {
                        let block = &blocks[&cursor];
                        eyre::ensure!(
                            block.number() > 0,
                            "finalized L1 {hash} is not an ancestor of the shown head {head}"
                        );
                        cursor = block.data.header.parent_hash;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Generates a case of about `l1_blocks` L1 blocks.
    pub fn generate(mut self, l1_blocks: u64) -> eyre::Result<Scenario> {
        // Bootstrap: the first unsafe block lets the validator finish EL sync.
        let mut finalized = 0u64;
        let mut unsafe_sent = 0u64;
        // The last L1 head the CLs were shown.
        let mut shown = self.main[0].hash;
        for _ in 1..=l1_blocks {
            let parent = Arc::clone(self.main.last().expect("genesis"));
            let next_ts = parent.data.header.timestamp + 12;
            while !self.halted
                && self.cfg.l2_block_timestamp(self.l2_head().info.block_info.number + 1) < next_ts
            {
                if let Err(e) = self.sequence() {
                    self.notes.push(format!("sequencer halted: {e}"));
                    self.halted = true;
                }
            }
            if unsafe_sent == 0 && self.l2.len() > 1 {
                let block = Arc::clone(&self.l2[1].block);
                self.steps.push(Step::Unsafe { envelope: Box::new(block.envelope()) });
                unsafe_sent = 1;
            }
            self.batch_up(parent.number() + 1);
            let block = self.build_l1(&parent, true, false)?;
            self.push_main(Arc::clone(&block));

            // Reorg: show an alternative branch first, then the main chain again.
            if self.rng.random_bool(self.chaos.reorg) && block.number() > 2 {
                let depth = self.rng.random_range(1..=block.number().min(4) as usize);
                let fork = Arc::clone(&self.main[self.main.len() - 1 - depth]);
                let mut tip = fork;
                for _ in 0..depth {
                    let alt = self.build_l1(&tip, false, true)?;
                    self.side.push(Arc::clone(&alt));
                    self.l1.blocks.lock().expect("lock").insert(alt.hash, Arc::clone(&alt));
                    tip = alt;
                }
                self.steps.push(Step::L1Head { hash: tip.hash });
                shown = tip.hash;
                self.notes.push(format!("reorg depth {depth} at L1 #{}", block.number()));
            }

            if !block.data.blobs.is_empty()
                && block.number() > 3
                && self.rng.random_bool(self.chaos.silent_reorg)
            {
                // Silent reorg: the RPC serves a side branch that replaces this batcher block
                // (and up to two before it) before the CLs hear of it. They saw the main block
                // first, or it was served without a report. A later head report shows the side
                // tip; the next main block reorgs back.
                if self.rng.random_bool(0.5) {
                    self.steps.push(Step::L1Head { hash: block.hash });
                } else {
                    self.steps.push(Step::L1Silent { hash: block.hash });
                }
                let depth = self.rng.random_range(1..=3usize);
                let mut tip = Arc::clone(&self.main[self.main.len() - 1 - depth]);
                for _ in 0..depth {
                    let alt = self.build_l1(&tip, false, true)?;
                    self.side.push(Arc::clone(&alt));
                    self.l1.blocks.lock().expect("lock").insert(alt.hash, Arc::clone(&alt));
                    tip = alt;
                }
                self.steps.push(Step::L1Silent { hash: tip.hash });
                for _ in 0..self.rng.random_range(1..=2) {
                    if self.rng.random_bool(0.3) && (unsafe_sent as usize) + 1 < self.l2.len() {
                        self.steps.push(Step::Restart);
                    }
                    if (unsafe_sent as usize) + 1 < self.l2.len() {
                        unsafe_sent += 1;
                        let block = Arc::clone(&self.l2[unsafe_sent as usize].block);
                        self.steps.push(Step::Unsafe { envelope: Box::new(block.envelope()) });
                    }
                }
                self.steps.push(Step::L1Head { hash: tip.hash });
                shown = tip.hash;
                self.notes.push(format!("silent reorg depth {depth} at L1 #{}", block.number()));
            } else if !block.data.blobs.is_empty()
                && block.number() > 3
                && self.rng.random_bool(self.chaos.read_switch)
            {
                // Read switch: each CL's first by-number read of this batcher block returns it,
                // and every read after that sees its twin, so the CL fetches the blobs of a
                // block the RPC no longer serves. The twin is reported a few ops later; the next
                // main block reorgs back.
                let parent = Arc::clone(&self.main[self.main.len() - 2]);
                self.twin = Some(block.data.header.timestamp);
                let alt = self.build_l1(&parent, false, true)?;
                self.side.push(Arc::clone(&alt));
                self.l1.blocks.lock().expect("lock").insert(alt.hash, Arc::clone(&alt));
                // Half hold the firing read, so read-ahead running alongside it still sees
                // the block.
                let hold_ms = if self.rng.random_bool(0.5) { 300 } else { 0 };
                self.steps.push(Step::L1SwitchOnRead {
                    block: block.hash,
                    reads: 1,
                    to: alt.hash,
                    hold_ms,
                });
                self.steps.push(Step::L1Head { hash: block.hash });
                for _ in 0..self.rng.random_range(0..=2) {
                    if (unsafe_sent as usize) + 1 < self.l2.len() {
                        unsafe_sent += 1;
                        let block = Arc::clone(&self.l2[unsafe_sent as usize].block);
                        self.steps.push(Step::Unsafe { envelope: Box::new(block.envelope()) });
                    }
                }
                self.steps.push(Step::L1Head { hash: alt.hash });
                shown = alt.hash;
                self.notes.push(format!("read switch at L1 #{}", block.number()));
            } else if self.rng.random_bool(0.85) {
                self.steps.push(Step::L1Head { hash: block.hash });
                shown = block.hash;
            }
            if self.rng.random_bool(0.3) && block.number() > finalized + 2 {
                finalized =
                    block.number() - self.rng.random_range(1..=(block.number() - finalized).min(6));
                // A finalized block is an ancestor of the head, so a head the CLs have not seen
                // yet, or one on a side branch, gives way to the main head first.
                if shown != block.hash {
                    self.steps.push(Step::L1Head { hash: block.hash });
                    shown = block.hash;
                }
                self.steps.push(Step::L1Finalized { hash: self.main[finalized as usize].hash });
            }
            let unsafe_ahead =
                if self.diverged { self.chaos.unsafe_ahead * 0.1 } else { self.chaos.unsafe_ahead };
            if self.rng.random_bool(unsafe_ahead) && (unsafe_sent as usize) < self.l2.len() - 1 {
                let to = self.rng.random_range(unsafe_sent as usize + 1..self.l2.len());
                for i in unsafe_sent as usize + 1..=to {
                    let block = Arc::clone(&self.l2[i].block);
                    self.steps.push(Step::Unsafe { envelope: Box::new(block.envelope()) });
                }
                unsafe_sent = to as u64;
            }
            if !self.halted && self.rng.random_bool(self.chaos.unsafe_conflict) {
                let parent = self.l2_head().clone();
                let mut attributes = self
                    .rt
                    .block_on(
                        self.builder.prepare_payload_attributes(parent.info, parent.info.l1_origin),
                    )
                    .map_err(|e| eyre::eyre!("conflict attributes: {e}"))?;
                let tx = self.user_tx();
                attributes.transactions.get_or_insert_default().push(tx);
                let block = self.el.lock().expect("lock").build(&parent.block, &attributes);
                if let Ok(block) = block {
                    self.steps.push(Step::Unsafe { envelope: Box::new(block.envelope()) });
                    self.notes.push("conflicting unsafe payload".into());
                }
            }
            if self.rng.random_bool(self.chaos.restart)
                && (unsafe_sent as usize) + 1 < self.l2.len()
            {
                // A restarted validator finishes EL sync on the next gossiped block.
                self.steps.push(Step::Restart);
                unsafe_sent += 1;
                let block = Arc::clone(&self.l2[unsafe_sent as usize].block);
                self.steps.push(Step::Unsafe { envelope: Box::new(block.envelope()) });
            }
        }
        // Drain: post everything still pending so the tail can become safe.
        for _ in 0..3 {
            let parent = Arc::clone(self.main.last().expect("genesis"));
            self.chaos.batcher_idle = 0.0;
            self.batch_up(parent.number() + 1);
            for o in &mut self.outgoing {
                o.not_before = o.not_before.min(parent.number() + 1);
            }
            let block = self.build_l1(&parent, true, false)?;
            self.push_main(Arc::clone(&block));
            self.steps.push(Step::L1Head { hash: block.hash });
        }
        let last = self.main.len() as u64 - 1;
        self.steps.push(Step::L1Finalized { hash: self.main[last as usize - 1].hash });
        self.check_finality()?;

        let genesis = &self.l2[0].block;
        let name = format!(
            "{} seq_window={} channel_timeout={} {}",
            self.profile.name(),
            self.cfg.seq_window_size,
            self.cfg.channel_timeout,
            self.notes.join("; ")
        );
        let mut blocks: Vec<L1BlockData> = self.main.iter().map(|b| b.data.clone()).collect();
        blocks.extend(self.side.iter().map(|b| b.data.clone()));
        Ok(Scenario {
            name,
            rollup_config: (*self.cfg).clone(),
            l1_chain_config: (*self.l1_cfg).clone(),
            beacon_genesis: L1_GENESIS_TIME - 12 * 1000,
            l1_blocks: blocks,
            l2_chain: vec![KnownL2Block { header: genesis.block.header.clone(), txs: vec![] }],
            l2_safe: None,
            l2_finalized: None,
            known_l2: vec![],
            sequenced_to: self.l2_head().info.block_info.number,
            steps: self.steps,
        })
    }
}

enum TxEip1559OrBlob {
    Plain(TxEip1559),
    Blob(TxEip4844),
}
