use std::collections::BTreeMap;

use alloy_consensus::BlockHeader;
use alloy_evm::{
    env::BlockEnvironment,
    overrides::{OverrideBlockHashes, apply_block_overrides, apply_state_overrides},
};
use alloy_primitives::{
    Address, B256, BlockNumber, Bytes, StorageKey, StorageValue, U256, keccak256, map::B256Map,
};
use alloy_rpc_types_eth::{
    AccessListResult, BlockId, BlockOverrides,
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::{EvmOverrides, StateOverride},
};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::Predeploys;
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::{BaseNextBlockEnvAttributes, BasePendingForecast};
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_errors::RethError;
use reth_evm::{ConfigureEvm, Evm, HaltReasonFor, execute::BlockBuilder};
use reth_primitives_traits::{Account, Bytecode, SealedHeader};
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
use reth_storage_api::{
    AccountReader, BlockHashReader, BytecodeReader, HashedPostStateProvider, StateProofProvider,
    StateProvider, StateRootProvider, StorageRootProvider, errors::ProviderResult,
};
use reth_tasks::CancelOnDrop;
use reth_trie_common::{
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState, HashedStorage,
    MultiProof, MultiProofTargets, MultiProofTargetsV2, StorageMultiProof, StorageProof, TrieInput,
    root::storage_root_unsorted, updates::TrieUpdates,
};
use revm::{
    Database,
    context::Block,
    context_interface::{Cfg, result::ResultAndState},
    database::BundleState,
};
use revm_inspectors::transfer::TransferInspector;

use crate::{BaseEthApi, BaseEthApiError, eth::RpcNodeCore};

/// Rejects base fees that the execution environment cannot represent.
fn ensure_base_fee_fits(overrides: Option<&BlockOverrides>) -> Result<(), EthApiError> {
    if overrides.and_then(|block| block.base_fee).is_some_and(|fee| fee > U256::from(u64::MAX)) {
        return Err(EthApiError::InvalidParams("baseFeePerGas exceeds u64::MAX".into()));
    }
    Ok(())
}

/// Returns the `L2ToL1MessagePasser` storage slots a `stateOverrides` entry installs, in hashed
/// form, or `None` when `overrides` does not replace that account's storage.
///
/// An `eth_simulateV1` `stateOverrides` entry with `state` set replaces the account's whole
/// storage: `apply_state_overrides` destroys the account and re-inserts only the listed slots. The
/// pre-wipe trie therefore no longer applies, and only these slots plus anything written afterwards
/// exist. The bundle state spans the whole request, so once an entry replaces the storage every
/// later simulated block still has the pre-wipe trie destroyed; the caller keeps this set.
fn wiped_message_passer_slots(overrides: Option<&StateOverride>) -> Option<B256Map<U256>> {
    Some(
        overrides?
            .get(&Predeploys::L2_TO_L1_MESSAGE_PASSER)?
            .state
            .as_ref()?
            .iter()
            .map(|(slot, value)| (keccak256(*slot), U256::from_be_bytes(value.0)))
            .filter(|(_, value)| !value.is_zero())
            .collect(),
    )
}

/// Layers executed storage writes over `slots`, dropping entries cleared back to zero.
fn apply_executed_slots(slots: &mut B256Map<U256>, executed: HashedStorage) {
    for (slot, value) in executed.storage {
        if value.is_zero() {
            slots.remove(&slot);
        } else {
            slots.insert(slot, value);
        }
    }
}

/// State provider adapter for `eth_simulateV1` when full state root computation is disabled.
///
/// Leaves [`StateRootProvider`] and [`HashedPostStateProvider`] as no-ops (so `state_root` stays
/// zero without hashing the full post-state) while delegating [`StorageRootProvider`] to the
/// underlying provider so post-Isthmus block assembly computes the `L2ToL1MessagePasser` storage
/// root for `withdrawals_root`.
///
/// When `base_withdrawals_root` is set (the base block is already post-Isthmus and state is pinned
/// to that block's hash), unchanged `L2ToL1MessagePasser` storage reuses it instead of walking the
/// trie. When `wiped_slots` is set, a `stateOverrides` entry replaced the whole storage, so only
/// those slots and later writes contribute and `inner`'s pre-wipe trie must be ignored.
#[derive(Debug)]
pub struct SimulateStateProvider<P> {
    inner: P,
    base_withdrawals_root: Option<B256>,
    replaced_passer_storage: Option<B256Map<U256>>,
}

