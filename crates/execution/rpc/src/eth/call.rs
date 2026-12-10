use std::collections::BTreeMap;

use alloy_consensus::BlockHeader;
use alloy_evm::{
    env::BlockEnvironment,
    overrides::{OverrideBlockHashes, apply_block_overrides, apply_state_overrides},
};
use alloy_primitives::{B256, U256};
use alloy_rpc_types_eth::{
    AccessListResult, BlockId, BlockOverrides,
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::{EvmOverrides, StateOverride},
};
use base_common_chains::{BaseFeature, Upgrades};
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::{BaseNextBlockEnvAttributes, BasePendingForecast};
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_errors::RethError;
use reth_evm::{ConfigureEvm, Evm, HaltReasonFor, execute::BlockBuilder};
use reth_primitives_traits::SealedHeader;
use reth_revm::{database::StateProviderDatabase, db::State};
use reth_rpc_convert::RpcTxReq;
use reth_rpc_eth_api::{
    EthApiTypes, FromEvmError, RpcBlock, RpcConvert,
    helpers::{
        Call, EthCall, LoadBlock, LoadState, SpawnBlocking, estimate::EstimateCall,
        pending_block::LoadPendingBlock,
    },
};
use reth_rpc_eth_types::{
    EthApiError,
    error::{AsEthApiError, FromEthApiError},
    simulate::{self, EthSimulateError},
};
use reth_storage_api::StateProvider;
use reth_tasks::CancelOnDrop;
use revm::{
    Database,
    context::Block,
    context_interface::{Cfg, result::ResultAndState},
    primitives::BLOCK_HASH_HISTORY,
};
use revm_inspectors::transfer::TransferInspector;

use crate::{BaseEthApi, BaseEthApiError, eth::RpcNodeCore};

/// Pins `BLOCKHASH` answers above the selected state to zero.
///
/// A block-number override can let `BLOCKHASH` reach blocks above the block whose state is being
/// read. The historical state provider only sees those blocks once they are persisted, so hide
/// them consistently, as for blocks that do not exist. Without this, the same request returns zero
/// before the blocks are persisted and their canonical hashes afterwards.
///
/// Blocks at or below the state block keep resolving to their canonical hashes, and caller-
/// supplied block hashes take precedence.
#[derive(Debug)]
struct HiddenBlockHashes(BTreeMap<u64, B256>);

impl HiddenBlockHashes {
    /// Returns the hashes to hide, given the selected state block, the effective call block and
    /// the hashes the caller pinned explicitly.
    fn new(state_block: u64, call_block: u64, pinned: Option<&BTreeMap<u64, B256>>) -> Self {
        let first_hidden =
            state_block.saturating_add(1).max(call_block.saturating_sub(BLOCK_HASH_HISTORY));
        let hidden = (first_hidden..call_block)
            .filter(|number| pinned.is_none_or(|pinned| !pinned.contains_key(number)))
            .map(|number| (number, B256::ZERO))
            .collect();
        Self(hidden)
    }

    /// Applies the hidden hashes to `db`, keeping any hash the caller pinned.
    fn apply<DB: OverrideBlockHashes>(self, db: &mut DB) {
        db.override_block_hashes(self.0);
    }

    /// Merges the hidden hashes into `block_hash` so a later [`apply_block_overrides`] inserts
    /// them without discarding the caller's own pins.
    fn into_block_overrides(self, mut overrides: BlockOverrides) -> BlockOverrides {
        let block_hash = overrides.block_hash.get_or_insert_with(BTreeMap::new);
        for (number, hash) in self.0 {
            block_hash.entry(number).or_insert(hash);
        }
        overrides
    }
}

/// Rejects base fees that the execution environment cannot represent.
fn ensure_base_fee_fits(overrides: Option<&BlockOverrides>) -> Result<(), EthApiError> {
    if overrides.and_then(|block| block.base_fee).is_some_and(|fee| fee > U256::from(u64::MAX)) {
        return Err(EthApiError::InvalidParams("baseFeePerGas exceeds u64::MAX".into()));
    }
    Ok(())
}

