use alloc::sync::Arc;
use core::marker::PhantomData;

use alloy_consensus::Header;
use alloy_primitives::{Address, B256, Bytes};
use base_common_chains::Upgrades;
use base_common_consensus::{
    BasePrimitives, BaseReceipt, BaseTransactionSigned, EIP1559ParamError,
};
use base_common_evm::BaseEvmFactory;
use base_common_evm2::BaseBlockExecutionCtx;
#[cfg(feature = "std")]
use base_common_rpc_types_engine::ExecutionData;
use base_execution_chainspec::BaseChainSpec;
use reth_chainspec::EthChainSpec;
use reth_evm::ConfigureEvm;
#[cfg(feature = "std")]
use reth_evm::{ConfigureEngineEvm, EvmEnvFor, ExecutableTxIterator, ExecutionCtxFor};
use reth_primitives_traits::{NodePrimitives, SealedBlock, SealedHeader};
#[cfg(feature = "std")]
use reth_primitives_traits::{SignedTransaction, TxTy, WithEncoded};
#[cfg(feature = "std")]
use reth_storage_errors::any::AnyError;

use crate::{
    BaseBlockAssembler, BaseBlockExecutorFactory, BaseEvmEnv, BaseEvmEnvBuilder,
    BaseReceiptBuilder, BaseRethReceiptBuilder,
};

/// Context relevant for execution of a next Base block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseNextBlockEnvAttributes {
    /// The timestamp of the next block.
    pub timestamp: u64,
    /// The suggested fee recipient for the next block.
    pub suggested_fee_recipient: Address,
    /// The randomness value for the next block.
    pub prev_randao: B256,
    /// Block gas limit.
    pub gas_limit: u64,
    /// The parent beacon block root.
    pub parent_beacon_block_root: Option<B256>,
    /// Encoded EIP-1559 parameters to include into block's `extra_data` field.
    pub extra_data: Bytes,
}

#[cfg(feature = "rpc")]
impl<H: alloy_consensus::BlockHeader> reth_rpc_eth_api::helpers::pending_block::BuildPendingEnv<H>
    for BaseNextBlockEnvAttributes
{
    fn build_pending_env(
        parent: &SealedHeader<H>,
        block_overrides: Option<&alloy_rpc_types_eth::BlockOverrides>,
    ) -> Self {
        Self {
            timestamp: block_overrides
                .and_then(|overrides| overrides.time)
                .unwrap_or_else(|| parent.timestamp().saturating_add(12)),
            suggested_fee_recipient: parent.beneficiary(),
            prev_randao: B256::random(),
            gas_limit: parent.gas_limit(),
            parent_beacon_block_root: parent.parent_beacon_block_root(),
            extra_data: parent.extra_data().clone(),
        }
    }
}

/// Base EVM configuration.
#[derive(Debug)]
pub struct BaseEvmConfig<
    ChainSpec = BaseChainSpec,
    N: NodePrimitives = BasePrimitives,
    R = BaseRethReceiptBuilder,
    EvmFactory = BaseEvmFactory,
> {
    /// Inner [`BaseBlockExecutorFactory`].
    pub executor_factory: BaseBlockExecutorFactory<R, Arc<ChainSpec>, EvmFactory>,
    /// Base block assembler.
    pub block_assembler: BaseBlockAssembler<ChainSpec>,
    #[doc(hidden)]
    pub _pd: PhantomData<N>,
}

/// Helper type with backwards compatible methods to obtain executor providers.
pub type BaseExecutorProvider = BaseEvmConfig;

impl<ChainSpec, N: NodePrimitives, R: Clone, EvmFactory: Clone> Clone
    for BaseEvmConfig<ChainSpec, N, R, EvmFactory>
{
    fn clone(&self) -> Self {
        Self {
            executor_factory: self.executor_factory.clone(),
            block_assembler: self.block_assembler.clone(),
            _pd: self._pd,
        }
    }
}

impl<ChainSpec: Upgrades> BaseEvmConfig<ChainSpec> {
    /// Creates a new [`BaseEvmConfig`] with the given chain spec for Base chains.
    pub fn base(chain_spec: Arc<ChainSpec>) -> Self {
        Self::new(chain_spec, BaseRethReceiptBuilder)
    }
}

