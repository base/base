//! An executor constructor.

use alloc::boxed::Box;
use core::fmt::Debug;

use alloy_consensus::{Header, Sealed};
use alloy_evm::{EvmFactory, FromRecoveredTx, FromTxWithEncoded, revm::context::BlockEnv};
use alloy_primitives::B256;
use async_trait::async_trait;
use base_common_consensus::BaseTxEnvelope;
use base_common_evm::{BaseSpecId, BaseTxEnv};
use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_proof_driver::Executor;
use base_proof_executor::{BlockBuildingOutcome, StatelessL2Builder, TrieDBProvider};
use base_proof_mpt::TrieHinter;

/// An executor wrapper type.
#[derive(Debug)]
pub struct BaseExecutor<'a, P, H, Evm>
where
    P: TrieDBProvider + Send + Sync + Clone,
    H: TrieHinter + Send + Sync + Clone,
    Evm: EvmFactory + Send + Sync + Clone,
{
    /// The rollup config for the executor.
    rollup_config: &'a RollupConfig,
    /// The trie provider for the executor.
    trie_provider: P,
    /// The trie hinter for the executor.
    trie_hinter: H,
    /// The evm factory for the executor.
    evm_factory: Evm,
    /// The executor.
    inner: Option<StatelessL2Builder<'a, P, H, Evm>>,
}

impl<'a, P, H, Evm> BaseExecutor<'a, P, H, Evm>
where
    P: TrieDBProvider + Send + Sync + Clone,
    H: TrieHinter + Send + Sync + Clone,
    Evm: EvmFactory + Send + Sync + Clone,
{
    /// Creates a new executor.
    pub const fn new(
        rollup_config: &'a RollupConfig,
        trie_provider: P,
        trie_hinter: H,
        evm_factory: Evm,
        inner: Option<StatelessL2Builder<'a, P, H, Evm>>,
    ) -> Self {
        Self { rollup_config, trie_provider, trie_hinter, evm_factory, inner }
    }
}

#[async_trait]
impl<P, H, Evm> Executor for BaseExecutor<'_, P, H, Evm>
where
    P: TrieDBProvider + Debug + Send + Sync + Clone,
    H: TrieHinter + Debug + Send + Sync + Clone,
    Evm: EvmFactory<Spec = BaseSpecId, BlockEnv = BlockEnv> + Send + Sync + Clone + 'static,
    <Evm as EvmFactory>::Tx:
        FromTxWithEncoded<BaseTxEnvelope> + FromRecoveredTx<BaseTxEnvelope> + BaseTxEnv,
{
    type Error = base_proof_executor::ExecutorError;

    fn is_deposit_only_retryable(error: &Self::Error) -> bool {
        error.is_deposit_only_retryable()
    }

    /// Waits for the executor to be ready.
    async fn wait_until_ready(&mut self) {
        /* no-op for the stateless executor */
        /* This is used when an engine api is used instead of a stateless block executor */
    }

    /// Updates the safe header.
    ///
    /// If the current builder built `header`, it is kept, so the next block reads the trie nodes
    /// earlier blocks opened or wrote from memory instead of adding them to the witness again.
    /// Otherwise a new builder is created on `header`.
    fn update_safe_head(&mut self, header: Sealed<Header>) {
        if self
            .inner
            .as_ref()
            .is_some_and(|inner| inner.parent_block_header().hash() == header.hash())
        {
            return;
        }
        self.inner = Some(StatelessL2Builder::new(
            self.rollup_config,
            self.evm_factory.clone(),
            self.trie_provider.clone(),
            self.trie_hinter.clone(),
            header,
        ));
    }

    /// Execute the given payload attributes.
    ///
    /// Drops the builder on error so the next [`Executor::update_safe_head`] starts fresh.
    async fn execute_payload(
        &mut self,
        attributes: BasePayloadAttributes,
    ) -> Result<BlockBuildingOutcome, Self::Error> {
        let inner =
            self.inner.as_mut().ok_or(base_proof_executor::ExecutorError::MissingExecutor)?;
        let outcome = inner.build_block(attributes);
        if outcome.is_err() {
            self.inner = None;
        }
        outcome
    }

    /// Computes the output root.
    fn compute_output_root(&mut self) -> Result<B256, Self::Error> {
        self.inner.as_mut().map_or_else(
            || Err(base_proof_executor::ExecutorError::MissingExecutor),
            |e| e.compute_output_root(),
        )
    }
}