impl<N, Rpc> EthCall for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    N::Evm: ConfigureEvm<NextBlockEnvCtx = BaseNextBlockEnvAttributes>,
    N::Provider: ChainSpecProvider<ChainSpec = BaseChainSpec>,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError, Evm = N::Evm>,
{
    async fn simulate_v1(
        &self,
        payload: SimulatePayload<RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>>,
        block: Option<BlockId>,
    ) -> Result<Vec<SimulatedBlock<RpcBlock<Self::NetworkTypes>>>, Self::Error> {
        if payload.block_state_calls.len() > self.max_simulate_blocks() as usize {
            return Err(EthApiError::other(EthSimulateError::TooManyBlocks).into());
        }

        let block = block.unwrap_or_default();

        let SimulatePayload {
            block_state_calls,
            trace_transfers,
            validation,
            return_full_transactions,
        } = payload;

        if block_state_calls.is_empty() {
            return Err(EthApiError::InvalidParams(String::from("calls are empty.")).into());
        }

        let permit =
            self.acquire_owned_blocking_io().await.map_err(|_| EthApiError::InternalEthError)?;

        let base_block = self
            .recovered_block(block)
            .await?
            .ok_or_else(|| EthApiError::other(EthSimulateError::BlockNotFound { block }))?;
        let parent = base_block.sealed_header().clone();
        let max_simulate_blocks = self.max_simulate_blocks();

        // Load the state of the block resolved above: resolving a tag such as `latest` again
        // could return a newer block than `parent`.
        let state_at = if block.is_pending() { block } else { parent.hash().into() };
        self.spawn_with_state_at_block(state_at, move |this, db| {
            let _permit = permit;
            let state_provider = db.database.0.0;
            let mut db = State::builder()
                .with_database(StateProviderDatabase::new(
                    (&state_provider).into_evm_state_provider(),
                ))
                .with_bundle_update()
                .build();
            let mut parent = parent;

            let chain_spec = this.provider().chain_spec();
            let genesis = chain_spec.genesis_header();
            let denim_timestamp =
                chain_spec.feature_activation_timestamp(BaseFeature::SubsecondBlocks);

            // Validate block ordering and fill gaps with empty blocks so every entry has an
            // explicit `number` and `time` override and the chain is contiguous (see the
            // execution-apis spec note: "If the block number is increased more than 1 compared
            // to the previous block, new empty blocks are generated in between.").
            let block_state_calls = sanitize_base_chain(
                block_state_calls,
                &parent,
                genesis.number(),
                genesis.timestamp(),
                denim_timestamp,
                max_simulate_blocks,
            )?;

            let mut blocks: Vec<SimulatedBlock<RpcBlock<Self::NetworkTypes>>> =
                Vec::with_capacity(block_state_calls.len());

            let call_gas_limit = this.call_gas_limit();
            let mut remaining_call_gas_limit = (call_gas_limit > 0).then_some(call_gas_limit);

            for block in block_state_calls {
                let SimBlock { block_overrides, state_overrides, calls } = block;

                let attributes = this
                    .pending_env_builder()
                    .pending_env_attributes(&parent, block_overrides.as_ref())
                    .map_err(Self::Error::from_eth_err)?;

                let mut evm_env = this
                    .evm_config()
                    .next_evm_env(&parent, &attributes)
                    .map_err(RethError::other)
                    .map_err(Self::Error::from_eth_err)?;

                // Always disable EIP-3607
                evm_env.cfg_env.disable_eip3607 = true;

                // EIP-7825's transaction gas cap is only active with Amsterdam's
                // regular/state-gas accounting.
                if !evm_env.cfg_env.is_amsterdam_eip8037_enabled() {
                    evm_env.cfg_env.tx_gas_limit_cap = Some(u64::MAX);
                }

                if !validation {
                    // If not explicitly required, we disable nonce check <https://github.com/paradigmxyz/reth/issues/16108>
                    evm_env.cfg_env.disable_nonce_check = true;
                    evm_env.cfg_env.disable_base_fee = true;
                    // Like `eth_call`, an unvalidated simulation bills nothing, so gas-limit
                    // billing (`BaseFeature::GasLimitBilling`) leaves `gasUsed` metered and a
                    // call without `gas` does not consume the block's remaining gas or the
                    // request-wide `--rpc.gascap` budget. `validation=true` keeps fee charging
                    // on and reports what a receipt would.
                    evm_env.cfg_env.disable_fee_charge = true;
                    evm_env.block_env.inner_mut().basefee = 0;
                }

                // Set prevrandao to zero for simulated blocks by default,
                // matching spec behavior where MixDigest is zero-initialized.
                // If user provides an override, it will be applied by apply_block_overrides.
                evm_env.block_env.inner_mut().prevrandao = Some(B256::ZERO);
                if !this
                    .provider()
                    .chain_spec()
                    .is_paris_active_at_block(evm_env.block_env.number().saturating_to())
                {
                    evm_env.block_env.inner_mut().difficulty = parent.difficulty();
                }

                if let Some(block_overrides) = block_overrides {
                    // ensure we don't allow uncapped gas limit per block
                    if let Some(gas_limit_override) = block_overrides.gas_limit
                        && gas_limit_override > evm_env.block_env.gas_limit()
                        && gas_limit_override > this.call_gas_limit()
                    {
                        return Err(EthApiError::other(EthSimulateError::GasLimitReached).into());
                    }
                    apply_block_overrides(block_overrides, &mut db, evm_env.block_env.inner_mut());
                }
                if let Some(ref state_overrides) = state_overrides {
                    apply_state_overrides(state_overrides.clone(), &mut db)
                        .map_err(Self::Error::from_eth_err)?;
                }

                let chain_id = evm_env.cfg_env.chain_id;

                let ctx = this
                    .evm_config()
                    .context_for_next_block(&parent, attributes)
                    .map_err(RethError::other)
                    .map_err(Self::Error::from_eth_err)?;
                let map_err = |e: EthApiError| -> Self::Error {
                    e.as_simulate_error().map_or_else(
                        || Self::Error::from_eth_err(e),
                        |sim_err| Self::Error::from_eth_err(EthApiError::other(sim_err)),
                    )
                };

                let (result, results) = if trace_transfers {
                    // prepare inspector to capture transfer inside the evm so they are recorded
                    // and included in logs
                    let inspector = TransferInspector::new(false).with_logs(true);
                    let evm =
                        this.evm_config().evm_with_env_and_inspector(&mut db, evm_env, inspector);
                    let mut builder = this.evm_config().create_block_builder(evm, &parent, ctx);

                    if let Some(ref state_overrides) = state_overrides {
                        simulate::apply_precompile_overrides(
                            state_overrides,
                            builder.evm_mut().precompiles_mut(),
                        )
                        .map_err(|e| Self::Error::from_eth_err(EthApiError::other(e)))?;
                    }

                    simulate::execute_transactions(
                        builder,
                        &state_provider,
                        calls,
                        &mut remaining_call_gas_limit,
                        chain_id,
                        this.compute_state_root_for_eth_simulate(),
                        this.converter(),
                    )
                    .map_err(map_err)?
                } else {
                    let evm = this.evm_config().evm_with_env(&mut db, evm_env);
                    let mut builder = this.evm_config().create_block_builder(evm, &parent, ctx);

                    if let Some(ref state_overrides) = state_overrides {
                        simulate::apply_precompile_overrides(
                            state_overrides,
                            builder.evm_mut().precompiles_mut(),
                        )
                        .map_err(|e| Self::Error::from_eth_err(EthApiError::other(e)))?;
                    }

                    simulate::execute_transactions(
                        builder,
                        &state_provider,
                        calls,
                        &mut remaining_call_gas_limit,
                        chain_id,
                        this.compute_state_root_for_eth_simulate(),
                        this.converter(),
                    )
                    .map_err(map_err)?
                };

                let simulated_header = result.block.clone_sealed_header();
                db.override_block_hashes(BTreeMap::from([(
                    simulated_header.number(),
                    simulated_header.hash(),
                )]));
                parent = simulated_header;

                let block = simulate::build_simulated_block::<BaseEthApiError, Rpc>(
                    result.block,
                    results,
                    return_full_transactions.into(),
                    this.converter(),
                )?;

                blocks.push(block);
            }

            Ok(blocks)
        })
        .await
    }

    async fn create_access_list_at(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        block_number: Option<BlockId>,
        state_override: Option<StateOverride>,
    ) -> Result<AccessListResult, Self::Error> {
        let (evm_env, at, forecast) =
            BasePendingForecast::evm_env_at(self, block_number.unwrap_or_default()).await?;
        let state_override = if forecast.is_some() {
            self.spawn_with_state_at_block(at, move |this, db| {
                this.forecast_overrides(forecast, db, EvmOverrides::state(state_override))
            })
            .await?
            .state
        } else {
            state_override
        };
        self.create_access_list_with(evm_env, at, request, state_override).await
    }
}

