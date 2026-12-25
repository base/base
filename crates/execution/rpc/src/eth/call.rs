use alloy_consensus::{BlockHeader, Header};
use alloy_eips::eip2930::AccessList;
use alloy_primitives::{Address, B256, U256, keccak256, map::AddressSet};
use alloy_rpc_types_eth::{
    AccessListResult, BlockId, BlockOverrides,
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::{EvmOverrides, StateOverride},
};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::Predeploys;
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::{BaseNextBlockEnvAttributes, BasePendingForecast};
use evm2::{
    EvmFeatures, EvmTypes, EvmTypesHost,
    evm::{
        AccountStorageCache, CacheDB, Database, Db, PrewarmSet,
        precompile::{PrecompileOutput, PrecompileProvider},
    },
    interpreter::{GasTracker, Message},
    precompiles::{MovePrecompileError, PrecompileError, PrecompileId},
};
use evm2_inspectors::{access_list::AccessListInspector, transfer::TransferInspector};
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_errors::RethError;
use reth_evm::{
    BundleState, ConfigureEvm, Evm as _, EvmEnv, EvmEnvFor, EvmTypesFor, TransactionEnvMut,
    TxResultWithStateFor,
    database::StateProviderDatabase,
    execute::{BlockBuilder, BlockExecutorFactory},
};
use reth_execution_types::BundleSource;
use reth_primitives_traits::{
    Block as _, NodePrimitives, RecoveredBlock, SealedBlock, SealedHeader,
};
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
use reth_trie_common::{HashedStorage, root::storage_root_unhashed};

use crate::{BaseEthApi, BaseEthApiError, eth::RpcNodeCore};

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
    state: &evm2::evm::PendingState,
    evm: &impl reth_evm::Evm,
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
            .account_changes()
            .filter(|account| {
                !account.storage.slots.is_empty() && evm.has_precompile(&account.address)
            })
            .map(|account| alloy_eips::eip2930::AccessListItem {
                address: account.address,
                storage_keys: account.storage.slots.keys().copied().map(B256::from).collect(),
            }),
    );
    AccessListInspector::new(AccessList(items)).into_access_list()
}

/// Wraps a [`PrecompileProvider`] and masks precompiles at `masked` addresses so state-override
/// bytecode installed at those addresses executes instead.
pub struct MaskedPrecompiles<'a, T: EvmTypesHost> {
    inner: Box<dyn PrecompileProvider<T> + 'a>,
    masked: AddressSet,
}

impl<T: EvmTypesHost> core::fmt::Debug for MaskedPrecompiles<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MaskedPrecompiles").field("masked", &self.masked).finish_non_exhaustive()
    }
}

impl<T: EvmTypesHost> PrecompileProvider<T> for MaskedPrecompiles<'_, T> {
    fn addresses(&self) -> Vec<Address> {
        let mut addresses = self.inner.addresses();
        addresses.retain(|address| !self.masked.contains(address));
        addresses
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        for address in self.addresses() {
            warm.warm(&address);
        }
    }

    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        let mut ids = self.inner.precompile_ids();
        ids.retain(|(address, _)| !self.masked.contains(address));
        ids
    }

    fn contains(&self, address: &Address) -> bool {
        !self.masked.contains(address) && self.inner.contains(address)
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        self.inner.move_precompiles(moves)
    }

    fn execute(
        &mut self,
        evm: &mut evm2::Evm<'_, T>,
        message: &Message<T>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        if self.masked.contains(&message.call_target) {
            return None;
        }
        self.inner.execute(evm, message, gas)
    }
}

/// Masks precompiles at addresses whose code is replaced by RPC state overrides.
pub trait MaskPrecompiles {
    /// Hides any precompile at an address in `masked` so overridden bytecode runs instead.
    fn mask_precompiles(&mut self, masked: AddressSet);

    /// Rejects `movePrecompileToAddress` overrides targeting dynamic or Base native precompiles.
    fn validate_base_precompile_moves(
        &self,
        state_overrides: &StateOverride,
    ) -> Result<(), EthApiError>;
}