#[cfg(test)]
mod tests {
    use alloc::{
        collections::BTreeMap,
        string::{String, ToString},
        sync::Arc,
        vec,
        vec::Vec,
    };
    use core::{
        convert::Infallible,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use alloy_consensus::Sealable;
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, Bytes, TxKind, U256, keccak256};
    use alloy_rlp::Decodable;
    use alloy_trie::{EMPTY_ROOT_HASH, HashBuilder, Nibbles, TrieAccount, proof::ProofRetainer};
    use base_common_consensus::{Predeploys, TxDeposit};
    use base_common_evm::BaseEvmFactory;
    use base_proof_executor::ExecutorError;
    use base_proof_mpt::{NoopTrieHinter, TrieNode, TrieProvider};
    use spin::Mutex;

    use super::*;

    /// Serves a single message-passer leaf and counts trie node fetches. Hand-rolled because
    /// `BaseExecutor` requires `Clone` on the provider and shares the counter across builders.
    #[derive(Debug, Clone, Default)]
    struct CountingProvider {
        fetches: Arc<AtomicUsize>,
    }

    impl TrieProvider for CountingProvider {
        type Error = Infallible;

        fn trie_node_by_hash(&self, _key: B256) -> Result<TrieNode, Self::Error> {
            self.fetches.fetch_add(1, Ordering::Relaxed);
            Ok(TrieNode::new_leaf(
                Nibbles::unpack(keccak256(Predeploys::L2_TO_L1_MESSAGE_PASSER)),
                alloy_rlp::encode(TrieAccount::default()).into(),
            ))
        }
    }

    impl TrieDBProvider for CountingProvider {
        fn bytecode_by_hash(&self, _code_hash: B256) -> Result<Bytes, Self::Error> {
            Ok(Bytes::default())
        }

        fn header_by_hash(&self, _hash: B256) -> Result<Header, Self::Error> {
            Ok(Header::default())
        }
    }

    type TestExecutor<'a> = BaseExecutor<'a, CountingProvider, NoopTrieHinter, BaseEvmFactory>;

    fn header(number: u64) -> Sealed<Header> {
        Header { number, state_root: B256::repeat_byte(1), ..Default::default() }.seal_slow()
    }

