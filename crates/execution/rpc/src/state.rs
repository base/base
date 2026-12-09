//! State provider factory for Base Proofs `ExEx`.

use alloy_eips::BlockId;
use alloy_primitives::{B256, BlockNumber};
use base_execution_trie::{
    BaseProofsStorage, BaseProofsStore, provider::BaseProofsStateProviderRef,
};
use jsonrpsee_types::error::ErrorObject;
use reth_provider::{BlockIdReader, BlockNumReader, ProviderError, ProviderResult, StateProvider};
use reth_rpc_api::eth::helpers::FullEthApi;
use reth_rpc_eth_types::EthApiError;

/// Creates a factory for state providers using external proofs storage.
#[derive(Debug)]
pub struct BaseStateProviderFactory<Eth, P> {
    eth_api: Eth,
    preimage_store: BaseProofsStorage<P>,
}

impl<Eth, P> BaseStateProviderFactory<Eth, P> {
    /// Creates a new state provider factory.
    pub const fn new(eth_api: Eth, preimage_store: BaseProofsStorage<P>) -> Self {
        Self { eth_api, preimage_store }
    }

    /// Whether the proofs store's latest block is on `provider`'s canonical chain.
    ///
    /// After a reorg the store keeps the abandoned branch until the proofs `ExEx` rewrites it, and
    /// its reads for any block above the fork point would come from that branch. A reorg to a
    /// lower head leaves the abandoned blocks' hashes in the database until they are unwound, so
    /// the store's latest block must also not be above the canonical head.
    pub fn is_store_head_canonical(
        provider: &impl BlockNumReader,
        number: BlockNumber,
        hash: B256,
    ) -> ProviderResult<bool> {
        Ok(number <= provider.best_block_number()? && provider.block_hash(number)? == Some(hash))
    }

    /// Whether `block_id`, resolved to `number`, names the canonical block at that height.
    ///
    /// [`BlockIdReader::block_number_for_id`] resolves a hash to its number even when the block is
    /// not canonical (a reorged block still in memory or in the header index), and the proofs
    /// store serves state by number, so a hash must be checked against the canonical chain.
    pub fn is_block_id_canonical(
        provider: &impl BlockNumReader,
        block_id: BlockId,
        number: BlockNumber,
    ) -> ProviderResult<bool> {
        match block_id {
            BlockId::Hash(hash) => Ok(provider.block_hash(number)? == Some(hash.block_hash)),
            BlockId::Number(_) => Ok(true),
        }
    }
}

impl<'a, Eth, P> BaseStateProviderFactory<Eth, P>
where
    Eth: FullEthApi + Send + Sync + 'static,
    ErrorObject<'static>: From<Eth::Error>,
    P: BaseProofsStore + Clone + 'a,
{
    /// Creates a state provider for the given block id.
    pub async fn state_provider(
        &'a self,
        block_id: Option<BlockId>,
    ) -> ProviderResult<Box<dyn StateProvider + 'a>> {
        let block_id = block_id.unwrap_or_default();
        let block_number = self
            .eth_api
            .provider()
            .block_number_for_id(block_id)?
            .ok_or(EthApiError::HeaderNotFound(block_id))
            .map_err(ProviderError::other)?;

        let historical_provider =
            self.eth_api.state_at_block_id(block_id).await.map_err(ProviderError::other)?;

        // Checked after the state lookup so a reorg between the two calls is also caught.
        if !Self::is_block_id_canonical(self.eth_api.provider(), block_id, block_number)? {
            return Err(ProviderError::StateForNumberNotFound(block_number));
        }

        // Validate the window and store head against the snapshot used for subsequent reads.
        let tx = self.preimage_store.ro_tx().map_err(|e| ProviderError::Database(e.into()))?;

        let (Some((latest_block_number, latest_block_hash)), Some((earliest_block_number, _))) = (
            self.preimage_store
                .get_latest_block_number_with_tx(&tx)
                .map_err(|e| ProviderError::Database(e.into()))?,
            self.preimage_store
                .get_earliest_block_number_with_tx(&tx)
                .map_err(|e| ProviderError::Database(e.into()))?,
        ) else {
            // if no earliest block, db is empty, return error
            return Err(ProviderError::StateForNumberNotFound(block_number));
        };

        if block_number < earliest_block_number || block_number > latest_block_number {
            return Err(ProviderError::StateForNumberNotFound(block_number));
        }

        // Serve nothing from a reorged branch until the store is canonical again.
        if !Self::is_store_head_canonical(
            self.eth_api.provider(),
            latest_block_number,
            latest_block_hash,
        )? {
            return Err(ProviderError::StateForNumberNotFound(block_number));
        }

        let external_overlay_provider = BaseProofsStateProviderRef::new_with_tx(
            historical_provider,
            &self.preimage_store,
            block_number,
            tx,
        );

        Ok(Box::new(external_overlay_provider))
    }
}

