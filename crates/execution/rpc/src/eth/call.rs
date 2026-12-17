use alloy_consensus::{BlockHeader, Header, TxReceipt, proofs::storage_root_unhashed};
use alloy_eips::eip2930::AccessList;
use alloy_primitives::{B256, U256};
use alloy_rpc_types_eth::{
    AccessListResult, BlockId, BlockOverrides,
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::{EvmOverrides, StateOverride},
};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{BaseBlock, BasePrimitives, BaseReceipt, Predeploys};
use base_execution_chainspec::BaseChainSpec;
use base_execution_consensus::calculate_receipt_root_no_memo;
use base_execution_evm::{BaseNextBlockEnvAttributes, BasePendingForecast};
use evm2::{
    TxResultExt,
    evm::{AccountStorageCache, CacheDB, Db},
};
use evm2_inspectors::access_list::AccessListInspector;
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_errors::RethError;
use reth_evm::{
    BundleState, ConfigureEvm, Database, Evm, EvmEnv, EvmEnvFor, EvmTypesFor, TransactionEnvMut,
    TxResultWithStateFor, database::StateProviderDatabase,
};
use reth_execution_types::BundleSource;
use reth_primitives_traits::{RecoveredBlock, SealedBlock, SealedHeader};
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
    cache::db::{apply_block_overrides, apply_state_overrides_with_state},
    error::{AsEthApiError, FromEthApiError},
    simulate::{self, EthSimulateError, SimulatedState},
};
use reth_storage_api::{BlockNumReader, StateProvider, StorageRootProvider};
use reth_tasks::{CancelOnDrop, cancel::is_cancelled};
use reth_trie_common::HashedStorage;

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
    results: &mut [TxResultExt<H>],
    chain_spec: &BaseChainSpec,
) -> reth_evm::execute::BlockBuilderOutcome<BasePrimitives> {
    for call in results.iter_mut() {
        if call.status {
            call.logs.iter_mut().for_each(EthTransfer::unmark_log);
        }
    }

    let has_transfer_logs = result
        .execution_result
        .receipts
        .iter()
        .any(|receipt| receipt.logs().iter().any(EthTransfer::is_marked_log));
    if !has_transfer_logs {
        return result;
    }

    // Receipts without the transfer logs, for the header fields below.
    let mut stripped_receipts = result.execution_result.receipts.clone();
    for receipt in &mut stripped_receipts {
        if let BaseReceipt::Eip8141(frame) = receipt {
            let mut payload = frame.payload().clone();
            for nested in &mut payload.frame_receipts {
                nested.logs.retain(|log| !EthTransfer::is_marked_log(log));
            }
            *frame = payload.into();
        } else {
            receipt.as_receipt_mut().logs.retain(|log| !EthTransfer::is_marked_log(log));
        }
    }

    let timestamp = result.block.header().timestamp();
    let (block, senders) = result.block.split();
    let (mut header, body) = <BaseBlock as reth_primitives_traits::Block>::split(block);
    header.receipts_root =
        calculate_receipt_root_no_memo(&stripped_receipts, chain_spec, timestamp);
    header.logs_bloom = alloy_primitives::logs_bloom(
        stripped_receipts.iter().flat_map(|receipt| receipt.logs().iter()),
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
/// that run had attached.
///
/// The inspector drops listed entries of the sender, recipient and precompiles even when the run
/// reads their storage, so the listed slots are kept, like geth does. The list then only grows
/// from run to run, and a run that adds nothing marks it stable.
fn extend_access_list(inspector: AccessListInspector, listed: &AccessList) -> AccessList {
    let kept: Vec<_> = listed
        .iter()
        .filter(|item| {
            !item.storage_keys.is_empty() || !inspector.excluded().contains(&item.address)
        })
        .cloned()
        .collect();
    let mut items = inspector.into_access_list().0;
    items.extend(kept);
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
            let state_provider = db.db.into_inner().into_inner().0;
            let (mut db, mut simulation_state) = this.simulate_db(StateProviderDatabase::new(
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
                evm_env.version_mut().features.remove(evm2::EvmFeatures::EIP3607);

                // EIP-7825's transaction gas cap is only active with Amsterdam's
                // regular/state-gas accounting, and only in validation mode. Without
                // validation the whole gas limit is execution gas.
                if !validation || !evm_env.version().feature(evm2::EvmFeatures::EIP8037) {
                    evm_env.version_mut().tx_gas_limit_cap = u64::MAX;
                }
                // The EIP-8037 total transaction gas cap applies in neither mode, see
                // <https://github.com/ethereum/execution-apis/blob/main/docs-api/docs/ethsimulatev1-notes.mdx>.
                evm_env.version_mut().tx_total_gas_cap = u64::MAX;

                if !validation {
                    // If not explicitly required, we disable nonce check <https://github.com/paradigmxyz/reth/issues/16108>
                    evm_env.version_mut().features.remove(evm2::EvmFeatures::NONCE_CHECK);
                    evm_env.version_mut().features.remove(evm2::EvmFeatures::BASE_FEE_CHECK);
                    // Base gas-limit billing only applies to validated simulations.
                    evm_env.version_mut().features.remove(evm2::EvmFeatures::FEE_CHARGE);
                    evm_env.block_env_mut().basefee = U256::ZERO;
                    // The spec zeroes the blob base fee without validation, so a default
                    // `maxFeePerBlobGas` of 0 passes the cap check and no blob fee is charged.
                    evm_env.block_env_mut().blob_basefee = U256::ZERO;
                }

                // Set prevrandao to zero for simulated blocks by default,
                // matching spec behavior where MixDigest is zero-initialized.
                // If user provides an override, it will be applied by apply_block_overrides.
                evm_env.block_env_mut().prevrandao = U256::ZERO;
                if !this
                    .provider()
                    .chain_spec()
                    .is_paris_active_at_block(evm_env.block_env().number.to())
                {
                    evm_env.block_env_mut().difficulty = parent.difficulty();
                }

                if let Some(block_overrides) = block_overrides {
                    // ensure we don't allow uncapped gas limit per block
                    if let Some(gas_limit_override) = block_overrides.gas_limit
                        && gas_limit_override > evm_env.block_env().gas_limit.to::<u64>()
                        && gas_limit_override > this.call_gas_limit()
                    {
                        return Err(EthApiError::other(EthSimulateError::GasLimitReached).into());
                    }
                    apply_block_overrides(block_overrides, &mut db, &mut evm_env);
                }
                if let Some(mut overrides) = state_overrides.clone() {
                    // A state diff on an account made empty by its override starts a fresh
                    // storage lifetime. Apply the replacement to both execution and root inputs.
                    for (address, change) in &mut overrides {
                        if change.state.is_some() || change.state_diff.is_none() {
                            continue;
                        }
                        let info = db
                            .get_account(address)
                            .map_err(RethError::other)
                            .map_err(Self::Error::from_eth_err)?
                            .unwrap_or_default();
                        if change.nonce.unwrap_or(info.nonce) == 0
                            && change.balance.unwrap_or(info.balance).is_zero()
                            && change
                                .code
                                .as_ref()
                                .map_or_else(|| info.is_empty_code_hash(), |code| code.is_empty())
                        {
                            change.state = change.state_diff.take();
                        }
                    }
                    let mut changes = simulation_state.as_ref().map(|_| BundleState::default());
                    apply_state_overrides_with_state(overrides, &mut db, changes.as_mut())
                        .map_err(Self::Error::from_eth_err)?;
                    if let Some(simulation_state) = simulation_state.as_mut()
                        && let Some(changes) = changes
                    {
                        simulation_state
                            .extend(&state_provider, &changes)
                            .map_err(Self::Error::from_eth_err)?;
                    }
                }

                let chain_id = evm_env.chain_id();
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

                let mut evm = this.evm_config().evm_with_env(&mut db, evm_env.clone());
                if let Some(overrides) = state_overrides.as_ref() {
                    simulate::apply_precompile_overrides(overrides, &mut evm)
                        .map_err(|e| Self::Error::from_eth_err(EthApiError::other(e)))?;
                }
                let mask = CodeOverriddenPrecompiles::new(state_overrides.as_ref());
                if trace_transfers || !mask.is_empty() {
                    evm.set_inspector((
                        mask,
                        trace_transfers.then(CommittedTransferInspector::default),
                    ));
                }
                let builder = this.evm_config().create_block_builder(evm, evm_env, &parent, ctx);
                let (result, mut results) = simulate::execute_transactions(
                    builder,
                    &*state_provider,
                    calls,
                    &mut remaining_call_gas_limit,
                    chain_id,
                    simulation_state.as_mut(),
                    this.converter(),
                    |call, db| this.simulate_call_nonce(call, db),
                )
                .map_err(map_err)?;

                db.commit_source(&BundleSource(&result.execution_state));
                let result = if trace_transfers {
                    split_transfer_logs(result, &mut results, &chain_spec)
                } else {
                    result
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
                db.insert_block_hash(
                    &U256::from(simulated_header.number()),
                    &simulated_header.hash(),
                );
                parent = simulated_header;

                let block = simulate::build_simulated_block::<
                    BaseEthApiError,
                    Rpc,
                    EvmTypesFor<Self::Evm>,
                >(
                    block, results, return_full_transactions.into(), this.converter()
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
            let chain_id = evm_env.chain_id();
            let mut evm = this.evm_config().evm_with_env(&mut db, evm_env);
            for _ in 0..MAX_ACCESS_LIST_RUNS {
                if is_cancelled() {
                    return Err(EthApiError::InternalEthError.into());
                }
                tx_env.inner_mut().set_access_list(access_list.clone());
                let inspector = AccessListInspector::new(access_list.clone())
                    .with_excluded_from_tx(tx_env.inner(), chain_id);
                let (inspector, result) = evm
                    .transact_with_inspector(&tx_env, inspector)
                    .map_err(<BaseEthApiError as FromEvmError<N::Evm>>::from_evm_err)?;
                let traced = extend_access_list(inspector, &access_list);
                if traced == access_list {
                    let gas_used = result.result.tx_gas_used();
                    let error = <BaseEthApiError as FromEvmError<N::Evm>>::ensure_success::<
                        EvmTypesFor<Self::Evm>,
                    >(result.result)
                    .err()
                    .map(|e| e.to_string());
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
    pub fn simulate_db<DB: Database>(
        &self,
        database: DB,
    ) -> (CacheDB<Db<DB>>, Option<SimulatedState>) {
        (
            CacheDB::new(Db::new(database)),
            self.inner.eth_api.compute_state_root_for_eth_simulate().then(SimulatedState::default),
        )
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
        db: &CacheDB<DB>,
        last_passer: &mut Option<AccountStorageCache>,
        slots_left: &mut usize,
        parent: &SealedHeader<Header>,
        state: &impl StorageRootProvider,
        depth: u64,
    ) -> Result<B256, EthApiError> {
        let passer = Predeploys::L2_TO_L1_MESSAGE_PASSER;
        let changed = db.cache.storage.get(&passer);
        let storage = changed.map(|cached| &cached.slots);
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
        if changed.is_some_and(|cached| cached.wiped) {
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
    /// Only the request's own overrides replace precompiles.
    /// Tracing (`debug_traceCall`, `trace_call`) keeps Reth's default
    /// `spawn_with_call_at`, whose EVM is built by `Trace::inspect` without the request's
    /// overrides, so a traced call still dispatches to the native precompile.
    async fn transact_call_at(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        at: BlockId,
        overrides: EvmOverrides,
    ) -> Result<TxResultWithStateFor<Self::Evm>, Self::Error> {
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
                if !code_overrides.is_empty() {
                    evm.set_inspector(code_overrides);
                }
                evm.transact(&tx_env)
                    .map_err(<BaseEthApiError as FromEvmError<N::Evm>>::from_evm_err)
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
    use std::{sync::Arc, time::Duration};

    use alloy_consensus::Header;
    use alloy_primitives::Address;
    use base_common_chains::BaseUpgrade;
    use base_common_consensus::BasePrimitives;
    use base_common_rpc_types::{BaseRpcTypes, BaseTransactionRequest};
    use base_execution_chainspec::BaseChainSpecBuilder;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_txpool::BasePooledTransaction;
    use evm2::evm::EmptyDB;
    use reth_chainspec::ForkCondition;
    use reth_network_api::noop::NoopNetwork;
    use reth_provider::test_utils::MockEthProvider;
    use reth_rpc::EthApi;
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::node::RpcNodeCoreAdapter;
    use reth_transaction_pool::noop::NoopTransactionPool;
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

    #[test]
    fn simulation_retains_storage_across_blocks_and_only_tracks_roots_on_request() {
        for enabled in [false, true] {
            let (mut db, state) =
                test_api_with_state_roots(enabled).simulate_db(EmptyDB::default());
            let address = Address::repeat_byte(0x42);
            for slot in 1..=2 {
                let changes = BundleState::builder(1..=1)
                    .state_address(address)
                    .state_present_account_info(address, evm2::AccountInfo::default().with_nonce(1))
                    .state_storage(
                        address,
                        [(U256::from(slot), (U256::ZERO, U256::from(slot + 41)))]
                            .into_iter()
                            .collect(),
                    )
                    .build();
                db.commit_source(&BundleSource(&changes));
            }
            assert_eq!(state.is_some(), enabled);
            for slot in 1..=2 {
                assert_eq!(
                    Database::get_storage(&mut db, &address, &U256::from(slot)).unwrap(),
                    U256::from(slot + 41)
                );
            }
        }
    }
}