impl<P> SimulateStateProvider<P> {
    /// Wraps `inner`, reusing `base_withdrawals_root` for unmodified `L2ToL1MessagePasser` storage
    /// and building the root from `replaced_passer_storage` when a state override replaced it.
    pub const fn new(
        inner: P,
        base_withdrawals_root: Option<B256>,
        replaced_passer_storage: Option<B256Map<U256>>,
    ) -> Self {
        Self { inner, base_withdrawals_root, replaced_passer_storage }
    }
}

impl<P: BlockHashReader> BlockHashReader for SimulateStateProvider<P> {
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        self.inner.block_hash(number)
    }

    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        self.inner.canonical_hashes_range(start, end)
    }
}

impl<P: AccountReader> AccountReader for SimulateStateProvider<P> {
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        self.inner.basic_account(address)
    }
}

impl<P: BytecodeReader> BytecodeReader for SimulateStateProvider<P> {
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        self.inner.bytecode_by_hash(code_hash)
    }
}

impl<P> StateRootProvider for SimulateStateProvider<P> {
    fn state_root(&self, _hashed_state: HashedPostState) -> ProviderResult<B256> {
        Ok(B256::ZERO)
    }

    fn state_root_from_nodes(&self, _input: TrieInput) -> ProviderResult<B256> {
        Ok(B256::ZERO)
    }

    fn state_root_with_updates(
        &self,
        _hashed_state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Ok((B256::ZERO, TrieUpdates::default()))
    }

    fn state_root_from_nodes_with_updates(
        &self,
        _input: TrieInput,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        Ok((B256::ZERO, TrieUpdates::default()))
    }
}

impl<P> HashedPostStateProvider for SimulateStateProvider<P> {
    fn hashed_post_state(&self, _bundle_state: &BundleState) -> ProviderResult<HashedPostState> {
        Ok(HashedPostState::default())
    }
}

impl<P: StorageRootProvider> StorageRootProvider for SimulateStateProvider<P> {
    fn storage_root(
        &self,
        address: Address,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<B256> {
        if address == Predeploys::L2_TO_L1_MESSAGE_PASSER {
            if let Some(replaced) = &self.replaced_passer_storage {
                // The override replaced the whole storage, so `inner` still holds the pre-wipe trie
                // and only these slots plus later writes may contribute.
                let mut slots = replaced.clone();
                apply_executed_slots(&mut slots, hashed_storage);
                return Ok(storage_root_unsorted(slots));
            }
            if hashed_storage.is_empty()
                && let Some(root) = self.base_withdrawals_root
            {
                return Ok(root);
            }
        }
        self.inner.storage_root(address, hashed_storage)
    }

    fn storage_proof(
        &self,
        address: Address,
        slot: B256,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        self.inner.storage_proof(address, slot, hashed_storage)
    }

    fn storage_multiproof(
        &self,
        address: Address,
        slots: &[B256],
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        self.inner.storage_multiproof(address, slots, hashed_storage)
    }
}

impl<P: StateProofProvider> StateProofProvider for SimulateStateProvider<P> {
    fn proof(
        &self,
        input: TrieInput,
        address: Address,
        slots: &[B256],
    ) -> ProviderResult<AccountProof> {
        self.inner.proof(input, address, slots)
    }

    fn multiproof(
        &self,
        input: TrieInput,
        targets: MultiProofTargets,
    ) -> ProviderResult<MultiProof> {
        self.inner.multiproof(input, targets)
    }