#[cfg(test)]
mod tests {
    //! The canonical-head check runs against a hand-rolled chain view: reth's `MockEthProvider`
    //! takes its best block from its highest header, so it cannot hold a stale hash above the
    //! canonical head, which is the state a reorg to a lower head leaves behind.

    use std::collections::HashMap;

    use reth_chainspec::ChainInfo;
    use reth_provider::BlockHashReader;

    use super::*;

    /// Canonical head number plus the hash the database returns for each block number.
    struct Chain {
        best: BlockNumber,
        hashes: HashMap<BlockNumber, B256>,
    }

    impl BlockHashReader for Chain {
        fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
            Ok(self.hashes.get(&number).copied())
        }

        fn canonical_hashes_range(
            &self,
            start: BlockNumber,
            end: BlockNumber,
        ) -> ProviderResult<Vec<B256>> {
            Ok((start..end).filter_map(|n| self.hashes.get(&n).copied()).collect())
        }
    }

    impl BlockNumReader for Chain {
        fn chain_info(&self) -> ProviderResult<ChainInfo> {
            Ok(ChainInfo { best_hash: self.hashes[&self.best], best_number: self.best })
        }

        fn best_block_number(&self) -> ProviderResult<BlockNumber> {
            Ok(self.best)
        }

        fn last_block_number(&self) -> ProviderResult<BlockNumber> {
            Ok(self.best)
        }

        fn block_number(&self, hash: B256) -> ProviderResult<Option<BlockNumber>> {
            Ok(self.hashes.iter().find_map(|(n, h)| (*h == hash).then_some(*n)))
        }
    }

    fn is_canonical(chain: &Chain, number: BlockNumber, hash: B256) -> bool {
        BaseStateProviderFactory::<(), ()>::is_store_head_canonical(chain, number, hash).unwrap()
    }

    #[test]
    fn store_head_on_the_canonical_chain_is_served() {
        let chain = Chain {
            best: 11,
            hashes: HashMap::from([(10, B256::with_last_byte(10)), (11, B256::with_last_byte(11))]),
        };
        assert!(is_canonical(&chain, 10, B256::with_last_byte(10)));
        assert!(is_canonical(&chain, 11, B256::with_last_byte(11)));
    }

    #[test]
    fn store_head_replaced_at_the_same_height_is_refused() {
        let chain = Chain { best: 10, hashes: HashMap::from([(10, B256::with_last_byte(0xb))]) };
        assert!(!is_canonical(&chain, 10, B256::with_last_byte(0xa)));
    }

    #[test]
    fn store_head_above_a_lower_canonical_head_is_refused() {
        // The reorg dropped block 10, but its hash is still in the database until it is unwound.
        let chain = Chain {
            best: 9,
            hashes: HashMap::from([(9, B256::with_last_byte(9)), (10, B256::with_last_byte(10))]),
        };
        assert!(!is_canonical(&chain, 10, B256::with_last_byte(10)));
    }

    fn is_block_id_canonical(chain: &Chain, block_id: BlockId, number: BlockNumber) -> bool {
        BaseStateProviderFactory::<(), ()>::is_block_id_canonical(chain, block_id, number).unwrap()
    }

    #[test]
    fn block_hash_off_the_canonical_chain_is_refused() {
        let canonical = B256::with_last_byte(0x1a);
        let side = B256::with_last_byte(0x1b);
        let chain = Chain { best: 1, hashes: HashMap::from([(1, canonical)]) };
        assert!(is_block_id_canonical(&chain, canonical.into(), 1));
        assert!(is_block_id_canonical(&chain, 1u64.into(), 1));
        assert!(!is_block_id_canonical(&chain, side.into(), 1));
        assert!(!is_block_id_canonical(&chain, BlockId::hash_canonical(side), 1));
    }

    mod state_provider {
        //! `state_provider` end to end, over reth's `MockEthProvider` and an MDBX proofs store.

        use std::sync::Arc;

        use alloy_consensus::Header;
        use alloy_eips::{NumHash, eip1898::BlockWithParent};
        use alloy_primitives::{Address, U256, keccak256};
        use base_common_consensus::BasePrimitives;
        use base_common_rpc_types::BaseRpcTypes;
        use base_execution_chainspec::BaseChainSpec;
        use base_execution_evm::BaseEvmConfig;
        use base_execution_trie::{BlockStateDiff, MdbxProofsStorage};
        use base_execution_txpool::BasePooledTransaction;
        use reth_network_api::noop::NoopNetwork;
        use reth_primitives_traits::Account;
        use reth_provider::{AccountReader, test_utils::MockEthProvider};
        use reth_rpc::EthApi;
        use reth_rpc_convert::RpcConverter;
        use reth_rpc_eth_api::node::RpcNodeCoreAdapter;
        use reth_transaction_pool::noop::NoopTransactionPool;
        use reth_trie_common::HashedPostState;
        use tempfile::TempDir;

        use super::*;
        use crate::{
            BaseEthApi, BaseTimeCache,
            eth::{receipt::BaseReceiptConverter, transaction::BaseTxInfoMapper},
        };

        type TestProvider = MockEthProvider<BasePrimitives, BaseChainSpec>;
        type TestEvmConfig = BaseEvmConfig<BaseChainSpec>;
        type TestNode = RpcNodeCoreAdapter<
            TestProvider,
            NoopTransactionPool<BasePooledTransaction>,
            NoopNetwork,
            TestEvmConfig,
        >;
        type TestRpcConvert = RpcConverter<
            BaseRpcTypes,
            TestEvmConfig,
            BaseReceiptConverter<TestProvider>,
            (),
            BaseTxInfoMapper<TestProvider>,
        >;
        type TestEthApi = BaseEthApi<TestNode, TestRpcConvert>;

        const ACCOUNT: Address = Address::with_last_byte(0xaa);
        const BALANCE: u64 = 1_000;

        fn header(number: BlockNumber) -> Header {
            Header { number, ..Default::default() }
        }

        fn eth_api(provider: TestProvider) -> TestEthApi {
            let chain_spec = Arc::new(BaseChainSpec::mainnet());
            let evm_config = BaseEvmConfig::base(chain_spec);
            let base_time = BaseTimeCache::default();
            let rpc_converter =
                RpcConverter::new(BaseReceiptConverter::new(provider.clone(), base_time.clone()))
                    .with_mapper(BaseTxInfoMapper::new(provider.clone(), base_time.clone()));
            let eth_api = EthApi::builder(
                provider,
                NoopTransactionPool::new(),
                NoopNetwork::default(),
                evm_config,
            )
            .with_rpc_converter(rpc_converter)
            .build_inner();
            BaseEthApi::new(eth_api, None, U256::ZERO, base_time)
        }

        /// The proofs store holds blocks `0..=3` of the canonical chain, with `ACCOUNT` funded
        /// at block 1.
        fn proofs_store(
            dir: &TempDir,
            hashes: [B256; 4],
        ) -> BaseProofsStorage<Arc<MdbxProofsStorage>> {
            let store = MdbxProofsStorage::new(dir.path()).unwrap();
            store.set_earliest_block_number(0, hashes[0]).unwrap();
            let mut parent = hashes[0];
            for (number, hash) in hashes.into_iter().enumerate().skip(1) {
                let mut post_state = HashedPostState::default();
                if number == 1 {
                    let account = Account { balance: U256::from(BALANCE), ..Default::default() };
                    post_state.accounts.insert(keccak256(ACCOUNT), Some(account));
                }
                let diff = BlockStateDiff {
                    sorted_post_state: post_state.into_sorted(),
                    ..Default::default()
                };
                let block = BlockWithParent::new(parent, NumHash::new(number as u64, hash));
                store.store_trie_updates(block, diff).unwrap();
                parent = hash;
            }
            Arc::new(store).into()
        }

        #[tokio::test]
        async fn non_canonical_block_hash_is_refused() {
            let provider =
                MockEthProvider::<BasePrimitives>::new().with_chain_spec(BaseChainSpec::mainnet());
            let fork_a_1 = B256::repeat_byte(0x1a);
            let fork_b_1 = B256::repeat_byte(0x1b);
            let (genesis, block_2, head) =
                (B256::repeat_byte(0x0a), B256::repeat_byte(0x2a), B256::repeat_byte(0x3a));
            provider.extend_headers([
                (genesis, header(0)),
                (fork_a_1, header(1)),
                (fork_b_1, header(1)),
                (block_2, header(2)),
                (head, header(3)),
            ]);
            // The mock reports whichever block 1 its hash map yields first as canonical, and
            // still resolves the other one's hash to number 1, as reth does for a reorged block.
            let canonical_1 = provider.block_hash(1).unwrap().unwrap();
            let side_1 = if canonical_1 == fork_a_1 { fork_b_1 } else { fork_a_1 };
            assert_eq!(provider.block_number(side_1).unwrap(), Some(1));

            let dir = TempDir::new().unwrap();
            let store = proofs_store(&dir, [genesis, canonical_1, block_2, head]);
            let factory = BaseStateProviderFactory::new(eth_api(provider), store);

            for block_id in [BlockId::from(canonical_1), BlockId::from(1u64)] {
                let state = factory.state_provider(Some(block_id)).await.unwrap();
                let account = state.basic_account(&ACCOUNT).unwrap().unwrap();
                assert_eq!(account.balance, U256::from(BALANCE), "{block_id}");
            }

            for block_id in [BlockId::from(side_1), BlockId::hash_canonical(side_1)] {
                let err = factory.state_provider(Some(block_id)).await.err();
                assert!(
                    matches!(err, Some(ProviderError::StateForNumberNotFound(1))),
                    "{block_id}: {err:?}"
                );
            }
        }
    }
}