impl<N, Rpc> BaseEthApi<N, Rpc>
where
    N: RpcNodeCore<Provider: ChainSpecProvider<ChainSpec = BaseChainSpec>>,
    Rpc: RpcConvert<Primitives = N::Primitives>,
{
    /// Layers `forecast`'s `BaseTime` state beneath `overrides`.
    pub fn forecast_overrides<DB: Database>(
        &self,
        forecast: Option<BasePendingForecast>,
        db: DB,
        overrides: EvmOverrides,
    ) -> Result<EvmOverrides, BaseEthApiError> {
        let Some(forecast) = forecast else { return Ok(overrides) };
        forecast
            .state_overrides(self.provider().chain_spec().as_ref(), db, overrides)
            .map_err(RethError::other)
            .map_err(BaseEthApiError::from_eth_err)
    }
}

impl<N, Rpc> EstimateCall for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    N::Evm: ConfigureEvm<NextBlockEnvCtx = BaseNextBlockEnvAttributes>,
    N::Provider: ChainSpecProvider<ChainSpec = BaseChainSpec>,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError, Evm = N::Evm>,
{
    async fn estimate_gas_at(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        at: BlockId,
        overrides: EvmOverrides,
    ) -> Result<U256, Self::Error> {
        ensure_base_fee_fits(overrides.block.as_deref())?;
        let (evm_env, at, forecast) = BasePendingForecast::evm_env_at(self, at).await?;
        self.spawn_blocking_io_fut(async move |this| {
            let state = this.state_at_block_id(at).await?;
            let mut overrides = this.forecast_overrides(
                forecast,
                StateProviderDatabase::new((&state).into_evm_state_provider()),
                overrides,
            )?;
            // Mirror `transact_call_at`, so an estimate resolves `BLOCKHASH` the same way the call
            // it estimates does. `estimate_gas_with` applies the block overrides itself, so carry
            // the hidden hashes in them.
            let state_block = evm_env.block_env.number().saturating_to::<u64>();
            let overrides = match overrides.block.take() {
                Some(block_overrides) => {
                    let pinned = block_overrides.block_hash.as_ref();
                    let call_block = block_overrides
                        .number
                        .map_or(state_block, |number| number.saturating_to::<u64>());
                    let hidden = HiddenBlockHashes::new(state_block, call_block, pinned);
                    EvmOverrides::new(
                        overrides.state,
                        Some(Box::new(hidden.into_block_overrides(*block_overrides))),
                    )
                }
                None => overrides,
            };
            EstimateCall::estimate_gas_with(
                &this,
                evm_env,
                request,
                state.into_evm_state_provider(),
                overrides,
            )
        })
        .await
    }
}