    fn multiproof_v2(
        &self,
        targets: MultiProofTargetsV2,
        requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2> {
        self.inner.multiproof_v2(targets, requires_masks)
    }

    fn witness(
        &self,
        input: TrieInput,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        self.inner.witness(input, target, mode)
    }
}

impl<P: StateProvider> StateProvider for SimulateStateProvider<P> {
    fn storage(
        &self,
        account: Address,
        storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        self.inner.storage(account, storage_key)
    }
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
            let block_is_pending = block.is_pending();
            let base_withdrawals_root = (!block_is_pending
                && chain_spec.is_feature_active_at_timestamp(
                    BaseFeature::L2ToL1MessageRoot,
                    parent.timestamp(),
                ))
            .then(|| parent.withdrawals_root().filter(|root| !root.is_zero()))
            .flatten();
            // An `eth_simulateV1` `stateOverrides` entry with `state` set replaces the account's
            // whole storage. `apply_state_overrides` then destroys `L2ToL1MessagePasser` and only
            // the slots re-inserted by the override remain, so every slot in the execution bundle
            // was written after the wipe. Before that first block the state is untouched.
            let compute_state_root = this.compute_state_root_for_eth_simulate();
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
            // The request shares one database across simulated blocks, so a `stateOverrides` entry
            // that replaces `L2ToL1MessagePasser` storage keeps applying to every later block.
            let mut replaced_passer_storage: Option<B256Map<U256>> = None;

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
                // A `stateOverrides` entry with `state` set replaces the account's whole storage, so
                // only slots re-inserted after that wipe exist and the pre-wipe trie must be ignored.
                // The state is shared across the request, so the replacement outlives the block that
                // made it: later blocks keep the wiped storage and only add their own slots.
                if let Some(replaced) = wiped_message_passer_slots(state_overrides.as_ref()) {
                    let merged = replaced_passer_storage.get_or_insert_default();
                    for (slot, value) in replaced {
                        if value.is_zero() {
                            merged.remove(&slot);
                        } else {
                            merged.insert(slot, value);
                        }
                    }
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
                let simulate_state_provider = SimulateStateProvider::new(
                    &state_provider,
                    base_withdrawals_root,
                    replaced_passer_storage.clone(),
                );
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

                    if compute_state_root {
                        simulate::execute_transactions(
                            builder,
                            &state_provider,
                            calls,
                            &mut remaining_call_gas_limit,
                            chain_id,
                            true,
                            this.converter(),
                        )
                    } else {
                        simulate::execute_transactions(
                            builder,
                            &simulate_state_provider,
                            calls,
                            &mut remaining_call_gas_limit,
                            chain_id,
                            true,
                            this.converter(),
                        )
                    }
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

                    if compute_state_root {
                        simulate::execute_transactions(
                            builder,
                            &state_provider,
                            calls,
                            &mut remaining_call_gas_limit,
                            chain_id,
                            true,
                            this.converter(),
                        )
                    } else {
                        simulate::execute_transactions(
                            builder,
                            &simulate_state_provider,
                            calls,
                            &mut remaining_call_gas_limit,
                            chain_id,
                            true,
                            this.converter(),
                        )
                    }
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
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use alloy_consensus::{
        Block, BlockBody, EMPTY_ROOT_HASH, Header, constants::EMPTY_WITHDRAWALS,
    };
    use alloy_primitives::{B256, U256, bytes, map::B256HashMap};
    use alloy_rpc_types_eth::state::AccountOverride;
    use base_common_chains::BaseUpgrade;
    use base_common_consensus::BasePrimitives;
    use base_common_rpc_types::{BaseRpcTypes, BaseTransactionRequest};
    use base_execution_chainspec::BaseChainSpecBuilder;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_txpool::BasePooledTransaction;
    use reth_chainspec::ForkCondition;
    use reth_network_api::noop::NoopNetwork;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_rpc::EthApi;
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::node::RpcNodeCoreAdapter;
    use reth_transaction_pool::noop::NoopTransactionPool;
    use reth_trie_common::root::storage_root_unhashed;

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

    /// Hand-rolled double for external `reth_storage_api` traits (`automock` cannot mock foreign
    /// traits) so tests can assert whether state-root or storage-root delegation occurs.
    struct CountingRootProvider {
        storage_root_value: B256,
        storage_root_calls: AtomicUsize,
        state_root_calls: AtomicUsize,
        hashed_post_state_calls: AtomicUsize,
    }

    impl CountingRootProvider {
        fn new(storage_root_value: B256) -> Self {
            Self {
                storage_root_value,
                storage_root_calls: AtomicUsize::new(0),
                state_root_calls: AtomicUsize::new(0),
                hashed_post_state_calls: AtomicUsize::new(0),
            }
        }
    }

    impl StorageRootProvider for CountingRootProvider {
        fn storage_root(
            &self,
            _address: Address,
            _hashed_storage: HashedStorage,
        ) -> ProviderResult<B256> {
            self.storage_root_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.storage_root_value)
        }

        fn storage_proof(
            &self,
            _address: Address,
            slot: B256,
            _hashed_storage: HashedStorage,
        ) -> ProviderResult<StorageProof> {
            Ok(StorageProof::new(slot))
        }

        fn storage_multiproof(
            &self,
            _address: Address,
            _slots: &[B256],
            _hashed_storage: HashedStorage,
        ) -> ProviderResult<StorageMultiProof> {
            Ok(StorageMultiProof::empty())
        }
    }

