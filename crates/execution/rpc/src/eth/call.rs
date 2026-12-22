use std::collections::BTreeMap;

use alloy_consensus::{BlockHeader, Header, proofs::storage_root_unhashed};
use alloy_eips::eip2930::{AccessList, AccessListItem};
use alloy_evm::{
    env::BlockEnvironment,
    overrides::{OverrideBlockHashes, apply_block_overrides, apply_state_overrides},
    precompiles::{Precompile, PrecompilesMap},
};
use alloy_primitives::{B256, U256};
use alloy_rpc_types_eth::{
    AccessListResult, BlockId, BlockOverrides,
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::{EvmOverrides, StateOverride},
};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{BaseBlock, BasePrimitives, Predeploys};
use base_execution_chainspec::BaseChainSpec;
use base_execution_consensus::calculate_receipt_root_no_memo;
use base_execution_evm::{BaseNextBlockEnvAttributes, BasePendingForecast};
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_errors::RethError;
use reth_evm::{
    ConfigureEvm, Evm, EvmEnvFor, HaltReasonFor, TransactionEnvMut, execute::BlockBuilder,
};
use reth_primitives_traits::{RecoveredBlock, SealedBlock, SealedHeader};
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
use reth_storage_api::{BlockNumReader, StateProvider, StorageRootProvider};
use reth_tasks::{CancelOnDrop, cancel::is_cancelled};
use reth_trie_common::HashedStorage;
use revm::{
    Database,
    context::Block,
    context_interface::{
        Cfg,
        result::{ExecutionResult, ResultAndState},
    },
    database::states::CacheAccount,
    precompile::PrecompileId,
    state::EvmState,
};
use revm_inspectors::access_list::AccessListInspector;

use crate::{
    BaseEthApi, BaseEthApiError, CodeOverriddenPrecompiles, CommittedTransferInspector,
    EthTransfer, eth::RpcNodeCore,
};

/// Splits the `traceTransfers` logs of a simulated block between the call results and the header.
///
/// [`CommittedTransferInspector`] journals the transfer logs in a marked form. The `eth_simulateV1`
/// spec reports them in the per-call results but keeps them out of `logsBloom` and
/// `receiptsRoot`, so the header — and therefore the block hash — is the same with and without
/// `traceTransfers`. This restores the spec form in `results` and recomputes the header fields
/// from receipts without the marked logs. Logs emitted by contract code are kept in both.
fn split_transfer_logs<H>(
    mut result: reth_evm::execute::BlockBuilderOutcome<BasePrimitives>,
    results: &mut [ExecutionResult<H>],
    chain_spec: &BaseChainSpec,
) -> reth_evm::execute::BlockBuilderOutcome<BasePrimitives> {
    for call in results.iter_mut() {
        if let ExecutionResult::Success { logs, .. } = call {
            logs.iter_mut().for_each(EthTransfer::unmark_log);
        }
    }

    let has_transfer_logs = result
        .execution_result
        .receipts
        .iter()
        .any(|receipt| receipt.as_receipt().logs.iter().any(EthTransfer::is_marked_log));
    if !has_transfer_logs {
        return result;
    }

    // Receipts without the transfer logs, for the header fields below.
    let mut stripped_receipts = result.execution_result.receipts.clone();
    for receipt in &mut stripped_receipts {
        receipt.as_receipt_mut().logs.retain(|log| !EthTransfer::is_marked_log(log));
    }

    let timestamp = result.block.header().timestamp();
    let (block, senders) = result.block.split();
    let (mut header, body) = <BaseBlock as reth_primitives_traits::Block>::split(block);
    header.receipts_root =
        calculate_receipt_root_no_memo(&stripped_receipts, chain_spec, timestamp);
    header.logs_bloom = alloy_primitives::logs_bloom(
        stripped_receipts.iter().flat_map(|receipt| receipt.as_receipt().logs.iter()),
    );

    result.block = RecoveredBlock::new_sealed(SealedBlock::seal_parts(header, body), senders);
    result
}

/// Maximum number of traced runs `eth_createAccessList` makes while waiting for the access list
/// to stop changing. Each run that changes the list adds at least one storage slot or account, so
/// the bound keeps a call whose accesses keep shifting with its gas from running unbounded.
const MAX_ACCESS_LIST_RUNS: usize = 16;