impl<N, Rpc> Call for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    N::Evm: ConfigureEvm<NextBlockEnvCtx = BaseNextBlockEnvAttributes>,
    N::Provider: ChainSpecProvider<ChainSpec = BaseChainSpec>,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError, Evm = N::Evm>,
{
    /// Mirrors Reth's default with the scheduled pending forecast. Tracing keeps using the default
    /// `spawn_with_call_at`.
    async fn transact_call_at(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        at: BlockId,
        overrides: EvmOverrides,
    ) -> Result<ResultAndState<HaltReasonFor<Self::Evm>>, Self::Error> {
        ensure_base_fee_fits(overrides.block.as_deref())?;
        let permit =
            self.acquire_owned_blocking_io().await.map_err(|_| EthApiError::InternalEthError)?;
        let guard = CancelOnDrop::default();
        let cancel = guard.clone();
        let (evm_env, at, forecast) = BasePendingForecast::evm_env_at(self, at).await?;
        let result = self
            .spawn_with_state_at_block(at, move |this, mut db| {
                let _permit = permit;
                if cancel.is_cancelled() {
                    return Err(EthApiError::InternalEthError.into());
                }
                let overrides = this.forecast_overrides(forecast, &mut db, overrides)?;
                let state_block = evm_env.block_env.number().saturating_to::<u64>();
                let pinned_hashes =
                    overrides.block.as_ref().and_then(|block| block.block_hash.clone());
                let (evm_env, tx_env) =
                    this.prepare_call_env(evm_env, request, &mut db, overrides)?;
                let call_block = evm_env.block_env.number().saturating_to::<u64>();
                HiddenBlockHashes::new(state_block, call_block, pinned_hashes.as_ref())
                    .apply(&mut db);
                this.transact(&mut db, evm_env, tx_env)
            })
            .await;
        drop(guard);
        result
    }

    #[inline]
    fn call_gas_limit(&self) -> u64 {
        self.inner.eth_api.gas_cap()
    }

    #[inline]
    fn max_simulate_blocks(&self) -> u64 {
        self.inner.eth_api.max_simulate_blocks()
    }

    #[inline]
    fn evm_memory_limit(&self) -> u64 {
        self.inner.eth_api.evm_memory_limit()
    }

    #[inline]
    fn compute_state_root_for_eth_simulate(&self) -> bool {
        self.inner.eth_api.compute_state_root_for_eth_simulate()
    }
}