    impl StateRootProvider for CountingRootProvider {
        fn state_root(&self, _hashed_state: HashedPostState) -> ProviderResult<B256> {
            self.state_root_calls.fetch_add(1, Ordering::Relaxed);
            Ok(B256::repeat_byte(0xaa))
        }

        fn state_root_from_nodes(&self, _input: TrieInput) -> ProviderResult<B256> {
            self.state_root_calls.fetch_add(1, Ordering::Relaxed);
            Ok(B256::repeat_byte(0xaa))
        }

        fn state_root_with_updates(
            &self,
            _hashed_state: HashedPostState,
        ) -> ProviderResult<(B256, TrieUpdates)> {
            self.state_root_calls.fetch_add(1, Ordering::Relaxed);
            Ok((B256::repeat_byte(0xaa), TrieUpdates::default()))
        }

        fn state_root_from_nodes_with_updates(
            &self,
            _input: TrieInput,
        ) -> ProviderResult<(B256, TrieUpdates)> {
            self.state_root_calls.fetch_add(1, Ordering::Relaxed);
            Ok((B256::repeat_byte(0xaa), TrieUpdates::default()))
        }
    }

    impl HashedPostStateProvider for CountingRootProvider {
        fn hashed_post_state(
            &self,
            _bundle_state: &BundleState,
        ) -> ProviderResult<HashedPostState> {
            self.hashed_post_state_calls.fetch_add(1, Ordering::Relaxed);
            Ok(HashedPostState::default())
        }
    }

    #[test]
    fn simulate_state_provider_skips_full_state_root_and_reuses_unchanged_withdrawals_root() {
        let base_root = B256::repeat_byte(0x11);
        let computed_root = B256::repeat_byte(0x22);
        let inner = CountingRootProvider::new(computed_root);
        let provider = SimulateStateProvider::new(&inner, Some(base_root), None);

        let (state_root, _) = provider.state_root_with_updates(HashedPostState::default()).unwrap();
        assert_eq!(state_root, B256::ZERO);
        assert!(provider.hashed_post_state(&BundleState::default()).unwrap().is_empty());
        assert_eq!(inner.state_root_calls.load(Ordering::Relaxed), 0);
        assert_eq!(inner.hashed_post_state_calls.load(Ordering::Relaxed), 0);

        // Unchanged L2ToL1MessagePasser storage reuses the base withdrawals root without a trie read.
        let reused = provider
            .storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, HashedStorage::default())
            .unwrap();
        assert_eq!(reused, base_root);
        assert_eq!(inner.storage_root_calls.load(Ordering::Relaxed), 0);

        // Non-empty storage updates delegate to the underlying provider.
        let updated_storage = HashedStorage::from_iter([(B256::repeat_byte(0x01), U256::from(1))]);
        let computed =
            provider.storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, updated_storage).unwrap();
        assert_eq!(computed, computed_root);
        assert_eq!(inner.storage_root_calls.load(Ordering::Relaxed), 1);

