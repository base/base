use std::collections::BTreeMap;

use alloy_consensus::BlockHeader;
use alloy_eips::eip2930::{AccessList, AccessListItem, AccessListResult};
use alloy_evm::{
    env::BlockEnvironment,
    overrides::{OverrideBlockHashes, apply_block_overrides, apply_state_overrides},
    precompiles::{Precompile, PrecompilesMap},
};
use alloy_primitives::{B256, U256};
use alloy_rpc_types_eth::{
    BlockId, BlockOverrides,
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::{EvmOverrides, StateOverride},
};
use base_common_chains::{BaseFeature, Upgrades};
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::{BaseNextBlockEnvAttributes, BasePendingForecast};
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_errors::RethError;
use reth_evm::{
    ConfigureEvm, Evm, EvmEnvFor, HaltReasonFor, TransactionEnvMut, execute::BlockBuilder,
};
use reth_primitives_traits::SealedHeader;
use reth_revm::{database::StateProviderDatabase, db::State};
use reth_rpc_convert::RpcTxReq;
use reth_rpc_eth_api::{
    EthApiTypes, FromEvmError, RpcBlock, RpcConvert,
    helpers::{
        Call, EthCall, LoadBlock, LoadState, SpawnBlocking, Trace, estimate::EstimateCall,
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
    context::Block,
    context_interface::{Cfg, result::ResultAndState},
    precompile::PrecompileId,
    state::EvmState,
};
use revm_inspectors::{access_list::AccessListInspector, transfer::TransferInspector};

use crate::{BaseEthApi, BaseEthApiError, eth::RpcNodeCore};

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

        self.spawn_with_state_at_block(block, move |this, db| {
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
                        apply_base_precompile_overrides(
                            state_overrides,
                            builder.evm_mut().precompiles_mut(),
                        )
                        .map_err(Self::Error::from_eth_err)?;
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
                        apply_base_precompile_overrides(
                            state_overrides,
                            builder.evm_mut().precompiles_mut(),
                        )
                        .map_err(Self::Error::from_eth_err)?;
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

    /// Mirrors Reth's two-pass implementation, adding native storage to the emitted list.
    fn create_access_list_with(
        &self,
        evm_env: EvmEnvFor<Self::Evm>,
        at: BlockId,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        state_override: Option<StateOverride>,
    ) -> impl Future<Output = Result<AccessListResult, Self::Error>> + Send
    where
        Self: Trace,
    {
        self.spawn_with_state_at_block(at, |this, mut db| {
            let initial = request.as_ref().access_list.clone().unwrap_or_default();
            let (evm_env, mut tx_env) = this.prepare_call_env(
                evm_env,
                request,
                &mut db,
                EvmOverrides::state(state_override),
            )?;

            let mut evm = this.evm_config().evm_with_env_and_inspector(
                &mut db,
                evm_env,
                AccessListInspector::new(initial),
            );

            let result = evm.transact(tx_env.clone())?;
            let inspector = core::mem::take(evm.inspector_mut());
            let access_list =
                build_access_list_with_native_storage(inspector, &result.state, evm.precompiles());
            let gas_used = result.result.tx_gas_used();
            tx_env.set_access_list(access_list.clone());
            if let Err(err) = Self::Error::ensure_success(result.result) {
                return Ok(AccessListResult {
                    access_list,
                    gas_used: U256::from(gas_used),
                    error: Some(err.to_string()),
                });
            }

            // Replay with the list we return so gas reflects its warmed slots.
            evm.disable_inspector();
            let result = evm.transact(tx_env)?;
            let gas_used = result.result.tx_gas_used();
            let error = Self::Error::ensure_success(result.result).err().map(|e| e.to_string());

            Ok(AccessListResult { access_list, gas_used: U256::from(gas_used), error })
        })
    }
}

/// Combine opcode-inspected accesses with storage loaded at native precompile addresses.
fn build_access_list_with_native_storage(
    inspector: AccessListInspector,
    state: &EvmState,
    precompiles: &PrecompilesMap,
) -> AccessList {
    let mut touched = inspector.into_touched_slots();
    // Native storage loads bypass the opcode inspector. The first-pass journal retains
    // loaded slots even when the frame reverts, unlike a diff of changed storage.
    for (address, account) in state {
        if !account.storage.is_empty() && precompiles.get(address).is_some() {
            touched
                .entry(*address)
                .or_default()
                .extend(account.storage.keys().copied().map(B256::from));
        }
    }
    let mut access_list = AccessList(
        touched
            .into_iter()
            .map(|(address, keys)| AccessListItem {
                address,
                storage_keys: keys.into_iter().collect(),
            })
            .collect(),
    );
    access_list.sort();
    access_list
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
        let (evm_env, at, forecast) = BasePendingForecast::evm_env_at(self, at).await?;
        self.spawn_blocking_io_fut(async move |this| {
            let state = this.state_at_block_id(at).await?;
            let overrides = if let Some(forecast) = forecast {
                forecast
                    .state_overrides(
                        this.provider().chain_spec().as_ref(),
                        StateProviderDatabase::new((&state).into_evm_state_provider()),
                        overrides,
                    )
                    .map_err(RethError::other)
                    .map_err(Self::Error::from_eth_err)?
            } else {
                overrides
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
                let overrides = if let Some(forecast) = forecast {
                    forecast
                        .state_overrides(this.provider().chain_spec().as_ref(), &mut db, overrides)
                        .map_err(RethError::other)
                        .map_err(Self::Error::from_eth_err)?
                } else {
                    overrides
                };
                let (evm_env, tx_env) =
                    this.prepare_call_env(evm_env, request, &mut db, overrides)?;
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

/// Reject lookup-only moves and moves of installed Base native precompiles before applying any
/// part of the batch. These errors take precedence over reth's move validation; batches without
/// such a move keep reth's errors, including for self-moves. On alloy-evm upgrades, recheck that
/// `addresses()` lists only installed entries: `get()` also consults the lookup, but
/// `move_precompiles()` can only extract installed entries.
///
/// Base native precompiles (created by `base_precompile!` with a [`PrecompileId::Custom`] id) bind
/// their storage and log emitter to their canonical address, so a relocated copy would still read,
/// write and log as the source.
fn apply_base_precompile_overrides(
    state_overrides: &StateOverride,
    precompiles: &mut PrecompilesMap,
) -> Result<(), EthApiError> {
    for (source, account_override) in state_overrides {
        let Some(destination) = account_override.move_precompile_to else { continue };
        if destination == *source {
            continue; // Let reth report self-move errors.
        }

        let source_is_installed = precompiles.addresses().any(|installed| installed == source);
        let source_is_lookup_only = !source_is_installed && precompiles.get(source).is_some();
        if source_is_lookup_only {
            return Err(EthApiError::InvalidParams(format!(
                "movePrecompileToAddress is not supported for dynamic precompile {source}"
            )));
        }

        let source_is_base_native = source_is_installed
            && precompiles.get(source).is_some_and(|precompile| {
                matches!(precompile.precompile_id(), PrecompileId::Custom(_))
            });
        if source_is_base_native {
            return Err(EthApiError::InvalidParams(format!(
                "movePrecompileToAddress is not supported for Base native precompile {source}"
            )));
        }
    }
    simulate::apply_precompile_overrides(state_overrides, precompiles).map_err(EthApiError::other)
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Header;
    use alloy_evm::precompiles::{DynPrecompile, PrecompileInput};
    use alloy_primitives::{Address, Bytes, address};
    use alloy_rpc_types_eth::state::AccountOverride;
    use base_common_chains::BaseUpgrade;
    use base_common_precompiles::{BasePrecompiles, NonceManagerStorage};
    use base_execution_chainspec::BaseChainSpecBuilder;
    use jsonrpsee_types::ErrorObjectOwned;
    use reth_chainspec::ForkCondition;
    use revm::precompile::{PrecompileOutput, Precompiles};

    use super::*;

    const DYNAMIC: Address = address!("0xb200000000000000000000000000000000000001");
    const INSTALLED: Address = Address::with_last_byte(1);
    const DEST: Address = address!("0x0000000000000000000000000000000000000100");
    const DEAD: Address = address!("0x000000000000000000000000000000000000dead");
    const BEEF: Address = address!("0x000000000000000000000000000000000000beef");

    fn precompiles_with_lookup() -> PrecompilesMap {
        let mut map = PrecompilesMap::from_static(Precompiles::cancun());
        map.set_precompile_lookup(|address: &Address| {
            (*address == DYNAMIC).then(|| {
                DynPrecompile::from(|_: PrecompileInput<'_>| {
                    Ok(PrecompileOutput::new(0, Bytes::new(), 0))
                })
            })
        });
        map
    }

    fn moves(entries: &[(Address, Address)]) -> StateOverride {
        entries
            .iter()
            .map(|&(source, dest)| {
                (source, AccountOverride { move_precompile_to: Some(dest), ..Default::default() })
            })
            .collect()
    }

    #[test]
    fn apply_base_precompile_overrides_rejects_lookup_only_source_atomically() {
        let mut map = precompiles_with_lookup();
        let overrides = moves(&[(DYNAMIC, DEAD), (INSTALLED, DEST)]);
        let err = apply_base_precompile_overrides(&overrides, &mut map).unwrap_err();
        assert!(matches!(err, EthApiError::InvalidParams(msg) if msg ==
            format!("movePrecompileToAddress is not supported for dynamic precompile {DYNAMIC}")));
        assert!(map.get(&DYNAMIC).is_some());
        assert!(map.get(&INSTALLED).is_some());
        assert!(map.get(&DEAD).is_none());
        assert!(map.get(&DEST).is_none());
    }

    #[test]
    fn apply_base_precompile_overrides_moves_installed_precompile() {
        let mut map = precompiles_with_lookup();
        apply_base_precompile_overrides(&moves(&[(INSTALLED, DEST)]), &mut map).unwrap();
        assert!(map.get(&DEST).is_some());
        assert!(map.get(&INSTALLED).is_none());
    }

    #[test]
    fn apply_base_precompile_overrides_preserves_upstream_errors() {
        let mut map = precompiles_with_lookup();
        for (source, dest, code) in [(DYNAMIC, DYNAMIC, -38022), (DEAD, DEST, -32000)] {
            let err =
                apply_base_precompile_overrides(&moves(&[(source, dest)]), &mut map).unwrap_err();
            assert_eq!(ErrorObjectOwned::from(err).code(), code);
        }
    }

    #[test]
    fn apply_base_precompile_overrides_rejects_lookup_only_moves_before_upstream_validation() {
        let mut map = precompiles_with_lookup();
        for other in [(INSTALLED, INSTALLED), (DEAD, DEST)] {
            let err = apply_base_precompile_overrides(&moves(&[other, (DYNAMIC, DEAD)]), &mut map)
                .unwrap_err();
            assert_eq!(ErrorObjectOwned::from(err).code(), -32602);
        }
    }

    #[test]
    fn apply_base_precompile_overrides_rejects_installed_native_source_atomically() {
        let mut map = BasePrecompiles::new_with_spec(BaseUpgrade::Cobalt).install();
        let native = NonceManagerStorage::ADDRESS;
        let overrides = moves(&[(native, DEAD), (INSTALLED, BEEF)]);
        let err = apply_base_precompile_overrides(&overrides, &mut map).unwrap_err();
        assert!(matches!(err, EthApiError::InvalidParams(msg) if msg ==
            format!("movePrecompileToAddress is not supported for Base native precompile {native}")));
        assert!(map.get(&native).is_some());
        assert!(map.get(&INSTALLED).is_some());
        assert!(map.get(&DEAD).is_none());
        assert!(map.get(&BEEF).is_none());
    }

    #[test]
    fn apply_base_precompile_overrides_moves_ethereum_precompile_beside_natives() {
        let mut map = BasePrecompiles::new_with_spec(BaseUpgrade::Cobalt).install();
        apply_base_precompile_overrides(&moves(&[(INSTALLED, BEEF)]), &mut map).unwrap();
        assert!(map.get(&BEEF).is_some());
        assert!(map.get(&INSTALLED).is_none());
    }

    #[test]
    fn apply_base_precompile_overrides_keeps_reth_self_move_error_for_native() {
        let mut map = BasePrecompiles::new_with_spec(BaseUpgrade::Cobalt).install();
        let native = NonceManagerStorage::ADDRESS;
        let err =
            apply_base_precompile_overrides(&moves(&[(native, native)]), &mut map).unwrap_err();
        assert_eq!(ErrorObjectOwned::from(err).code(), -38022);
        assert!(map.get(&native).is_some());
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