impl<T: EvmTypes> MaskPrecompiles for evm2::Evm<'_, T> {
    fn mask_precompiles(&mut self, masked: AddressSet) {
        if masked.is_empty() {
            return;
        }
        let inner = self.take_precompiles();
        self.set_precompiles(MaskedPrecompiles { inner, masked });
    }

    fn validate_base_precompile_moves(
        &self,
        state_overrides: &StateOverride,
    ) -> Result<(), EthApiError> {
        let precompiles = self.precompiles();
        let installed: AddressSet = precompiles.addresses().into_iter().collect();
        let ids = precompiles.precompile_ids();
        for (source, account_override) in state_overrides {
            let Some(destination) = account_override.move_precompile_to else { continue };
            if destination == *source {
                continue; // Let reth report self-move errors.
            }

            let source_is_installed = installed.contains(source);
            let source_is_lookup_only = !source_is_installed && precompiles.contains(source);
            if source_is_lookup_only {
                return Err(EthApiError::InvalidParams(format!(
                    "movePrecompileToAddress is not supported for dynamic precompile {source}"
                )));
            }

            let source_is_base_native = source_is_installed
                && ids
                    .iter()
                    .any(|(addr, id)| addr == source && matches!(id, PrecompileId::Custom(_)));
            if source_is_base_native {
                return Err(EthApiError::InvalidParams(format!(
                    "movePrecompileToAddress is not supported for Base native precompile {source}"
                )));
            }
        }
        Ok(())
    }
}