        // Other addresses always delegate even with empty updates.
        let other =
            provider.storage_root(Address::repeat_byte(0x99), HashedStorage::default()).unwrap();
        assert_eq!(other, computed_root);
        assert_eq!(inner.storage_root_calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn simulate_state_provider_delegates_when_base_withdrawals_root_absent() {
        let computed_root = B256::repeat_byte(0x33);
        let inner = CountingRootProvider::new(computed_root);
        let provider = SimulateStateProvider::new(&inner, None, None);

        let root = provider
            .storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, HashedStorage::default())
            .unwrap();
        assert_eq!(root, computed_root);
        assert_eq!(inner.storage_root_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn simulate_state_provider_answers_from_wiped_storage_root() {
        let base_root = B256::repeat_byte(0x11);
        let computed_root = B256::repeat_byte(0x22);
        let inner = CountingRootProvider::new(computed_root);
        let override_slot = keccak256(B256::with_last_byte(9));
        let override_value = U256::from(0xee);
        let provider = SimulateStateProvider::new(
            &inner,
            Some(base_root),
            Some(B256Map::from_iter([(override_slot, override_value)])),
        );
        let expected = storage_root_unhashed([(B256::with_last_byte(9), override_value)]);

        // A wiped account ignores every slot the underlying provider would still report.
        let wiped = provider
            .storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, HashedStorage::default())
            .unwrap();
        assert_eq!(wiped, expected);
        assert_ne!(wiped, base_root);

        // Slots written after the wipe land on top of the override's own slots.
        let write_slot = B256::with_last_byte(7);
        let write_value = U256::from(0x77);
        let after_write = provider
            .storage_root(
                Predeploys::L2_TO_L1_MESSAGE_PASSER,
                HashedStorage::from_iter([(keccak256(write_slot), write_value)]),
            )
            .unwrap();
        assert_eq!(
            after_write,
            storage_root_unhashed([
                (B256::with_last_byte(9), override_value),
                (write_slot, write_value)
            ])
        );
        assert_ne!(after_write, expected);

        // Clearing a post-wipe slot back to zero removes it from the trie.
        let cleared = provider
            .storage_root(
                Predeploys::L2_TO_L1_MESSAGE_PASSER,
                HashedStorage::from_iter([(override_slot, U256::ZERO)]),
            )
            .unwrap();
        assert_eq!(cleared, EMPTY_ROOT_HASH);

        // Neither branch consulted the pre-wipe trie.
        assert_eq!(inner.storage_root_calls.load(Ordering::Relaxed), 0);

        // Other addresses are untouched by the wipe.
        let other =
            provider.storage_root(Address::repeat_byte(0x99), HashedStorage::default()).unwrap();
        assert_eq!(other, computed_root);
        assert_eq!(inner.storage_root_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn wiped_message_passer_slots_track_the_override() {
        let address = Predeploys::L2_TO_L1_MESSAGE_PASSER;

        // Only `state` replaces storage; `state_diff`, other accounts and no override leave the
        // account's existing trie in place.
        let replace_all = StateOverride::from_iter([(
            address,
            AccountOverride { state: Some(B256HashMap::default()), ..Default::default() },
        )]);
        assert_eq!(wiped_message_passer_slots(Some(&replace_all)), Some(B256Map::default()));

        let unrelated = StateOverride::from_iter([(
            Address::repeat_byte(0x01),
            AccountOverride { state: Some(B256HashMap::default()), ..Default::default() },
        )]);
        assert_eq!(wiped_message_passer_slots(Some(&unrelated)), None);
        let diff_only = StateOverride::from_iter([(
            address,
            AccountOverride { state_diff: Some(B256HashMap::default()), ..Default::default() },
        )]);
        assert_eq!(wiped_message_passer_slots(Some(&diff_only)), None);
        assert_eq!(wiped_message_passer_slots(None), None);

        // Slots re-inserted by the override are hashed, and zero values never become leaves.
        let slots =
            [(B256::with_last_byte(1), U256::from(0xaa)), (B256::with_last_byte(2), U256::ZERO)];
        let described = StateOverride::from_iter([(
            address,
            AccountOverride {
                state: Some(
                    slots.iter().map(|(slot, value)| (*slot, B256::from(*value))).collect(),
                ),
                ..Default::default()
            },
        )]);
        assert_eq!(
            wiped_message_passer_slots(Some(&described)),
            Some(B256Map::from_iter([(keccak256(B256::with_last_byte(1)), U256::from(0xaa))]))
        );
    }

    fn test_api_with_provider(
        provider: TestProvider,
        chain_spec: BaseChainSpec,
    ) -> BaseEthApi<TestNode, TestRpcConvert> {
        let base_time = BaseTimeCache::default();
        let converter =
            RpcConverter::new(BaseReceiptConverter::new(provider.clone(), base_time.clone()))
                .with_mapper(BaseTxInfoMapper::new(provider.clone(), base_time.clone()));
        let inner = EthApi::builder(
            provider,
            NoopTransactionPool::new(),
            NoopNetwork::default(),
            BaseEvmConfig::base(Arc::new(chain_spec)),
        )
        .with_rpc_converter(converter)
        .build_inner();
        BaseEthApi::new(inner, None, U256::ZERO, base_time)
    }

    #[tokio::test]
    async fn simulate_v1_uses_post_isthmus_withdrawals_root_with_state_root_disabled() {
        let chain_spec = BaseChainSpecBuilder::base_mainnet().isthmus_activated().build();
        let parent_root = B256::repeat_byte(0x42);
        let parent_header = Header {
            number: 1,
            timestamp: 10,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1),
            withdrawals_root: Some(parent_root),
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        };
        let parent_sealed = SealedHeader::seal_slow(parent_header.clone());
        let parent_hash = parent_sealed.hash();

        let provider = MockEthProvider::<BasePrimitives>::new().with_chain_spec(chain_spec.clone());
        provider.add_block(parent_hash, Block::new(parent_header, BlockBody::default()));
        // Minimal stub at L2ToL1MessagePasser: PUSH1 0x01 PUSH1 0x01 SSTORE
        provider.add_account(
            Predeploys::L2_TO_L1_MESSAGE_PASSER,
            ExtendedAccount::new(1, U256::ZERO).with_bytecode(bytes!("6001600155")),
        );

        let api = test_api_with_provider(provider, chain_spec);
        assert!(!api.compute_state_root_for_eth_simulate());

        for trace_transfers in [false, true] {
            // Empty block reuses the post-Isthmus parent withdrawalsRoot while keeping stateRoot zero.
            let empty_blocks = api
                .simulate_v1(
                    SimulatePayload {
                        block_state_calls: vec![SimBlock::default()],
                        trace_transfers,
                        validation: false,
                        return_full_transactions: false,
                    },
                    Some(BlockId::latest()),
                )
                .await
                .expect("empty simulation succeeds");
            assert_eq!(empty_blocks[0].inner.header.withdrawals_root, Some(parent_root));
            assert_eq!(empty_blocks[0].inner.header.state_root, B256::ZERO);

            // Writing to L2ToL1MessagePasser delegates storage_root to the underlying provider
            // (MockEthProvider returns EMPTY_ROOT_HASH) instead of NoopProvider's zero hash.
            let write_tx = BaseTransactionRequest::default()
                .from(Address::repeat_byte(0xaa))
                .to(Predeploys::L2_TO_L1_MESSAGE_PASSER)
                .gas_limit(100_000);
            let write_blocks = api
                .simulate_v1(
                    SimulatePayload {
                        block_state_calls: vec![SimBlock {
                            calls: vec![write_tx],
                            ..Default::default()
                        }],
                        trace_transfers,
                        validation: false,
                        return_full_transactions: false,
                    },
                    Some(BlockId::latest()),
                )
                .await
                .expect("message passer write simulation succeeds");
            assert!(write_blocks[0].calls[0].status);
            assert_eq!(write_blocks[0].inner.header.withdrawals_root, Some(EMPTY_ROOT_HASH));
            assert_eq!(write_blocks[0].inner.header.state_root, B256::ZERO);
        }
    }

    /// Builds an API whose parent block is post-Isthmus and whose message passer already holds
    /// storage, so a replacement is distinguishable from the parent's own root.
    async fn api_with_occupied_message_passer(
        parent_root: B256,
    ) -> (BaseEthApi<TestNode, TestRpcConvert>, B256) {
        let chain_spec = BaseChainSpecBuilder::base_mainnet().isthmus_activated().build();
        let parent_header = Header {
            number: 1,
            timestamp: 10,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1),
            withdrawals_root: Some(parent_root),
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        };
        let parent_sealed = SealedHeader::seal_slow(parent_header.clone());
        let provider = MockEthProvider::<BasePrimitives>::new().with_chain_spec(chain_spec.clone());
        provider.add_block(parent_sealed.hash(), Block::new(parent_header, BlockBody::default()));
        // Minimal stub at L2ToL1MessagePasser: PUSH1 0x01 PUSH1 0x01 SSTORE
        provider.add_account(
            Predeploys::L2_TO_L1_MESSAGE_PASSER,
            ExtendedAccount::new(1, U256::ZERO).with_bytecode(bytes!("6001600155")),
        );
        let api = test_api_with_provider(provider, chain_spec);
        (api, parent_sealed.hash())
    }

    #[tokio::test]
    async fn simulate_v1_keeps_replaced_message_passer_storage_across_blocks() {
        let parent_root = B256::repeat_byte(0x42);
        let (api, parent_hash) = api_with_occupied_message_passer(parent_root).await;

        let wipe = StateOverride::from_iter([(
            Predeploys::L2_TO_L1_MESSAGE_PASSER,
            AccountOverride { state: Some(B256HashMap::default()), ..Default::default() },
        )]);
        let write_tx = BaseTransactionRequest::default()
            .from(Address::repeat_byte(0xaa))
            .to(Predeploys::L2_TO_L1_MESSAGE_PASSER)
            .gas_limit(100_000);

        for trace_transfers in [false, true] {
            let blocks = api
                .simulate_v1(
                    SimulatePayload {
                        block_state_calls: vec![
                            // Block 1 empties the predeploy's storage.
                            SimBlock { state_overrides: Some(wipe.clone()), ..Default::default() },
                            // Block 2 carries no override but must still see the wiped storage.
                            SimBlock { calls: vec![write_tx.clone()], ..Default::default() },
                            // Block 3 likewise: the replacement persists for the whole request.
                            SimBlock { calls: vec![write_tx.clone()], ..Default::default() },
                        ],
                        trace_transfers,
                        validation: false,
                        return_full_transactions: false,
                    },
                    Some(parent_hash.into()),
                )
                .await
                .expect("chained simulation succeeds");

            assert_eq!(blocks[0].inner.header.withdrawals_root, Some(EMPTY_ROOT_HASH));
            // Later blocks' roots cover only the slots written since the wipe. The parent's own root
            // would mean the pre-wipe storage leaked back in; the empty trie would mean the write
            // was dropped.
            assert!(blocks[0].calls.is_empty());
            for block in &blocks[1..] {
                assert!(block.calls[0].status);
                assert_ne!(block.inner.header.withdrawals_root, Some(parent_root));
                assert_ne!(block.inner.header.withdrawals_root, Some(EMPTY_ROOT_HASH));
                assert_eq!(block.inner.header.state_root, B256::ZERO);
            }
            // The third block rewrites the same slot, so its root matches the second block's.
            assert_eq!(
                blocks[2].inner.header.withdrawals_root,
                blocks[1].inner.header.withdrawals_root
            );
        }
    }

    #[tokio::test]
    async fn simulate_v1_does_not_reuse_pre_isthmus_parent_withdrawals_root() {
        let chain_spec = BaseChainSpecBuilder::base_mainnet()
            .holocene_activated()
            .with_fork(BaseUpgrade::Isthmus, ForkCondition::Timestamp(20))
            .build();
        let stale_parent_root = B256::repeat_byte(0x77);
        let parent_header = Header {
            number: 1,
            timestamp: 10,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1),
            withdrawals_root: Some(stale_parent_root),
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        };
        let parent_sealed = SealedHeader::seal_slow(parent_header.clone());
        let provider = MockEthProvider::<BasePrimitives>::new().with_chain_spec(chain_spec.clone());
        provider.add_block(parent_sealed.hash(), Block::new(parent_header, BlockBody::default()));

        let api = test_api_with_provider(provider, chain_spec);
        let blocks = api
            .simulate_v1(
                SimulatePayload {
                    block_state_calls: vec![
                        SimBlock {
                            block_overrides: Some(BlockOverrides {
                                time: Some(12),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        SimBlock {
                            block_overrides: Some(BlockOverrides {
                                time: Some(20),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    ],
                    trace_transfers: false,
                    validation: false,
                    return_full_transactions: false,
                },
                Some(BlockId::latest()),
            )
            .await
            .expect("cross-Isthmus simulation succeeds");

        assert_eq!(blocks[0].inner.header.withdrawals_root, Some(EMPTY_WITHDRAWALS));
        // On Isthmus activation from a pre-Isthmus parent, storage_root must be queried from the
        // provider rather than reusing the pre-Isthmus parent's withdrawals_root.
        assert_eq!(blocks[1].inner.header.withdrawals_root, Some(EMPTY_ROOT_HASH));
    }
}