    #[test]
    fn test_update_safe_head_keeps_builder_for_its_parent_header() {
        let config = RollupConfig::default();
        let provider = CountingProvider::default();
        let fetches = Arc::clone(&provider.fetches);
        let mut executor =
            TestExecutor::new(&config, provider, NoopTrieHinter, BaseEvmFactory::default(), None);

        executor.update_safe_head(header(0));
        executor.compute_output_root().unwrap();
        assert_eq!(fetches.load(Ordering::Relaxed), 1);

        // Same header keeps the builder and reuses the opened root without fetching again.
        executor.update_safe_head(header(0));
        executor.compute_output_root().unwrap();
        assert_eq!(fetches.load(Ordering::Relaxed), 1);

        // Different header replaces the builder, so reading the root fetches again.
        executor.update_safe_head(header(1));
        executor.compute_output_root().unwrap();
        assert_eq!(fetches.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn test_failed_build_drops_builder() {
        let config = RollupConfig::default();
        let provider = CountingProvider::default();
        let fetches = Arc::clone(&provider.fetches);
        let mut executor =
            TestExecutor::new(&config, provider, NoopTrieHinter, BaseEvmFactory::default(), None);
        executor.update_safe_head(header(0));
        executor.compute_output_root().unwrap();
        assert_eq!(fetches.load(Ordering::Relaxed), 1);

        let result = executor.execute_payload(BasePayloadAttributes::default()).await;
        assert!(matches!(result, Err(ExecutorError::MissingGasLimit)), "{result:?}");
        assert!(matches!(executor.compute_output_root(), Err(ExecutorError::MissingExecutor)));

        // Re-seeding on the same header constructs a fresh builder and fetches again.
        executor.update_safe_head(header(0));
        executor.compute_output_root().unwrap();
        assert_eq!(fetches.load(Ordering::Relaxed), 2);
    }

    /// Serves pre-state trie nodes and bytecode while optionally recording every fetched trie node
    /// into a shared witness map. Hand-rolled because `BaseExecutor` requires `Clone` and the
    /// host capture run needs to record dynamically requested node preimages for guest replay.
    #[derive(Debug, Clone)]
    struct MapTrieProvider {
        nodes: BTreeMap<B256, Bytes>,
        code: BTreeMap<B256, Bytes>,
        captured: Option<Arc<Mutex<BTreeMap<B256, Bytes>>>>,
    }

    impl TrieProvider for MapTrieProvider {
        type Error = String;

        fn trie_node_by_hash(&self, key: B256) -> Result<TrieNode, Self::Error> {
            let rlp = self
                .nodes
                .get(&key)
                .ok_or_else(|| alloc::format!("missing trie preimage {key}"))?;
            if let Some(captured) = &self.captured {
                captured.lock().insert(key, rlp.clone());
            }
            TrieNode::decode(&mut rlp.as_ref()).map_err(|e| e.to_string())
        }
    }

    impl TrieDBProvider for MapTrieProvider {
        fn bytecode_by_hash(&self, code_hash: B256) -> Result<Bytes, Self::Error> {
            self.code
                .get(&code_hash)
                .cloned()
                .ok_or_else(|| alloc::format!("missing bytecode {code_hash}"))
        }

        fn header_by_hash(&self, hash: B256) -> Result<Header, Self::Error> {
            Err(alloc::format!("unexpected header fetch {hash}"))
        }
    }

    /// Builds an MPT from `(hashed_key, rlp_value)` entries, inserting every node preimage into
    /// `nodes` and returning the trie root.
    fn insert_mpt(entries: &BTreeMap<B256, Vec<u8>>, nodes: &mut BTreeMap<B256, Bytes>) -> B256 {
        let targets = entries.keys().map(Nibbles::unpack).collect();
        let mut hb = HashBuilder::default().with_proof_retainer(ProofRetainer::new(targets));
        for (key, value) in entries {
            hb.add_leaf(Nibbles::unpack(key), value);
        }
        let root = hb.root();
        for rlp in hb.take_proof_nodes().into_inner().into_values() {
            nodes.insert(keccak256(&rlp), rlp);
        }
        root
    }

    /// Encodes a deposit tx calling `contract` with `(slot, value)` calldata.
    fn sstore_deposit(source_id: u8, contract: Address, slot: u64, value: u64) -> Bytes {
        let mut input = Vec::with_capacity(64);
        input.extend_from_slice(&U256::from(slot).to_be_bytes::<32>());
        input.extend_from_slice(&U256::from(value).to_be_bytes::<32>());
        let tx = BaseTxEnvelope::Deposit(
            TxDeposit {
                source_hash: B256::repeat_byte(source_id),
                from: Address::repeat_byte(0x11),
                to: TxKind::Call(contract),
                mint: 0,
                value: U256::ZERO,
                gas_limit: 200_000,
                is_system_transaction: false,
                input: input.into(),
            }
            .seal_slow(),
        );
        tx.encoded_2718().into()
    }

    fn payload_attrs(timestamp: u64, txs: Vec<Bytes>) -> BasePayloadAttributes {
        let mut attrs = BasePayloadAttributes::default();
        attrs.payload_attributes.timestamp = timestamp;
        attrs.payload_attributes.parent_beacon_block_root = Some(B256::ZERO);
        attrs.gas_limit = Some(30_000_000);
        attrs.eip_1559_params = Some(Default::default());
        attrs.transactions = Some(txs);
        attrs
    }

    #[tokio::test]
    async fn test_multi_block_host_capture_and_guest_replay() {
        let mut config = RollupConfig::default();
        config.upgrades.isthmus_time = Some(1);

        // `PUSH1 0x20 CALLDATALOAD PUSH1 0x00 CALLDATALOAD SSTORE STOP`
        let bytecode = Bytes::from_static(&[0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00]);
        let code_hash = keccak256(&bytecode);
        let contract = Address::repeat_byte(0x42);
        let sibling = Address::repeat_byte(0x99);

        let mut initial_nodes = BTreeMap::new();

        // Pre-seed contract storage with three slots so the storage trie has a branch node.
        let mut contract_slots = BTreeMap::new();
        for (slot, val) in [(1u64, 10u64), (2, 20), (3, 30)] {
            contract_slots.insert(
                keccak256(U256::from(slot).to_be_bytes::<32>()),
                alloy_rlp::encode(U256::from(val)),
            );
        }
        let contract_storage_root = insert_mpt(&contract_slots, &mut initial_nodes);

        // Pre-seed message passer storage so Isthmus withdrawals_root and compute_output_root
        // traverse a real storage root.
        let mut mp_slots = BTreeMap::new();
        mp_slots.insert(
            keccak256(U256::from(1u64).to_be_bytes::<32>()),
            alloy_rlp::encode(U256::from(1u64)),
        );
        let mp_storage_root = insert_mpt(&mp_slots, &mut initial_nodes);

        let mut accounts = BTreeMap::new();
        accounts.insert(
            keccak256(Predeploys::L2_TO_L1_MESSAGE_PASSER),
            alloy_rlp::encode(TrieAccount { storage_root: mp_storage_root, ..Default::default() }),
        );
        accounts.insert(
            keccak256(contract),
            alloy_rlp::encode(TrieAccount {
                storage_root: contract_storage_root,
                code_hash,
                ..Default::default()
            }),
        );
        accounts.insert(
            keccak256(sibling),
            alloy_rlp::encode(TrieAccount { balance: U256::from(100u64), ..Default::default() }),
        );
        let initial_state_root = insert_mpt(&accounts, &mut initial_nodes);

        let parent = Header {
            number: 0,
            state_root: initial_state_root,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1),
            ..Default::default()
        }
        .seal_slow();

        let code = BTreeMap::from([(code_hash, bytecode)]);
        let captured = Arc::new(Mutex::new(BTreeMap::new()));
        let host_provider = MapTrieProvider {
            nodes: initial_nodes,
            code: code.clone(),
            captured: Some(Arc::clone(&captured)),
        };

        // Three consecutive state-mutating blocks: block 1 updates slot 1, block 2 updates slot 1
        // again and creates slot 4, block 3 updates slot 4 and mints to the sibling account.
        let mint_sibling = BaseTxEnvelope::Deposit(
            TxDeposit {
                source_hash: B256::repeat_byte(5),
                from: Address::repeat_byte(0x11),
                to: TxKind::Call(sibling),
                mint: 50,
                value: U256::ZERO,
                gas_limit: 21_000,
                is_system_transaction: false,
                input: Bytes::new(),
            }
            .seal_slow(),
        )
        .encoded_2718()
        .into();

        let block_attrs = [
            payload_attrs(1, vec![sstore_deposit(1, contract, 1, 100)]),
            payload_attrs(
                3,
                vec![sstore_deposit(2, contract, 1, 200), sstore_deposit(3, contract, 4, 400)],
            ),
            payload_attrs(5, vec![sstore_deposit(4, contract, 4, 401), mint_sibling]),
        ];

        // Host pass: executes all three blocks while capturing only the preimages it fetches.
        let mut host = BaseExecutor::new(
            &config,
            host_provider,
            NoopTrieHinter,
            BaseEvmFactory::default(),
            None,
        );
        host.update_safe_head(parent.clone());
        let mut host_results = Vec::with_capacity(block_attrs.len());
        for attrs in &block_attrs {
            let outcome = host.execute_payload(attrs.clone()).await.unwrap();
            let output_root = host.compute_output_root().unwrap();
            assert_ne!(outcome.header.state_root, EMPTY_ROOT_HASH);
            host.update_safe_head(outcome.header.clone());
            host_results.push((outcome.header, output_root));
        }

        // The captured witness must omit post-state roots produced by blocks 1 and 2.
        let witness_nodes = captured.lock().clone();
        assert!(!witness_nodes.contains_key(&host_results[0].0.state_root));
        assert!(!witness_nodes.contains_key(&host_results[1].0.state_root));

        // Guest pass: isolated executor backed solely by the captured witness replays all 3 blocks
        // and produces bit-identical headers and output roots.
        let guest_provider =
            MapTrieProvider { nodes: witness_nodes.clone(), code: code.clone(), captured: None };
        let mut guest = BaseExecutor::new(
            &config,
            guest_provider,
            NoopTrieHinter,
            BaseEvmFactory::default(),
            None,
        );
        guest.update_safe_head(parent);
        for (attrs, (expected_header, expected_output_root)) in
            block_attrs.iter().zip(&host_results)
        {
            let outcome = guest.execute_payload(attrs.clone()).await.unwrap();
            let output_root = guest.compute_output_root().unwrap();
            assert_eq!(outcome.header.hash(), expected_header.hash());
            assert_eq!(outcome.header.state_root, expected_header.state_root);
            assert_eq!(output_root, *expected_output_root);
            guest.update_safe_head(outcome.header);
        }

        // Negative control: starting block 2 with a fresh builder against the same witness fails
        // because block 1's post-state root is not in the witness.
        let fresh_provider = MapTrieProvider { nodes: witness_nodes, code, captured: None };
        let mut fresh = BaseExecutor::new(
            &config,
            fresh_provider,
            NoopTrieHinter,
            BaseEvmFactory::default(),
            None,
        );
        fresh.update_safe_head(host_results[0].0.clone());
        assert!(fresh.execute_payload(block_attrs[1].clone()).await.is_err());
    }
}