impl<ChainSpec: Upgrades, N: NodePrimitives, R> BaseEvmConfig<ChainSpec, N, R> {
    /// Creates a new [`BaseEvmConfig`] with the given chain spec.
    pub fn new(chain_spec: Arc<ChainSpec>, receipt_builder: R) -> Self {
        let activation_admin_address = chain_spec.as_ref().activation_admin_address();
        Self {
            block_assembler: BaseBlockAssembler::new(Arc::clone(&chain_spec)),
            executor_factory: BaseBlockExecutorFactory::new(
                receipt_builder,
                chain_spec,
                BaseEvmFactory::new(activation_admin_address),
            ),
            _pd: PhantomData,
        }
    }
}

impl<ChainSpec, N, R, EvmFactory> BaseEvmConfig<ChainSpec, N, R, EvmFactory>
where
    ChainSpec: Upgrades,
    N: NodePrimitives,
{
    /// Returns the chain spec associated with this configuration.
    pub const fn chain_spec(&self) -> &Arc<ChainSpec> {
        self.executor_factory.spec()
    }
}

impl<ChainSpec, N, R> ConfigureEvm for BaseEvmConfig<ChainSpec, N, R>
where
    ChainSpec: EthChainSpec<Header = Header> + Upgrades,
    N: NodePrimitives<
            Receipt = BaseReceipt,
            SignedTx = BaseTransactionSigned,
            BlockHeader = Header,
            BlockBody = alloy_consensus::BlockBody<BaseTransactionSigned>,
            Block = alloy_consensus::Block<BaseTransactionSigned>,
        >,
    R: BaseReceiptBuilder + Clone + 'static,
    Self: Send + Sync + Unpin + Clone + 'static,
{
    type Primitives = N;
    type Error = EIP1559ParamError;
    type NextBlockEnvCtx = BaseNextBlockEnvAttributes;
    type BlockExecutorFactory = BaseBlockExecutorFactory<R, Arc<ChainSpec>>;
    type BlockAssembler = BaseBlockAssembler<ChainSpec>;

    fn block_executor_factory(&self) -> &Self::BlockExecutorFactory {
        &self.executor_factory
    }

    fn block_assembler(&self) -> &Self::BlockAssembler {
        &self.block_assembler
    }

    fn evm_env(&self, header: &Header) -> Result<BaseEvmEnv, Self::Error> {
        Ok(BaseEvmEnvBuilder::evm_env(header, self.chain_spec()))
    }

    fn next_evm_env(
        &self,
        parent: &Header,
        attributes: &Self::NextBlockEnvCtx,
    ) -> Result<BaseEvmEnv, Self::Error> {
        let base_fee =
            self.chain_spec().next_block_base_fee(parent, attributes.timestamp).unwrap_or_default();

        Ok(BaseEvmEnvBuilder::next_evm_env(parent, attributes, base_fee, self.chain_spec()))
    }

    fn context_for_block<'a>(
        &self,
        block: &'a SealedBlock<N::Block>,
    ) -> Result<BaseBlockExecutionCtx, Self::Error>
    where
        Self: 'a,
    {
        Ok(BaseBlockExecutionCtx {
            parent_hash: block.header().parent_hash,
            parent_beacon_block_root: block.header().parent_beacon_block_root,
            extra_data: block.header().extra_data.clone(),
        })
    }

    fn context_for_next_block(
        &self,
        parent: &SealedHeader<N::BlockHeader>,
        attributes: Self::NextBlockEnvCtx,
    ) -> Result<BaseBlockExecutionCtx, Self::Error> {
        Ok(BaseBlockExecutionCtx {
            parent_hash: parent.hash(),
            parent_beacon_block_root: attributes.parent_beacon_block_root,
            extra_data: attributes.extra_data,
        })
    }
}