/// Collects the addresses with a `code` override in `state_overrides`.
fn code_overridden_addresses(state_overrides: Option<&StateOverride>) -> AddressSet {
    state_overrides
        .into_iter()
        .flatten()
        .filter(|(_, account)| account.code.is_some())
        .map(|(address, _)| *address)
        .collect()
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
    N: RpcNodeCore<Primitives: NodePrimitives<BlockHeader = Header>>,
    N::Evm: ConfigureEvm<NextBlockEnvCtx = BaseNextBlockEnvAttributes>,
    for<'a> <<N::Evm as ConfigureEvm>::BlockExecutorFactory as BlockExecutorFactory>::Evm<'a>:
        MaskPrecompiles,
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
            let mut db = CacheDB::new(Db::new(StateProviderDatabase::new(
                (&state_provider).into_evm_state_provider(),
            )));
            let mut parent = parent;
            let depth = best_number.saturating_sub(parent.number());
            let mut passer_writes: (Option<AccountStorageCache>, bool) = (None, false);
            let mut last_passer = None;
            let mut passer_slots_left = MAX_SIMULATE_PASSER_SLOTS;
            let mut simulation_state =
                this.compute_state_root_for_eth_simulate().then(SimulatedState::default);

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
                evm_env.version_mut().features.remove(EvmFeatures::EIP3607);

                // EIP-7825's transaction gas cap is only active when validation is enabled with
                // Amsterdam's regular/state-gas accounting; simulation also lifts the per-tx total
                // gas cap to match Reth v2.12.1.
                if !validation || !evm_env.version().feature(EvmFeatures::EIP8037) {
                    evm_env.version_mut().tx_gas_limit_cap = u64::MAX;
                }
                evm_env.version_mut().tx_total_gas_cap = u64::MAX;

                if !validation {
                    // If not explicitly required, we disable nonce check <https://github.com/paradigmxyz/reth/issues/16108>
                    evm_env.version_mut().features.remove(EvmFeatures::NONCE_CHECK);
                    evm_env.version_mut().features.remove(EvmFeatures::BASE_FEE_CHECK);
                    // Like `eth_call`, an unvalidated simulation bills nothing, so gas-limit
                    // billing (`BaseFeature::GasLimitBilling`) leaves `gasUsed` metered and a
                    // call without `gas` does not consume the block's remaining gas or the
                    // request-wide `--rpc.gascap` budget. `validation=true` keeps fee charging
                    // on and reports what a receipt would.
                    evm_env.version_mut().features.remove(EvmFeatures::FEE_CHARGE);
                    evm_env.block_env_mut().basefee = U256::ZERO;
                }

                // Set prevrandao to zero for simulated blocks by default,
                // matching spec behavior where MixDigest is zero-initialized.
                // If user provides an override, it will be applied by apply_block_overrides.
                evm_env.block_env_mut().prevrandao = U256::ZERO;
                if !this
                    .provider()
                    .chain_spec()
                    .is_paris_active_at_block(evm_env.block_env().number.saturating_to())
                {
                    evm_env.block_env_mut().difficulty = parent.difficulty();
                }

                if let Some(block_overrides) = block_overrides {
                    // ensure we don't allow uncapped gas limit per block
                    if let Some(gas_limit_override) = block_overrides.gas_limit
                        && gas_limit_override > evm_env.block_env().gas_limit.saturating_to::<u64>()
                        && gas_limit_override > this.call_gas_limit()
                    {
                        return Err(EthApiError::other(EthSimulateError::GasLimitReached).into());
                    }
                    apply_block_overrides(block_overrides, &mut db, &mut evm_env);
                }
                if let Some(ref state_overrides) = state_overrides {
                    let record_passer =
                        state_overrides.contains_key(&Predeploys::L2_TO_L1_MESSAGE_PASSER);
                    let mut changes =
                        (simulation_state.is_some() || record_passer).then(BundleState::default);
                    apply_state_overrides_with_state(
                        state_overrides.clone(),
                        &mut db,
                        changes.as_mut(),
                    )
                    .map_err(Self::Error::from_eth_err)?;
                    if let Some(changes) = changes {
                        if record_passer {
                            Self::record_passer_writes(&mut passer_writes, &changes);
                        }
                        if let Some(simulation_state) = simulation_state.as_mut() {
                            simulation_state
                                .extend(&state_provider, &changes)
                                .map_err(Self::Error::from_eth_err)?;
                        }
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
                if trace_transfers && !evm_env.version().feature(EvmFeatures::EIP7708) {
                    // prepare inspector to capture transfer inside the evm so they are recorded
                    // and included in logs (EIP-7708 already emits native transfer logs)
                    evm.set_inspector(TransferInspector::new(false).with_logs(true));
                }
                let mut builder =
                    this.evm_config().create_block_builder(evm, evm_env, &parent, ctx);

                if let Some(ref state_overrides) = state_overrides {
                    builder
                        .evm_mut()
                        .validate_base_precompile_moves(state_overrides)
                        .map_err(Self::Error::from_eth_err)?;
                    simulate::apply_precompile_overrides(state_overrides, builder.evm_mut())
                        .map_err(|e| Self::Error::from_eth_err(EthApiError::other(e)))?;
                    builder
                        .evm_mut()
                        .mask_precompiles(code_overridden_addresses(Some(state_overrides)));
                }

                let (result, results) = simulate::execute_transactions(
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
                Self::record_passer_writes(&mut passer_writes, &result.execution_state);
                let mut block = result.block;
                if chain_spec.is_feature_active_at_timestamp(
                    BaseFeature::L2ToL1MessageRoot,
                    block.timestamp(),
                ) {
                    // `BaseBlockAssembler` computes `withdrawals_root` from only the current
                    // block's `execution_state` (or a no-op provider without state roots), which
                    // misses `stateOverrides` and writes from earlier simulated blocks. Recompute
                    // it from the cumulative written passer state.
                    let root = this
                        .simulated_withdrawals_root(
                            &passer_writes,
                            &mut last_passer,
                            &mut passer_slots_left,
                            &parent,
                            &state_provider,
                            depth,
                        )
                        .map_err(Self::Error::from_eth_err)?;
                    let (body, senders) = block.split();
                    let (mut header, body) = body.split();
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
                    EvmTypesFor<N::Evm>,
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
            let tx_gas_limit_cap = evm_env.version().tx_gas_limit_cap;
            let (mut evm_env, mut tx_env) = this.prepare_call_env(
                evm_env,
                request,
                &mut db,
                EvmOverrides::state(state_override),
            )?;
            if evm_env.version().feature(EvmFeatures::EIP8037) {
                evm_env.version_mut().tx_gas_limit_cap = tx_gas_limit_cap;
            }
            let chain_id = evm_env.chain_id();
            let mut access_list = AccessListInspector::new(initial).into_access_list();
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
                    .map_err(Self::Error::from_evm_err)?;
                let traced =
                    extend_access_list(inspector, &access_list, &result.pending_state, &evm);
                if traced == access_list {
                    let gas_used = result.result.tx_gas_used();
                    let error =
                        Self::Error::ensure_success::<EvmTypesFor<Self::Evm>>(result.result)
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
    /// Folds any written `L2ToL1MessagePasser` changes from `bundle` into `passer_writes`,
    /// ignoring read-only loads so SLOADs do not mark the passer modified.
    pub fn record_passer_writes(
        passer_writes: &mut (Option<AccountStorageCache>, bool),
        bundle: &BundleState,
    ) {
        let Some(account) = bundle.state().get(&Predeploys::L2_TO_L1_MESSAGE_PASSER) else {
            return;
        };
        if account.status.is_not_modified() {
            return;
        }
        if account.was_destroyed() {
            passer_writes.0.get_or_insert_default().wipe();
        }
        passer_writes.1 = account.info.is_none();
        if passer_writes.1 {
            if let Some(storage) = passer_writes.0.as_mut() {
                storage.slots.clear();
            }
            return;
        }
        if !account.storage.is_empty() {
            let storage = passer_writes.0.get_or_insert_default();
            for (slot, value) in &account.storage {
                if value.is_changed() || storage.wiped {
                    storage.slots.insert(*slot, value.present_value);
                }
            }
        }
    }

    /// Returns the `L2ToL1MessagePasser` storage root after a simulated block, which is the
    /// post-Isthmus `withdrawalsRoot`.
    ///
    /// A passer unchanged since `last_passer`, its written state after the previous simulated
    /// block, keeps a post-Isthmus parent's root, so blocks that do not modify it (including
    /// read-only SLOADs) hash nothing. Storage fully known from writes, such as one replaced by a
    /// `state` override, is rooted over its written slots alone. Other changes are layered over
    /// the trie of the base block, `depth` blocks below the head, which as for `eth_getProof` must
    /// be within the proof window. Each block with a modified passer spends its written slot count
    /// from `slots_left`.
    pub fn simulated_withdrawals_root(
        &self,
        passer_writes: &(Option<AccountStorageCache>, bool),
        last_passer: &mut Option<(Option<AccountStorageCache>, bool)>,
        slots_left: &mut usize,
        parent: &SealedHeader<Header>,
        state: &impl StorageRootProvider,
        depth: u64,
    ) -> Result<B256, EthApiError> {
        let passer = Predeploys::L2_TO_L1_MESSAGE_PASSER;
        let changed = passer_writes.0.as_ref();
        let deleted = passer_writes.1;
        let slots = changed.map(|storage| &storage.slots);
        *slots_left = slots_left
            .checked_sub(slots.map_or(0, |slots| slots.len()))
            .ok_or_else(|| EthApiError::other(EthSimulateError::GasLimitReached))?;
        let current_matches = match last_passer.as_ref() {
            Some((prev_storage, prev_deleted)) => {
                prev_storage.as_ref() == changed && *prev_deleted == deleted
            }
            None => changed.is_none() && !deleted,
        };
        if current_matches
            && self
                .provider()
                .chain_spec()
                .is_feature_active_at_timestamp(BaseFeature::L2ToL1MessageRoot, parent.timestamp())
            && let Some(root) = parent.withdrawals_root()
        {
            return Ok(root);
        }
        *last_passer = Some((changed.cloned(), deleted));
        if deleted || changed.is_some_and(|storage| storage.wiped) {
            return Ok(storage_root_unhashed(
                slots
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
            slots
                .map(|slots| {
                    HashedStorage::from_iter(
                        slots.iter().map(|(slot, value)| (keccak256(B256::from(*slot)), *value)),
                    )
                })
                .unwrap_or_default(),
        )?)
    }

    /// Layers `forecast`'s `BaseTime` state beneath `overrides`.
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
    for<'a> <<N::Evm as ConfigureEvm>::BlockExecutorFactory as BlockExecutorFactory>::Evm<'a>:
        MaskPrecompiles,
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
    for<'a> <<N::Evm as ConfigureEvm>::BlockExecutorFactory as BlockExecutorFactory>::Evm<'a>:
        MaskPrecompiles,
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
                // Collect user code overrides before `forecast_overrides` layers synthetic system
                // account stubs (such as the NonceManager stub) beneath them.
                let masked = code_overridden_addresses(overrides.state.as_ref());
                let overrides = this.forecast_overrides(forecast, &mut db, overrides)?;
                let (evm_env, tx_env) =
                    this.prepare_call_env(evm_env, request, &mut db, overrides)?;
                if masked.is_empty() {
                    this.transact(&mut db, evm_env, tx_env)
                } else {
                    let mut evm = this.evm_config().evm_with_env(&mut db, evm_env);
                    evm.mask_precompiles(masked);
                    evm.transact(&tx_env).map_err(Self::Error::from_evm_err)
                }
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
    use base_common_chains::BaseUpgrade;
    use base_common_consensus::BasePrimitives;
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

    #[test]
    fn masked_precompiles_filters_addresses_ids_and_warm_set() {
        let mut db = evm2::evm::EmptyDB::default();
        let evm_env = test_api().evm_config().evm_env(&Header::default()).unwrap();
        let mut evm = test_api().evm_config().evm_with_env(&mut db, evm_env);
        let identity = Address::with_last_byte(0x04);
        let ecrecover = Address::with_last_byte(0x01);

        assert!(evm.precompiles().contains(&identity));
        evm.mask_precompiles(AddressSet::from_iter([identity]));

        assert!(!evm.precompiles().contains(&identity));
        assert!(evm.precompiles().contains(&ecrecover));
        assert!(!evm.precompiles().addresses().contains(&identity));
        assert!(!evm.precompiles().precompile_ids().iter().any(|(addr, _)| *addr == identity));

        let mut warm = PrewarmSet::new();
        evm.precompiles().warm_addresses(&mut warm);
        assert!(!warm.is_warm(&identity));
        assert!(warm.is_warm(&ecrecover));
    }

    #[test]
    fn masked_precompiles_preserves_moved_precompile_at_destination() {
        let mut db = evm2::evm::EmptyDB::default();
        let evm_env = test_api().evm_config().evm_env(&Header::default()).unwrap();
        let mut evm = test_api().evm_config().evm_with_env(&mut db, evm_env);
        let identity = Address::with_last_byte(0x04);
        let dest = Address::with_last_byte(0x99);

        evm.precompiles_mut().move_precompiles(&[(identity, dest)]).unwrap();
        evm.mask_precompiles(AddressSet::from_iter([identity]));

        assert!(!evm.precompiles().contains(&identity));
        assert!(evm.precompiles().contains(&dest));
        let mut warm = PrewarmSet::new();
        evm.precompiles().warm_addresses(&mut warm);
        assert!(!warm.is_warm(&identity));
        assert!(warm.is_warm(&dest));
    }

    #[test]
    fn validate_base_precompile_moves_rejects_base_native_and_dynamic_precompiles() {
        let spec = Arc::new(BaseChainSpecBuilder::base_mainnet().beryl_activated().build());
        let evm_config = BaseEvmConfig::base(spec);
        let mut db = evm2::evm::EmptyDB::default();
        let evm_env = evm_config.evm_env(&Header::default()).unwrap();
        let evm = evm_config.evm_with_env(&mut db, evm_env);

        let native = evm
            .precompiles()
            .precompile_ids()
            .into_iter()
            .find_map(|(addr, id)| matches!(id, PrecompileId::Custom(_)).then_some(addr))
            .expect("beryl activates at least one Base native precompile");
        let dynamic: Address = "0xb200000000000000000000000000000000000001".parse().unwrap();
        let dest = Address::with_last_byte(0x99);

        let mut native_override = StateOverride::default();
        native_override.insert(
            native,
            alloy_rpc_types_eth::state::AccountOverride {
                move_precompile_to: Some(dest),
                ..Default::default()
            },
        );
        let err = evm.validate_base_precompile_moves(&native_override).unwrap_err();
        assert!(
            matches!(err, EthApiError::InvalidParams(ref msg) if msg.contains("Base native precompile")),
            "expected Base native precompile rejection, got {err:?}",
        );

        let mut dynamic_override = StateOverride::default();
        dynamic_override.insert(
            dynamic,
            alloy_rpc_types_eth::state::AccountOverride {
                move_precompile_to: Some(dest),
                ..Default::default()
            },
        );
        let err = evm.validate_base_precompile_moves(&dynamic_override).unwrap_err();
        assert!(
            matches!(err, EthApiError::InvalidParams(ref msg) if msg.contains("dynamic precompile")),
            "expected dynamic precompile rejection, got {err:?}",
        );
    }

    #[test]
    fn validate_base_precompile_moves_rejects_batch_atomically() {
        let spec = Arc::new(BaseChainSpecBuilder::base_mainnet().beryl_activated().build());
        let evm_config = BaseEvmConfig::base(spec);
        let mut db = evm2::evm::EmptyDB::default();
        let evm_env = evm_config.evm_env(&Header::default()).unwrap();
        let evm = evm_config.evm_with_env(&mut db, evm_env);

        let identity = Address::with_last_byte(0x04);
        let valid_dest = Address::with_last_byte(0x98);
        let native = evm
            .precompiles()
            .precompile_ids()
            .into_iter()
            .find_map(|(addr, id)| matches!(id, PrecompileId::Custom(_)).then_some(addr))
            .expect("beryl activates at least one Base native precompile");
        let invalid_dest = Address::with_last_byte(0x99);

        let mut overrides = StateOverride::default();
        overrides.insert(
            identity,
            alloy_rpc_types_eth::state::AccountOverride {
                move_precompile_to: Some(valid_dest),
                ..Default::default()
            },
        );
        overrides.insert(
            native,
            alloy_rpc_types_eth::state::AccountOverride {
                move_precompile_to: Some(invalid_dest),
                ..Default::default()
            },
        );

        assert!(evm.validate_base_precompile_moves(&overrides).is_err());
        assert!(evm.precompiles().contains(&identity));
        assert!(!evm.precompiles().contains(&valid_dest));
    }

    #[test]
    fn validate_base_precompile_moves_allows_self_move_for_reth_error_reporting() {
        let spec = Arc::new(BaseChainSpecBuilder::base_mainnet().beryl_activated().build());
        let evm_config = BaseEvmConfig::base(spec);
        let mut db = evm2::evm::EmptyDB::default();
        let evm_env = evm_config.evm_env(&Header::default()).unwrap();
        let mut evm = evm_config.evm_with_env(&mut db, evm_env);

        let native = evm
            .precompiles()
            .precompile_ids()
            .into_iter()
            .find_map(|(addr, id)| matches!(id, PrecompileId::Custom(_)).then_some(addr))
            .expect("beryl activates at least one Base native precompile");
        let dynamic: Address = "0xb200000000000000000000000000000000000001".parse().unwrap();

        for addr in [native, dynamic] {
            let mut overrides = StateOverride::default();
            overrides.insert(
                addr,
                alloy_rpc_types_eth::state::AccountOverride {
                    move_precompile_to: Some(addr),
                    ..Default::default()
                },
            );
            evm.validate_base_precompile_moves(&overrides)
                .expect("self-move must pass validation so reth reports -38022");
            assert!(
                simulate::apply_precompile_overrides(&overrides, &mut evm).is_err(),
                "reth must reject self-move for {addr}",
            );
        }
    }

    #[test]
    fn masked_precompiles_masks_dynamic_precompile_with_code_override() {
        let spec = Arc::new(BaseChainSpecBuilder::base_mainnet().beryl_activated().build());
        let evm_config = BaseEvmConfig::base(spec);
        let mut db = evm2::evm::EmptyDB::default();
        let evm_env = evm_config.evm_env(&Header::default()).unwrap();
        let mut evm = evm_config.evm_with_env(&mut db, evm_env);

        let dynamic: Address = "0xb200000000000000000000000000000000000001".parse().unwrap();
        assert!(evm.precompiles().contains(&dynamic));

        evm.mask_precompiles(AddressSet::from_iter([dynamic]));
        assert!(!evm.precompiles().contains(&dynamic));
        assert!(!evm.precompiles().addresses().contains(&dynamic));
    }
}