fn sanitize_base_chain<TxReq, H>(
    blocks: Vec<SimBlock<TxReq>>,
    parent: &SealedHeader<H>,
    genesis_number: u64,
    genesis_timestamp: u64,
    denim_timestamp: Option<u64>,
    max_simulate_blocks: u64,
) -> Result<Vec<SimBlock<TxReq>>, EthApiError>
where
    H: BlockHeader,
{
    const LEGACY_BLOCK_TIME: u64 = 2;
    const DENIM_BLOCK_TIME_MS: u64 = 200;

    let activation_block = denim_timestamp.map(|timestamp| {
        genesis_number
            .saturating_add(timestamp.saturating_sub(genesis_timestamp).div_ceil(LEGACY_BLOCK_TIME))
    });
    let activation_timestamp = activation_block.map(|block| {
        genesis_timestamp
            .saturating_add(block.saturating_sub(genesis_number).saturating_mul(LEGACY_BLOCK_TIME))
    });
    let timestamp_for_block = |block_number: u64| {
        if let (Some(activation_block), Some(activation_timestamp)) =
            (activation_block, activation_timestamp)
            && block_number >= activation_block
        {
            return activation_timestamp.saturating_add(
                block_number.saturating_sub(activation_block).saturating_mul(DENIM_BLOCK_TIME_MS)
                    / 1_000,
            );
        }

        genesis_timestamp.saturating_add(
            block_number.saturating_sub(genesis_number).saturating_mul(LEGACY_BLOCK_TIME),
        )
    };
    let next_timestamp = |block_number: u64, prev_timestamp: u64| {
        let scheduled = timestamp_for_block(block_number);
        if scheduled > prev_timestamp {
            Some(scheduled)
        } else if denim_timestamp.is_some_and(|activation| prev_timestamp >= activation) {
            Some(prev_timestamp)
        } else {
            prev_timestamp.checked_add(LEGACY_BLOCK_TIME)
        }
    };

    let mut out = Vec::with_capacity(blocks.len());
    let base_number = parent.number();
    let mut prev_number = base_number;
    let mut prev_timestamp = parent.timestamp();

    for mut block in blocks {
        let overrides = block.block_overrides.get_or_insert_with(BlockOverrides::default);
        ensure_base_fee_fits(Some(overrides))?;
        let target_number = if let Some(number) = overrides.number {
            u64::try_from(number).unwrap_or(u64::MAX)
        } else {
            let number = prev_number.saturating_add(1);
            overrides.number = Some(U256::from(number));
            number
        };

        if target_number <= prev_number {
            return Err(EthApiError::other(EthSimulateError::BlockNumberInvalid {
                got: target_number,
                parent: prev_number,
            }));
        }
        if target_number.saturating_sub(base_number) > max_simulate_blocks {
            return Err(EthApiError::other(EthSimulateError::TooManyBlocks));
        }

        let gap = target_number - prev_number;
        if gap > 1 {
            for i in 1..gap {
                let filler_number = prev_number + i;
                let filler_time =
                    next_timestamp(filler_number, prev_timestamp).ok_or_else(|| {
                        EthApiError::other(EthSimulateError::BlockTimestampInvalid {
                            got: prev_timestamp,
                            parent: prev_timestamp,
                        })
                    })?;
                out.push(SimBlock {
                    block_overrides: Some(BlockOverrides {
                        number: Some(U256::from(filler_number)),
                        time: Some(filler_time),
                        ..Default::default()
                    }),
                    state_overrides: None,
                    calls: Vec::new(),
                });
                prev_timestamp = filler_time;
            }
        }

        prev_number = target_number;
        let block_time = if let Some(timestamp) = overrides.time {
            let allows_same_timestamp = denim_timestamp
                .is_some_and(|activation| timestamp >= activation && prev_timestamp >= activation);
            if timestamp < prev_timestamp || (timestamp == prev_timestamp && !allows_same_timestamp)
            {
                return Err(EthApiError::other(EthSimulateError::BlockTimestampInvalid {
                    got: timestamp,
                    parent: prev_timestamp,
                }));
            }
            timestamp
        } else {
            let timestamp = next_timestamp(target_number, prev_timestamp).ok_or_else(|| {
                EthApiError::other(EthSimulateError::BlockTimestampInvalid {
                    got: prev_timestamp,
                    parent: prev_timestamp,
                })
            })?;
            overrides.time = Some(timestamp);
            timestamp
        };
        prev_timestamp = block_time;
        out.push(block);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::Header;
    use alloy_primitives::{Address, Bytes, address, b256};
    use alloy_rpc_types_eth::{TransactionRequest, state::AccountOverride};
    use base_common_chains::BaseUpgrade;
    use base_common_consensus::{BaseBlock, BasePrimitives};
    use base_common_rpc_types::{BaseRpcTypes, BaseTransactionRequest};
    use base_execution_chainspec::BaseChainSpecBuilder;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_txpool::BasePooledTransaction;
    use reth_chainspec::ForkCondition;
    use reth_network_api::noop::NoopNetwork;
    use reth_provider::test_utils::MockEthProvider;
    use reth_rpc::EthApi;
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::node::RpcNodeCoreAdapter;
    use reth_transaction_pool::noop::NoopTransactionPool;

    use super::*;
    use crate::{
        BaseTimeCache,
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

    /// Builds an API with no stored headers to distinguish validation from state loading.
    fn test_api() -> BaseEthApi<TestNode, TestRpcConvert> {
        let provider =
            MockEthProvider::<BasePrimitives>::new().with_chain_spec(BaseChainSpec::mainnet());
        let base_time = BaseTimeCache::default();
        let converter =
            RpcConverter::new(BaseReceiptConverter::new(provider.clone(), base_time.clone()))
                .with_mapper(BaseTxInfoMapper::new(provider.clone(), base_time.clone()));
        let inner = EthApi::builder(
            provider,
            NoopTransactionPool::new(),
            NoopNetwork::default(),
            BaseEvmConfig::base(Arc::new(BaseChainSpec::mainnet())),
        )
        .with_rpc_converter(converter)
        .build_inner();
        BaseEthApi::new(inner, None, U256::ZERO, base_time)
    }

    /// Returns `BLOCKHASH(number)` from `eth_call` at block 5 with the block number overridden
    /// to 12, against a provider that knows the headers of blocks 0 through 12.
    async fn historical_blockhash(number: u64, block_hashes: Option<BTreeMap<u64, B256>>) -> B256 {
        const READER: Address = address!("0x000000000000000000000000000000000000c0de");
        // PUSH1 0, CALLDATALOAD, BLOCKHASH, PUSH1 0, MSTORE, PUSH1 32, PUSH1 0, RETURN
        const BLOCKHASH_READER: [u8; 12] =
            [0x60, 0x00, 0x35, 0x40, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3];

        let api = test_api();
        for block in 0..=12 {
            let header = SealedHeader::seal_slow(Header { number: block, ..Default::default() });
            api.provider().add_block(
                header.hash(),
                BaseBlock { header: header.unseal(), body: Default::default() },
            );
        }
        let request: BaseTransactionRequest = TransactionRequest {
            to: Some(READER.into()),
            input: Bytes::from(B256::from(U256::from(number)).0).into(),
            ..Default::default()
        }
        .into();
        let state = StateOverride::from_iter([(
            READER,
            AccountOverride {
                code: Some(Bytes::from_static(&BLOCKHASH_READER)),
                ..Default::default()
            },
        )]);
        let block = BlockOverrides {
            number: Some(U256::from(12)),
            block_hash: block_hashes,
            ..Default::default()
        };
        let result = api
            .transact_call_at(
                request,
                BlockId::number(5),
                EvmOverrides::new(Some(state), Some(Box::new(block))),
            )
            .await
            .expect("historical eth_call must succeed");
        let output = result.result.output().expect("call must return data");
        B256::from_slice(output)
    }

    /// Blocks above the call state stay hidden even when the provider can see them.
    #[tokio::test]
    async fn historical_call_hides_blocks_above_state() {
        assert_eq!(historical_blockhash(8, None).await, B256::ZERO);
        assert_eq!(historical_blockhash(11, None).await, B256::ZERO);
    }

    /// Blocks up to the call state keep resolving to their canonical hash.
    #[tokio::test]
    async fn historical_call_keeps_state_ancestor_hashes() {
        for number in [4, 5] {
            let expected = SealedHeader::seal_slow(Header { number, ..Default::default() }).hash();
            assert_eq!(historical_blockhash(number, None).await, expected);
        }
    }

    /// Caller-supplied block hashes still apply above the call state.
    #[tokio::test]
    async fn historical_call_keeps_block_hash_overrides() {
        let pinned = b256!("0x1111111111111111111111111111111111111111111111111111111111111111");
        let block_hashes = BTreeMap::from([(8, pinned)]);
        assert_eq!(historical_blockhash(8, Some(block_hashes)).await, pinned);
    }

    /// `BLOCKHASH(number)` reader that reverts when the hash is zero.
    ///
    /// PUSH1 0, CALLDATALOAD, BLOCKHASH, DUP1, PUSH1 13, JUMPI, PUSH1 0, PUSH1 0, REVERT,
    /// JUMPDEST, PUSH1 0, MSTORE, PUSH1 32, PUSH1 0, RETURN.
    const REVERT_IF_HIDDEN_READER: [u8; 22] = [
        0x60, 0x00, 0x35, 0x40, 0x80, 0x60, 0x0d, 0x57, 0x60, 0x00, 0x60, 0x00, 0xfd, 0x5b, 0x60,
        0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ];

    /// Returns whether `eth_call` and `eth_estimateGas` agree on the `BLOCKHASH(number)` branch,
    /// plus the call's own success, at block 5 with the block number overridden to 12.
    async fn blockhash_branches(number: u64) -> (bool, bool) {
        const READER: Address = address!("0x000000000000000000000000000000000000c0de");

        let api = test_api();
        for block in 0..=12 {
            let header = SealedHeader::seal_slow(Header {
                number: block,
                gas_limit: 30_000_000,
                ..Default::default()
            });
            api.provider().add_block(
                header.hash(),
                BaseBlock { header: header.unseal(), body: Default::default() },
            );
        }

        let request = || -> BaseTransactionRequest {
            TransactionRequest {
                to: Some(READER.into()),
                input: Bytes::from(B256::from(U256::from(number)).0).into(),
                ..Default::default()
            }
            .into()
        };
        let state = || {
            StateOverride::from_iter([(
                READER,
                AccountOverride {
                    code: Some(Bytes::from_static(&REVERT_IF_HIDDEN_READER)),
                    ..Default::default()
                },
            )])
        };
        let block =
            || Box::new(BlockOverrides { number: Some(U256::from(12)), ..Default::default() });

        let called = api
            .transact_call_at(
                request(),
                BlockId::number(5),
                EvmOverrides::new(Some(state()), Some(block())),
            )
            .await
            .expect("historical eth_call must be handled");
        let called_ok = called.result.is_success();

        let estimated = EstimateCall::estimate_gas_at(
            &api,
            request(),
            BlockId::number(5),
            EvmOverrides::new(Some(state()), Some(block())),
        )
        .await;

        (called_ok, estimated.is_ok())
    }

    /// `eth_estimateGas` resolves `BLOCKHASH` the same way `eth_call` does, so a gas estimate
    /// takes the same branch as the call it estimates and does not flip when the blocks above the
    /// state block are persisted.
    #[tokio::test]
    async fn historical_estimate_matches_call_blockhash() {
        for number in [4_u64, 5, 8, 11] {
            let (called_ok, estimated_ok) = blockhash_branches(number).await;
            let expected_ok = number <= 5;
            assert_eq!(
                called_ok,
                expected_ok,
                "eth_call must see BLOCKHASH({number}) as {} at state block 5",
                if expected_ok { "visible" } else { "hidden" }
            );
            assert_eq!(
                estimated_ok, called_ok,
                "eth_estimateGas and eth_call must agree on BLOCKHASH({number})"
            );
        }
    }

    /// Checks call validation before state loading at both literal boundary values.
    #[tokio::test]
    async fn call_entry_point_base_fee() {
        let api = test_api();
        for (fee, rejected) in
            [(18_446_744_073_709_551_616_u128, true), (18_446_744_073_709_551_615_u128, false)]
        {
            let overrides = EvmOverrides::new(
                None,
                Some(Box::new(BlockOverrides {
                    base_fee: Some(U256::from(fee)),
                    ..Default::default()
                })),
            );
            let result =
                api.transact_call_at(Default::default(), BlockId::latest(), overrides).await;
            assert_eq!(
                matches!(result, Err(BaseEthApiError::Eth(EthApiError::InvalidParams(ref message))) if message == "baseFeePerGas exceeds u64::MAX"),
                rejected,
                "eth_call must reject only the oversized base fee {fee}: {result:?}"
            );
        }
    }

    /// Checks estimation validation before state loading at both literal boundary values.
    #[tokio::test]
    async fn estimate_entry_point_base_fee() {
        let api = test_api();
        for (fee, rejected) in
            [(18_446_744_073_709_551_616_u128, true), (18_446_744_073_709_551_615_u128, false)]
        {
            let overrides = EvmOverrides::new(
                None,
                Some(Box::new(BlockOverrides {
                    base_fee: Some(U256::from(fee)),
                    ..Default::default()
                })),
            );
            let result = EstimateCall::estimate_gas_at(
                &api,
                Default::default(),
                BlockId::latest(),
                overrides,
            )
            .await;
            assert_eq!(
                matches!(result, Err(BaseEthApiError::Eth(EthApiError::InvalidParams(ref message))) if message == "baseFeePerGas exceeds u64::MAX"),
                rejected,
                "eth_estimateGas must reject only the oversized base fee {fee}: {result:?}"
            );
        }
    }

    /// Rejects base fees that cannot be represented by the execution environment.
    #[test]
    fn simulate_rejects_oversized_base_fee() {
        let parent = SealedHeader::seal_slow(Header::default());
        let blocks = vec![SimBlock::<()> {
            block_overrides: Some(BlockOverrides {
                base_fee: Some(U256::from(18_446_744_073_709_551_616_u128)),
                ..Default::default()
            }),
            ..Default::default()
        }];
        let result = sanitize_base_chain(blocks, &parent, 0, 0, None, 256);
        assert!(
            matches!(result, Err(EthApiError::InvalidParams(ref message)) if message == "baseFeePerGas exceeds u64::MAX"),
            "oversized baseFeePerGas must return the exact invalid-parameters error: {result:?}"
        );
    }

    /// Keeps the largest representable base fee unchanged.
    #[test]
    fn simulate_accepts_maximum_base_fee() {
        let parent = SealedHeader::seal_slow(Header::default());
        let blocks = vec![SimBlock::<()> {
            block_overrides: Some(BlockOverrides {
                base_fee: Some(U256::from(18_446_744_073_709_551_615_u128)),
                ..Default::default()
            }),
            ..Default::default()
        }];
        let result = sanitize_base_chain(blocks, &parent, 0, 0, None, 256)
            .expect("maximum u64 base fee must remain valid");
        assert_eq!(result.len(), 1, "exactly one block must remain");
        assert_eq!(
            result[0].block_overrides.as_ref().unwrap().base_fee,
            Some(U256::from(18_446_744_073_709_551_615_u128)),
            "maximum base fee must remain unchanged"
        );
    }

    fn denim_spec() -> BaseChainSpec {
        BaseChainSpecBuilder::base_mainnet()
            .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(10))
            .build()
    }

    #[test]
    fn sanitize_base_chain_uses_denim_schedule() {
        let parent =
            SealedHeader::seal_slow(Header { number: 5, timestamp: 10, ..Default::default() });
        let blocks = vec![SimBlock::<()>::default(), SimBlock::default(), SimBlock::default()];

        let blocks = sanitize_base_chain(blocks, &parent, 0, 0, Some(10), 256).unwrap();
        let timestamps: Vec<_> = blocks
            .iter()
            .map(|block| block.block_overrides.as_ref().unwrap().time.unwrap())
            .collect();

        assert_eq!(timestamps, vec![10, 10, 10]);
    }

    #[test]
    fn sanitize_base_chain_accepts_repeated_timestamp_after_denim() {
        let chain_spec = denim_spec();
        let timestamp = chain_spec.feature_activation_timestamp(BaseFeature::SubsecondBlocks);
        let parent =
            SealedHeader::seal_slow(Header { number: 5, timestamp: 10, ..Default::default() });
        let blocks = vec![SimBlock::<()> {
            block_overrides: Some(BlockOverrides { time: Some(10), ..Default::default() }),
            ..Default::default()
        }];

        assert!(sanitize_base_chain(blocks, &parent, 0, 0, timestamp, 256).is_ok());
    }

    #[test]
    fn sanitize_base_chain_rejects_repeated_timestamp_before_denim() {
        let parent =
            SealedHeader::seal_slow(Header { number: 4, timestamp: 8, ..Default::default() });
        let blocks = vec![SimBlock::<()> {
            block_overrides: Some(BlockOverrides { time: Some(8), ..Default::default() }),
            ..Default::default()
        }];

        assert!(sanitize_base_chain(blocks, &parent, 0, 0, Some(10), 256).is_err());
    }

    #[test]
    fn sanitize_base_chain_requires_timestamp_schedule_for_repeated_timestamps() {
        let parent =
            SealedHeader::seal_slow(Header { number: 5, timestamp: 10, ..Default::default() });
        for condition in [ForkCondition::Never, ForkCondition::Block(0)] {
            let chain_spec = BaseChainSpecBuilder::base_mainnet()
                .with_fork(BaseUpgrade::Denim, condition)
                .build();
            let blocks = vec![SimBlock::<()> {
                block_overrides: Some(BlockOverrides { time: Some(10), ..Default::default() }),
                ..Default::default()
            }];

            let timestamp = chain_spec.feature_activation_timestamp(BaseFeature::SubsecondBlocks);
            assert!(sanitize_base_chain(blocks, &parent, 0, 0, timestamp, 256).is_err());
        }
    }

    #[test]
    fn sanitize_base_chain_preserves_user_timestamp_for_following_default() {
        let parent =
            SealedHeader::seal_slow(Header { number: 5, timestamp: 10, ..Default::default() });
        let blocks = vec![
            SimBlock::<()> {
                block_overrides: Some(BlockOverrides { time: Some(100), ..Default::default() }),
                ..Default::default()
            },
            SimBlock::default(),
        ];

        let blocks = sanitize_base_chain(blocks, &parent, 0, 0, Some(10), 256).unwrap();
        let timestamps: Vec<_> = blocks
            .iter()
            .map(|block| block.block_overrides.as_ref().unwrap().time.unwrap())
            .collect();

        assert_eq!(timestamps, vec![100, 100]);
    }

    #[test]
    fn sanitize_base_chain_preserves_user_timestamp_for_fillers() {
        let parent =
            SealedHeader::seal_slow(Header { number: 5, timestamp: 10, ..Default::default() });
        let blocks = vec![
            SimBlock::<()> {
                block_overrides: Some(BlockOverrides { time: Some(100), ..Default::default() }),
                ..Default::default()
            },
            SimBlock {
                block_overrides: Some(BlockOverrides {
                    number: Some(U256::from(9)),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ];

        let blocks = sanitize_base_chain(blocks, &parent, 0, 0, Some(10), 256).unwrap();
        let timestamps: Vec<_> = blocks
            .iter()
            .map(|block| block.block_overrides.as_ref().unwrap().time.unwrap())
            .collect();

        assert_eq!(timestamps, vec![100, 100, 100, 100]);
    }
}