#[cfg(feature = "std")]
impl<ChainSpec, N, R> ConfigureEngineEvm<ExecutionData> for BaseEvmConfig<ChainSpec, N, R>
where
    ChainSpec: EthChainSpec<Header = Header> + Upgrades,
    N: NodePrimitives<
            Receipt = BaseReceipt,
            SignedTx = BaseTransactionSigned,
            BlockHeader = Header,
            BlockBody = alloy_consensus::BlockBody<BaseTransactionSigned>,
            Block = alloy_consensus::Block<BaseTransactionSigned>,
        >,
    R: BaseReceiptBuilder + Clone + 'static,
    Self: Send + Sync + Unpin + Clone + 'static,
{
    fn evm_env_for_payload(&self, payload: &ExecutionData) -> Result<EvmEnvFor<Self>, Self::Error> {
        Ok(BaseEvmEnvBuilder::payload_evm_env(payload, self.chain_spec()))
    }

    fn context_for_payload<'a>(
        &self,
        payload: &'a ExecutionData,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        Ok(BaseBlockExecutionCtx {
            parent_hash: payload.parent_hash(),
            parent_beacon_block_root: payload.sidecar.parent_beacon_block_root(),
            extra_data: payload.payload.as_v1().extra_data.clone(),
        })
    }

    fn tx_iterator_for_payload(
        &self,
        payload: &ExecutionData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error> {
        let transactions = payload.payload.transactions().clone();
        let convert = |encoded: Bytes| {
            let tx = base_common_consensus::decode_2718_canonical::<TxTy<Self::Primitives>>(
                encoded.as_ref(),
            )
            .map_err(AnyError::new)?;
            let signer = tx.try_recover().map_err(AnyError::new)?;
            Ok::<_, AnyError>(WithEncoded::new(encoded, tx.with_signer(signer)))
        };

        Ok((transactions, convert))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::Header;
    use alloy_eips::eip7825::MAX_TX_GAS_LIMIT_OSAKA;
    use alloy_genesis::Genesis;
    use alloy_primitives::U256;
    use base_common_evm::BaseSpecId;
    use base_common_genesis::BaseUpgrade;
    use base_execution_chainspec::{BaseChainSpec, BaseChainSpecBuilder};
    use evm2::{NoopInspector, evm::InMemoryDB};
    use reth_chainspec::ChainSpec;
    use reth_evm::ConfigureEvm;

    use super::BaseEvmConfig;
    use crate::BaseEvmEnv;

    fn test_evm_config() -> BaseEvmConfig {
        BaseEvmConfig::base(Arc::new(BaseChainSpec::mainnet()))
    }

    #[cfg(feature = "rpc")]
    #[test]
    fn pending_timestamp_override_selects_matching_fork_and_base_fee() {
        use alloy_rpc_types_eth::BlockOverrides;
        use reth_chainspec::{
            BaseFeeParams, BaseFeeParamsKind, EthereumHardfork, ForkCondition, Hardfork,
        };
        use reth_primitives_traits::SealedHeader;
        use reth_rpc_eth_api::helpers::pending_block::BuildPendingEnv;

        use super::BaseNextBlockEnvAttributes;

        let mut chain_spec = BaseChainSpecBuilder::default()
            .chain(0.into())
            .genesis(Genesis::default())
            .canyon_activated()
            .with_fork(BaseUpgrade::Azul, ForkCondition::Timestamp(10))
            .with_fork(EthereumHardfork::Osaka, ForkCondition::Timestamp(10))
            .build();
        chain_spec.inner.base_fee_params = BaseFeeParamsKind::Variable(
            vec![
                (EthereumHardfork::London.boxed(), BaseFeeParams::new(10, 2)),
                (BaseUpgrade::Azul.boxed(), BaseFeeParams::new(50, 2)),
            ]
            .into(),
        );
        let config = BaseEvmConfig::base(Arc::new(chain_spec));
        let parent = SealedHeader::seal_slow(Header {
            timestamp: 1,
            gas_limit: 20_000_000,
            base_fee_per_gas: Some(1_000),
            ..Default::default()
        });

        // An empty parent reduces the fee by 1/10 before Azul and 1/50 afterwards.
        for (time, timestamp, upgrade, base_fee) in [
            (Some(0), 0_u64, BaseUpgrade::Canyon, 900),
            (Some(1), 1, BaseUpgrade::Canyon, 900),
            (Some(9), 9, BaseUpgrade::Canyon, 900),
            (Some(10), 10, BaseUpgrade::Azul, 980),
            (Some(40), 40, BaseUpgrade::Azul, 980),
            (None, 13, BaseUpgrade::Azul, 980),
        ] {
            let overrides = BlockOverrides { time, ..Default::default() };
            let attributes =
                BaseNextBlockEnvAttributes::build_pending_env(&parent, Some(&overrides));
            let env = config.next_evm_env(&parent, &attributes).unwrap();
            assert_eq!(env.block.timestamp, U256::from(timestamp), "override {time:?}");
            assert_eq!(env.spec, BaseSpecId::new(upgrade), "override {time:?}");
            assert_eq!(env.block.basefee, U256::from(base_fee), "override {time:?}");
        }
    }

    #[test]
    fn test_evm_env_uses_azul_for_genesis_chain_spec() {
        let chain_spec = Arc::new(
            BaseChainSpecBuilder::default()
                .chain(0.into())
                .genesis(Genesis::default())
                .azul_activated()
                .build(),
        );
        let evm_config = BaseEvmConfig::base(chain_spec);
        let header = Header { timestamp: 0, ..Default::default() };
        let env = evm_config.evm_env(&header).unwrap();
        assert_eq!(env.spec, BaseSpecId::new(BaseUpgrade::Azul));
        assert_eq!(env.version.tx_gas_limit_cap, MAX_TX_GAS_LIMIT_OSAKA);
    }

    #[test]
    fn everest_enables_amsterdam_and_uses_l2_number_for_slot() {
        let mut chain = BaseChainSpec::mainnet();
        chain.set_fork(BaseUpgrade::Denim, reth_chainspec::ForkCondition::Timestamp(1));
        chain.set_fork(BaseUpgrade::Everest, reth_chainspec::ForkCondition::Timestamp(10));
        let config = BaseEvmConfig::base(Arc::new(chain));
        for (timestamp, number) in [(9, 41), (10, 42), (10, 43)] {
            let env = config.evm_env(&Header { timestamp, number, ..Default::default() }).unwrap();
            assert_eq!(env.version.feature(evm2::EvmFeatures::EIP8037), timestamp >= 10);
            if timestamp >= 10 {
                assert_eq!(env.block.slot_num, U256::from(number));
            }
        }
    }

    #[test]
    fn test_fill_cfg_and_block_env() {
        // Create a default header
        let header = Header::default();

        // Build the ChainSpec for Ethereum mainnet, activating London, Paris, and Shanghai
        // upgrades
        let chain_spec = ChainSpec::builder()
            .chain(0.into())
            .genesis(Genesis::default())
            .london_activated()
            .paris_activated()
            .shanghai_activated()
            .build();

        // Use the `BaseEvmConfig` to create the `cfg_env` and `block_env` based on the ChainSpec,
        // Header, and total difficulty
        let env = BaseEvmConfig::base(Arc::new(BaseChainSpec::from(chain_spec.clone())))
            .evm_env(&header)
            .unwrap();

        // Assert that the chain ID in the `cfg_env` is correctly set to the chain ID of the
        // ChainSpec
        assert_eq!(env.version.chain_id, chain_spec.chain().id());
    }

    #[test]
    fn configured_evm_preserves_environment_with_and_without_inspection() {
        let config = test_evm_config();
        let mut custom =
            BaseEvmEnv::new(BaseSpecId::new(BaseUpgrade::Ecotone), Default::default(), 111);
        custom.block.basefee = U256::from(1000);
        custom.block.gas_limit = U256::from(10_000_000);
        custom.block.number = U256::from(42);
        for env in [BaseEvmEnv::default(), custom] {
            for inspect in [false, true] {
                let mut evm = config.evm_with_env(InMemoryDB::default(), env.clone());
                if inspect {
                    evm.set_inspector(NoopInspector::default());
                }
                assert_eq!(evm.inspector().is_some(), inspect);
                assert_eq!(evm.config_spec_id(), env.spec);
                assert_eq!(evm.version().chain_id, env.version.chain_id);
                assert_eq!(evm.block(), &env.block);
            }
        }
    }
}