/// Maximum `L2ToL1MessagePasser` storage slots one `eth_simulateV1` request may process for
/// `withdrawalsRoot` without state roots. Each block that has modified the passer compares, and
/// may hash, all of its cached slots, and gas-free overrides can make that set large, so this
/// bounds the work at override size times block count.
const MAX_SIMULATE_PASSER_SLOTS: usize = 1_000_000;

/// Returns the access list traced by `inspector` together with the entries of `listed`, the list
/// that run had attached, and the storage that run loaded at native precompile addresses.
///
/// The inspector drops listed entries of the sender, recipient and precompiles even when the run
/// reads their storage, so the listed slots are kept, like geth does. The list then only grows
/// from run to run, and a run that adds nothing marks it stable.
///
/// Native precompile storage loads bypass the opcode inspector, so they are taken from `state`,
/// the journal of the run. The journal retains loaded slots even when the frame that loaded them
/// reverts, unlike a diff of changed storage.
fn extend_access_list(
    inspector: AccessListInspector,
    listed: &AccessList,
    state: &EvmState,
    precompiles: &PrecompilesMap,
) -> AccessList {
    let kept: Vec<_> = listed
        .iter()
        .filter(|item| {
            !item.storage_keys.is_empty() || !inspector.excluded().contains(&item.address)
        })
        .cloned()
        .collect();
    let mut items = inspector.into_access_list().0;
    items.extend(kept);
    items.extend(
        state
            .iter()
            .filter(|(address, account)| {
                !account.storage.is_empty() && precompiles.get(address).is_some()
            })
            .map(|(address, account)| AccessListItem {
                address: *address,
                storage_keys: account.storage.keys().copied().map(B256::from).collect(),
            }),
    );
    AccessListInspector::new(AccessList(items)).into_access_list()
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
    N: RpcNodeCore<Primitives = BasePrimitives>,
    N::Evm: ConfigureEvm<Primitives = BasePrimitives, NextBlockEnvCtx = BaseNextBlockEnvAttributes>,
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

        // Read before resolving `block`, so a new head cannot push `latest` out of the proof window.
        let best_number = self.provider().best_block_number().map_err(Self::Error::from_eth_err)?;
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
            let mut db = this.simulate_db(StateProviderDatabase::new(
                (&state_provider).into_evm_state_provider(),
            ));
            let mut parent = parent;
            let depth = best_number.saturating_sub(parent.number());
            let mut last_passer = None;
            let mut passer_slots_left = MAX_SIMULATE_PASSER_SLOTS;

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
                    // record committed transfers as logs inside the evm so they are included in
                    // the call results
                    let inspector = CommittedTransferInspector::default();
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
                    CodeOverriddenPrecompiles::new(state_overrides.as_ref())
                        .disable(builder.evm_mut().precompiles_mut());

                    let (result, mut results) = simulate::execute_transactions(
                        builder,
                        &state_provider,
                        calls,
                        &mut remaining_call_gas_limit,
                        chain_id,
                        this.compute_state_root_for_eth_simulate(),
                        this.converter(),
                    )
                    .map_err(map_err)?;

                    (split_transfer_logs(result, &mut results, &chain_spec), results)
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
                    CodeOverriddenPrecompiles::new(state_overrides.as_ref())
                        .disable(builder.evm_mut().precompiles_mut());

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

                let mut block = result.block;
                if !this.compute_state_root_for_eth_simulate()
                    && chain_spec.is_feature_active_at_timestamp(
                        BaseFeature::L2ToL1MessageRoot,
                        block.timestamp(),
                    )
                {
                    // Without state roots, reth assembles the block against a no-op provider,
                    // which zeroes the withdrawals root.
                    let root = this
                        .simulated_withdrawals_root(
                            &db,
                            &mut last_passer,
                            &mut passer_slots_left,
                            &parent,
                            &state_provider,
                            depth,
                        )
                        .map_err(Self::Error::from_eth_err)?;
                    let (body, senders) = block.split();
                    let (mut header, body) =
                        <BaseBlock as reth_primitives_traits::Block>::split(body);
                    header.withdrawals_root = Some(root);
                    block =
                        RecoveredBlock::new_sealed(SealedBlock::seal_parts(header, body), senders);
                }

                let simulated_header = block.clone_sealed_header();
                db.override_block_hashes(BTreeMap::from([(
                    simulated_header.number(),
                    simulated_header.hash(),
                )]));
                parent = simulated_header;

                let block = simulate::build_simulated_block::<BaseEthApiError, Rpc>(
                    block,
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

    /// Traces the call with each candidate access list attached until the traced list stops
    /// changing, like geth, so the returned list covers every account and slot the call accesses
    /// once that list is attached, and `gasUsed` is the gas of that run.
    async fn create_access_list_with(
        &self,
        evm_env: EvmEnvFor<Self::Evm>,
        at: BlockId,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        state_override: Option<StateOverride>,
    ) -> Result<AccessListResult, Self::Error> {
        let permit =
            self.acquire_owned_blocking_io().await.map_err(|_| EthApiError::InternalEthError)?;
        self.spawn_with_state_at_block(at, move |this, mut db| {
            let _permit = permit;
            let initial = request.as_ref().access_list.clone().unwrap_or_default();
            let (evm_env, mut tx_env) = this.prepare_call_env(
                evm_env,
                request,
                &mut db,
                EvmOverrides::state(state_override),
            )?;
            let mut access_list = AccessListInspector::new(initial).into_access_list();
            let mut evm = this.evm_config().evm_with_env_and_inspector(
                &mut db,
                evm_env,
                AccessListInspector::default(),
            );

            for _ in 0..MAX_ACCESS_LIST_RUNS {
                if is_cancelled() {
                    return Err(EthApiError::InternalEthError.into());
                }
                tx_env.set_access_list(access_list.clone());
                *evm.inspector_mut() = AccessListInspector::new(access_list.clone());
                let result = evm.transact(tx_env.clone())?;
                let traced = extend_access_list(
                    core::mem::take(evm.inspector_mut()),
                    &access_list,
                    &result.state,
                    evm.precompiles(),
                );
                if traced == access_list {
                    let gas_used = result.result.tx_gas_used();
                    let error =
                        Self::Error::ensure_success(result.result).err().map(|e| e.to_string());
                    return Ok(AccessListResult {
                        access_list,
                        gas_used: U256::from(gas_used),
                        error,
                    });
                }
                access_list = traced;
            }

            Err(BaseEthApiError::AccessListUnstable(MAX_ACCESS_LIST_RUNS))
        })
        .await
    }
}

impl<N, Rpc> BaseEthApi<N, Rpc>
where
    N: RpcNodeCore<Provider: ChainSpecProvider<ChainSpec = BaseChainSpec>>,
    Rpc: RpcConvert<Primitives = N::Primitives>,
{
    /// Builds the database shared by every block of one `eth_simulateV1` request.
    ///
    /// The cumulative change set is only kept when simulated blocks compute state roots. Without
    /// them, nothing reads it, and the withdrawals root would rehash every earlier block's storage
    /// writes in each block only to discard the result. Writes stay visible to later blocks
    /// through the state cache either way.
    pub fn simulate_db<DB: Database>(&self, database: DB) -> State<DB> {
        State::builder()
            .with_database(database)
            .with_bundle_update_if(self.inner.eth_api.compute_state_root_for_eth_simulate())
            .build()
    }

    /// Returns the `L2ToL1MessagePasser` storage root after a block simulated on `db` without
    /// state roots, which is the post-Isthmus `withdrawalsRoot`.
    ///
    /// A passer unchanged since `last_passer`, its cache entry after the previous simulated block,
    /// keeps a post-Isthmus parent's root, so blocks that do not touch it hash nothing. Storage
    /// the cache fully knows, such as one replaced by a `state` override, is rooted over its
    /// cached slots alone. Other changes are layered over the trie of the base block, `depth`
    /// blocks below the head, which as for `eth_getProof` must be within the proof window. Each
    /// block with a modified passer spends its cached slot count from `slots_left`.
    pub fn simulated_withdrawals_root<DB>(
        &self,
        db: &State<DB>,
        last_passer: &mut Option<CacheAccount>,
        slots_left: &mut usize,
        parent: &SealedHeader<Header>,
        state: &impl StorageRootProvider,
        depth: u64,
    ) -> Result<B256, EthApiError> {
        let passer = Predeploys::L2_TO_L1_MESSAGE_PASSER;
        let changed =
            db.cache.accounts.get(&passer).filter(|cached| !cached.status.is_not_modified());
        let storage =
            changed.and_then(|cached| cached.account.as_ref()).map(|account| &account.storage);
        *slots_left = slots_left
            .checked_sub(storage.map_or(0, |storage| storage.len()))
            .ok_or_else(|| EthApiError::other(EthSimulateError::GasLimitReached))?;
        if changed == last_passer.as_ref()
            && self
                .provider()
                .chain_spec()
                .is_feature_active_at_timestamp(BaseFeature::L2ToL1MessageRoot, parent.timestamp())
            && let Some(root) = parent.withdrawals_root()
        {
            return Ok(root);
        }
        *last_passer = changed.cloned();
        if changed.is_some_and(|cached| cached.status.is_storage_known()) {
            return Ok(storage_root_unhashed(
                storage
                    .into_iter()
                    .flatten()
                    .filter(|(_, value)| !value.is_zero())
                    .map(|(slot, value)| (B256::from(*slot), *value)),
            ));
        }
        if depth > self.inner.eth_api.eth_proof_window() {
            return Err(EthApiError::ExceedsMaxProofWindow);
        }
        Ok(state.storage_root(
            passer,
            storage.map(HashedStorage::from_plain_storage).unwrap_or_default(),
        )?)
    }

    /// Layers `forecast`'s pre-execution transition state beneath `overrides`.
    pub fn forecast_overrides<DB: Database + core::fmt::Debug>(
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
            let overrides = this.forecast_overrides(
                forecast,
                StateProviderDatabase::new((&state).into_evm_state_provider()),
                overrides,
            )?;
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
    /// Mirrors Reth's default with the scheduled pending forecast, and lets the request's `code`
    /// overrides replace precompiles.
    ///
    /// Only the request's own overrides replace precompiles: the forecast plants the Everest
    /// system-account stub at the nonce manager, which must stay a precompile as it does in the
    /// next block. Tracing (`debug_traceCall`, `trace_call`) keeps Reth's default
    /// `spawn_with_call_at`, whose EVM is built by `Trace::inspect` without the request's
    /// overrides, so a traced call still dispatches to the native precompile.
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
                let code_overrides = CodeOverriddenPrecompiles::new(overrides.state.as_ref());
                let overrides = this.forecast_overrides(forecast, &mut db, overrides)?;
                let (evm_env, tx_env) =
                    this.prepare_call_env(evm_env, request, &mut db, overrides)?;
                let mut evm = this.evm_config().evm_with_env(&mut db, evm_env);
                code_overrides.disable(evm.precompiles_mut());
                evm.transact(tx_env).map_err(Self::Error::from_evm_err)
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
    use std::{sync::Arc, time::Duration};

    use alloy_consensus::Header;
    use alloy_evm::precompiles::{DynPrecompile, PrecompileInput};
    use alloy_primitives::{Bytes, address};
    use alloy_rpc_types_eth::state::AccountOverride;
    use base_common_chains::BaseUpgrade;
    use base_common_consensus::BasePrimitives;
    use base_common_precompiles::{BasePrecompiles, NonceManagerStorage};
    use base_common_rpc_types::{BaseRpcTypes, BaseTransactionRequest};
    use base_execution_chainspec::BaseChainSpecBuilder;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_txpool::BasePooledTransaction;
    use jsonrpsee_types::ErrorObjectOwned;
    use reth_chainspec::ForkCondition;
    use reth_network_api::noop::NoopNetwork;
    use reth_provider::test_utils::MockEthProvider;
    use reth_rpc::EthApi;
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::node::RpcNodeCoreAdapter;
    use reth_transaction_pool::noop::NoopTransactionPool;
    use revm::{
        DatabaseCommit,
        database::{EmptyDB, states::bundle_state::BundleRetention},
        precompile::{PrecompileOutput, Precompiles},
        primitives::{Address, AddressMap},
        state::{Account, AccountInfo, EvmStorageSlot, TransactionId},
    };
    use tokio::time::timeout;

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
        test_api_with_state_roots(false)
    }

    /// Builds [`test_api`] with `eth_simulateV1` state roots enabled or disabled.
    fn test_api_with_state_roots(enabled: bool) -> BaseEthApi<TestNode, TestRpcConvert> {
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
        .compute_state_root_for_eth_simulate(enabled)
        .build_inner();
        BaseEthApi::new(inner, None, U256::ZERO, base_time)
    }

    #[tokio::test]
    async fn create_access_list_waits_for_one_blocking_io_permit() {
        let api = test_api();
        let semaphore = api.blocking_io_task_guard();
        let capacity = semaphore.available_permits();
        let mut held = semaphore.try_acquire_many(capacity.try_into().unwrap()).unwrap();
        let env = api.evm_config().evm_env(&Header::default()).unwrap();
        let request = BaseTransactionRequest::default().to(Address::with_last_byte(0xaa));
        let call = api.create_access_list_with(env, BlockId::latest(), request, None);
        tokio::pin!(call);
        assert!(futures::poll!(&mut call).is_pending());

        // Tokio assigns the released permit to the queued waiter before it is polled again.
        drop(held.split(1).unwrap());
        assert!(semaphore.try_acquire().is_err(), "access list did not queue for a permit");
        let result = timeout(Duration::from_secs(5), call).await.unwrap().unwrap();
        assert_eq!(result.error, None);
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[test]
    fn cancelled_access_list_keeps_permit_until_worker_exits() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let api = test_api();
            let semaphore = api.blocking_io_task_guard();
            let capacity = semaphore.available_permits();
            // Keep the worker queued so cancellation cannot race with completion.
            let (release, wait) = tokio::sync::oneshot::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || wait.blocking_recv());
            let env = api.evm_config().evm_env(&Header::default()).unwrap();
            let mut call = Box::pin(api.create_access_list_with(
                env,
                BlockId::latest(),
                Default::default(),
                None,
            ));
            assert!(futures::poll!(&mut call).is_pending());
            drop(call);
            assert_eq!(semaphore.available_permits(), capacity - 1);
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            let all = semaphore.acquire_many(capacity.try_into().unwrap());
            let _permits = timeout(Duration::from_secs(5), all).await.unwrap().unwrap();
        });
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

    /// Commits a write of `value` to `slot` of `address`, then closes the simulated block.
    fn write_and_end_block(db: &mut State<EmptyDB>, address: Address, slot: U256, value: U256) {
        db.load_cache_account(address).unwrap();
        // A nonce keeps the touched account non-empty, so it is not cleared as empty.
        let mut changed = Account::from(AccountInfo { nonce: 1, ..Default::default() });
        changed.mark_touch();
        changed
            .storage
            .insert(slot, EvmStorageSlot::new_changed(U256::ZERO, value, TransactionId::ZERO));
        db.commit(AddressMap::from_iter([(address, changed)]));
        db.merge_transitions(BundleRetention::Reverts);
    }

    #[test]
    fn simulate_db_skips_change_set_without_state_roots() {
        let mut db = test_api().simulate_db(EmptyDB::default());
        let address = Address::repeat_byte(0x42);
        write_and_end_block(&mut db, address, U256::from(1), U256::from(0x2a));
        write_and_end_block(&mut db, address, U256::from(2), U256::from(0x2b));

        assert!(db.bundle_state.state.is_empty(), "no change set accumulates across blocks");
        assert_eq!(db.storage(address, U256::from(1)).unwrap(), U256::from(0x2a));
        assert_eq!(db.storage(address, U256::from(2)).unwrap(), U256::from(0x2b));
    }

    #[test]
    fn simulate_db_keeps_change_set_with_state_roots() {
        let mut db = test_api_with_state_roots(true).simulate_db(EmptyDB::default());
        let address = Address::repeat_byte(0x42);
        write_and_end_block(&mut db, address, U256::from(1), U256::from(0x2a));
        write_and_end_block(&mut db, address, U256::from(2), U256::from(0x2b));

        let storage =
            &db.bundle_state.account(&address).expect("change set holds the account").storage;
        assert_eq!(storage[&U256::from(1)].present_value, U256::from(0x2a));
        assert_eq!(storage[&U256::from(2)].present_value, U256::from(0x2b));
    }
}
