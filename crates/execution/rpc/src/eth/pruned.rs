//! Hook through which an external archive serves history the node has pruned to the node's
//! own execution and tracing paths.
//!
//! Unset, [`BaseEthApi`] behaves identically to reth's defaults. Set, executions started through
//! `Call::spawn_with_state_at_block` (`eth_call`, `eth_callMany`, `trace_*`, `debug_trace*`)
//! run over the hook's state when the node refuses its own as pruned, `recovered_block` and
//! `recovered_block_and_maybe_bal` fall back to the hook when local bodies are pruned, and
//! `transaction_and_block_and_maybe_bal` locates transactions the node cannot place. Every hook
//! failure maps to JSON-RPC 4444 (EIP-4444), never a silent wrong answer.

use std::{
    fmt,
    num::NonZeroUsize,
    sync::{
        Arc, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use alloy_consensus::BlockHeader;
use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{Address, B256};
use futures::future::BoxFuture;
use jsonrpsee_types::ErrorObject;
use reth_primitives_traits::{Block, RecoveredBlock};
use reth_revm::{database::StateProviderDatabase, db::State};
use reth_rpc_eth_api::{
    AsEthApiError, EthApiTypes, FromEthApiError, RpcConvert, RpcNodeCore,
    helpers::{LoadState, SpawnBlocking},
};
use reth_rpc_eth_types::{EthApiError, StateCacheDb, error::ToRpcError};
use reth_storage_api::{
    BlockHashReader, BlockIdReader, BlockNumReader, ProviderBlock, StateProvider, StateProviderBox,
    StateProviderFactory, errors::ProviderError,
};
use revm::{
    Inspector,
    context_interface::{ContextError, ContextTr},
    interpreter::{Interpreter, interpreter_types::LoopControl},
};

use crate::BaseEthApi;

/// Maximum per-task recovered blocks remembered between a request's block load and its immediate
/// `spawn_with_state_at_block(parent_hash, ...)` call.
pub const RECENT_REPLAY_BLOCKS: NonZeroUsize = NonZeroUsize::new(256).expect("non-zero");

/// Per-task cache of the most recently loaded recovered block awaiting a speculative trace replay.
///
/// Stores [`Weak`] references so non-trace requests (`eth_getBlockBy*`, `eth_getBlockReceipts`,
/// finished tasks) never pin full blocks or sender vectors in memory once the caller drops its
/// [`Arc`]; active trace handlers still hold the strong [`Arc`] across
/// `spawn_with_state_at_block(block.parent_hash(), ...)`.
pub type ReplayBlockCache<B> =
    std::sync::Mutex<lru::LruCache<tokio::task::Id, Weak<RecoveredBlock<B>>>>;

/// EVM opcode steps between cancellation and deadline checks inside a speculative transaction.
/// Must be a power of two so the step mask stays branch-free.
pub const SPECULATIVE_CANCEL_CHECK_STRIDE: u64 = 1024;

/// EVM [`Inspector`] that halts speculative execution when the real execution concludes (`stopped`)
/// or `deadline` passes, bounding blocking-thread CPU time even inside long compute-only txs.
#[derive(Debug, Clone)]
pub struct SpeculativeCancelInspector {
    /// Shared cancellation flag set once the real execution concludes or aborts.
    pub stopped: Arc<AtomicBool>,
    /// Whole-execution deadline.
    pub deadline: Instant,
    /// Step counter for amortized deadline checks.
    pub steps: u64,
    /// Set once cancellation halted execution.
    pub cancelled: bool,
}

impl SpeculativeCancelInspector {
    /// Creates an inspector watching `stopped` and `deadline`.
    pub const fn new(stopped: Arc<AtomicBool>, deadline: Instant) -> Self {
        Self { stopped, deadline, steps: 0, cancelled: false }
    }

    /// Returns true once `stopped` is set or `deadline` has passed.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled || self.stopped.load(Ordering::Acquire) || Instant::now() >= self.deadline
    }

    /// Halts the interpreter with a fatal external error when cancelled.
    pub fn check_and_halt(
        &mut self,
        context: &mut impl ContextTr,
        interp: &mut Interpreter,
    ) -> bool {
        if !self.is_cancelled() {
            return false;
        }
        self.cancelled = true;
        if context.error().is_ok() {
            *context.error() = Err(ContextError::Custom("speculative execution cancelled".into()));
        }
        // Replace any pending CALL/RETURN action so cancellation cannot be caught by the EVM.
        interp.bytecode.action().take();
        interp.bytecode.reset_action();
        interp.halt_fatal();
        true
    }
}

impl<CTX: ContextTr> Inspector<CTX> for SpeculativeCancelInspector {
    fn initialize_interp(&mut self, interp: &mut Interpreter, context: &mut CTX) {
        self.check_and_halt(context, interp);
    }

    #[inline]
    fn step(&mut self, interp: &mut Interpreter, context: &mut CTX) {
        if self.cancelled || (self.steps & (SPECULATIVE_CANCEL_CHECK_STRIDE - 1)) == 0 {
            self.check_and_halt(context, interp);
        }
        self.steps = self.steps.wrapping_add(1);
    }

    #[inline]
    fn step_end(&mut self, interp: &mut Interpreter, context: &mut CTX) {
        if self.cancelled {
            self.check_and_halt(context, interp);
        }
    }
}

/// Why pruned history could not be served; always JSON-RPC 4444 (EIP-4444).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("pruned history unavailable: {reason}")]
pub struct PrunedHistoryError {
    /// What failed.
    pub reason: String,
}

impl PrunedHistoryError {
    /// Creates an error with `reason`.
    pub fn new(reason: impl fmt::Display) -> Self {
        Self { reason: reason.to_string() }
    }
}

impl ToRpcError for PrunedHistoryError {
    fn to_rpc_error(&self) -> ErrorObject<'static> {
        ErrorObject::owned(
            alloy_rpc_types_eth::error::EthRpcErrorCode::PrunedHistory.code(),
            self.to_string(),
            None::<()>,
        )
    }
}

/// State at the end of a pruned block, served by the archive for one execution.
pub struct PrunedState {
    /// State reads at the end of the block.
    pub state: StateProviderBox,
    /// Awaited once the execution (and any trace output built from it) finishes. Fails when any
    /// archive read failed (even if the EVM or an inspector swallowed the error), when the
    /// archive pruned the block mid-execution, or past `deadline`.
    pub conclude: BoxFuture<'static, Result<(), PrunedHistoryError>>,
    /// When the whole execution, from start through conclusion, must finish.
    pub deadline: Instant,
    /// Guessed state for speculative passes run alongside the real execution, if offered.
    pub speculator: Option<Arc<dyn Speculator>>,
}

impl fmt::Debug for PrunedState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrunedState").field("deadline", &self.deadline).finish_non_exhaustive()
    }
}

/// Guessed state for speculative passes of an execution over pruned state. Each pass runs the
/// same execution against guessed values to discover and launch archive reads concurrently ahead
/// of the real execution; its result is discarded.
pub trait Speculator: Send + Sync + 'static {
    /// Returns guessed state for the next pass after previous pass's reads settle, or `None`
    /// once the execution concludes, its deadline passes, no new reads were started, or the pass
    /// cap is reached.
    fn next_pass(&self) -> Option<StateProviderBox>;

    /// Shared cancellation flag set once the real execution concludes or aborts.
    fn stopped(&self) -> Arc<AtomicBool>;
}

/// Closure re-executing a call as a speculative pass against guessed state with an inspector that
/// halts mid-transaction on cancellation or deadline expiry.
pub type SpeculativePass<Api> =
    Arc<dyn Fn(Api, StateCacheDb, SpeculativeCancelInspector) + Send + Sync>;

/// What an execution over pruned state does, which selects its time budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExecutionKind {
    /// Single call over a block's end state: `eth_call` and `eth_simulateV1`.
    Call,
    /// Block/tx replay and tracing: `trace_*`, `debug_trace*`, and `eth_callMany`.
    Trace,
}

/// History the node has pruned, served from an external archive.
pub trait PrunedHistory<B: Block>: Send + Sync + fmt::Debug + 'static {
    /// State at the end of canonical block `number` (`hash`), whose local state the node refused
    /// as pruned, for an execution of `kind` that began at `started`.
    ///
    /// `replay_block` is `Some(block)` only when this request loaded block `number + 1` (with
    /// `block.parent_hash() == hash`) and immediately requested `number`'s post-state to replay it.
    fn state_at(
        &self,
        number: u64,
        hash: B256,
        kind: ExecutionKind,
        started: Instant,
        replay_block: Option<Arc<RecoveredBlock<B>>>,
    ) -> BoxFuture<'_, Result<PrunedState, PrunedHistoryError>>;

    /// Verified block `number` (`hash`) with senders when the node pruned its body; `Ok(None)`
    /// when the node still holds it.
    fn recovered_block(
        &self,
        number: u64,
        hash: B256,
    ) -> BoxFuture<'_, Result<Option<Arc<RecoveredBlock<B>>>, PrunedHistoryError>>;

    /// Block number, block hash, and transaction index of mined transaction `hash`; `Ok(None)`
    /// only when the hash is verifiably not mined.
    fn transaction_location(
        &self,
        hash: B256,
    ) -> BoxFuture<'_, Result<Option<TransactionLocation>, PrunedHistoryError>>;
}

/// Hook type held by [`BaseEthApi`] for provider `P`.
pub type PrunedHistoryFor<P> = Arc<dyn PrunedHistory<ProviderBlock<P>>>;

/// Location of a mined transaction: `(block_number, block_hash, tx_index)`.
pub type TransactionLocation = (u64, B256, u64);

/// Returned when [`BaseEthApi::set_pruned_history`] is called more than once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a pruned-history hook is already installed")]
pub struct PrunedHistoryAlreadySet;

enum LocalAttempt<R, F, P> {
    Ran(R),
    Refused { f: F, pass: P, number: u64, hash: B256 },
}

impl<N: RpcNodeCore, Rpc: RpcConvert> BaseEthApi<N, Rpc> {
    /// Installs the pruned-history hook once; all cloned handles (including `debug_` and
    /// `trace_`) share it.
    pub fn set_pruned_history(
        &self,
        hook: PrunedHistoryFor<N::Provider>,
    ) -> Result<(), PrunedHistoryAlreadySet> {
        self.inner.pruned.set(hook).map_err(|_| PrunedHistoryAlreadySet)
    }

    /// Returns the installed pruned-history hook if this handle consults it.
    pub fn pruned_history(&self) -> Option<&PrunedHistoryFor<N::Provider>> {
        self.inner.pruned.get().filter(|_| self.consults_history)
    }

    /// Returns a view over the same state that never consults the pruned-history hook, so
    /// archive-aware RPC overrides do not trigger double archive lookups.
    pub fn without_pruned_history(&self) -> Self {
        Self { inner: Arc::clone(&self.inner), consults_history: false }
    }

    /// Rewrites `BlockId::Number(BlockNumberOrTag::Earliest)` to block `0` when a pruned-history
    /// hook is installed, so reth does not substitute its local pruned floor
    /// (`earliest_block_number()`) in place of genesis.
    pub fn normalize_block_id(&self, at: BlockId) -> BlockId {
        if self.pruned_history().is_some()
            && matches!(at, BlockId::Number(BlockNumberOrTag::Earliest))
        {
            BlockId::Number(BlockNumberOrTag::Number(0))
        } else {
            at
        }
    }

    /// Returns true if `err` is reth refusing local state history as pruned.
    pub const fn refuses_pruned_state(err: &ProviderError) -> bool {
        matches!(
            err,
            ProviderError::StateAtBlockPruned(_) | ProviderError::InsufficientChangesets { .. }
        )
    }

    /// Wraps `state` in reth's EVM state cache database.
    pub fn execution_db(state: StateProviderBox) -> StateCacheDb {
        State::builder()
            .with_database(StateProviderDatabase::new(state.into_evm_state_provider()))
            .build()
    }

    /// Records a weak reference to `block` for the current Tokio task so an immediate
    /// `spawn_with_state_at_block(block.parent_hash(), ...)` on the same task can upgrade and pass
    /// it for speculative replay without pinning blocks after the caller returns.
    pub fn record_replay_block(&self, block: &Arc<RecoveredBlock<ProviderBlock<N::Provider>>>) {
        if self.pruned_history().is_none() {
            return;
        }
        if let Some(id) = tokio::task::try_id() {
            self.inner
                .replay_blocks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .put(id, Arc::downgrade(block));
        }
    }

    /// Clears any recorded replay block for the current Tokio task so non-replay requests on the
    /// same task (such as `debug_traceCall` or batch items) cannot inherit an earlier block load.
    pub fn clear_replay_block(&self) {
        if self.pruned_history().is_none() {
            return;
        }
        if let Some(id) = tokio::task::try_id() {
            self.inner.replay_blocks.lock().unwrap_or_else(PoisonError::into_inner).pop(&id);
        }
    }

    /// Consumes the current Tokio task's recorded replay block if the caller still holds it alive
    /// and `at` names its parent hash.
    pub fn take_replay_block(
        &self,
        at: BlockId,
    ) -> Option<Arc<RecoveredBlock<ProviderBlock<N::Provider>>>> {
        self.pruned_history()?;
        let id = tokio::task::try_id()?;
        let block = self
            .inner
            .replay_blocks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop(&id)?
            .upgrade()?;
        matches!(at, BlockId::Hash(h) if h.block_hash == block.parent_hash()).then_some(block)
    }
}

impl<N, Rpc> BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives>,
    Self: EthApiTypes,
{
    /// Converts a hook failure into this API's EIP-4444 error.
    pub fn pruned_error(err: PrunedHistoryError) -> <Self as EthApiTypes>::Error {
        <Self as EthApiTypes>::Error::from_eth_err(EthApiError::other(err))
    }

    /// Returns true if `err` is the node refusing pruned history.
    pub fn is_prune_refusal(err: &<Self as EthApiTypes>::Error) -> bool {
        matches!(err.as_err(), Some(EthApiError::PrunedHistoryUnavailable { .. }))
    }

    /// Returns the hook when installed and `local` is a miss or prune refusal that it may replace.
    pub fn block_fallback<T>(
        &self,
        local: &Result<Option<T>, <Self as EthApiTypes>::Error>,
    ) -> Option<PrunedHistoryFor<N::Provider>> {
        let replaceable = match local {
            Ok(None) => true,
            Err(err) => Self::is_prune_refusal(err),
            Ok(Some(_)) => false,
        };
        self.pruned_history().filter(|_| replaceable).cloned()
    }

    /// Resolves canonical `(number, hash)` of `at` from local headers (never pruned); returns
    /// `None` for pending, unset safe/finalized tags, unknown blocks, or non-canonical hashes.
    pub fn canonical_block(
        &self,
        at: BlockId,
    ) -> Result<Option<(u64, B256)>, <Self as EthApiTypes>::Error> {
        let provider = self.provider();
        let number = match at {
            BlockId::Number(tag) if tag.is_pending() => return Ok(None),
            BlockId::Number(BlockNumberOrTag::Earliest) => Ok(Some(0)),
            BlockId::Number(BlockNumberOrTag::Safe) => provider.safe_block_number(),
            BlockId::Number(BlockNumberOrTag::Finalized) => provider.finalized_block_number(),
            BlockId::Number(tag) => provider.convert_block_number(tag),
            BlockId::Hash(hash) => provider.block_number(hash.block_hash),
        }
        .map_err(<Self as EthApiTypes>::Error::from_eth_err)?;
        let Some(number) = number else { return Ok(None) };
        let hash =
            provider.block_hash(number).map_err(<Self as EthApiTypes>::Error::from_eth_err)?;
        Ok(match (at, hash) {
            (BlockId::Hash(named), Some(hash)) if named.block_hash != hash => None,
            (_, hash) => hash.map(|hash| (number, hash)),
        })
    }

    /// Fetches block `number`/`hash` from `hook` and verifies both identity fields match.
    pub async fn pruned_block(
        hook: &PrunedHistoryFor<N::Provider>,
        number: u64,
        hash: B256,
    ) -> Result<Option<Arc<RecoveredBlock<ProviderBlock<N::Provider>>>>, <Self as EthApiTypes>::Error>
    {
        let block = hook.recovered_block(number, hash).await.map_err(Self::pruned_error)?;
        if let Some(block) = &block
            && (block.number() != number || block.hash() != hash)
        {
            return Err(Self::pruned_error(PrunedHistoryError::new(format!(
                "archived block {} ({}) is not the requested block {number} ({hash})",
                block.number(),
                block.hash()
            ))));
        }
        Ok(block)
    }
}

impl<N, Rpc> BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives>,
    Self: LoadState + SpawnBlocking,
{
    /// Adapts `f` to run over a `StateProviderBox`.
    pub fn over_state<F, R>(
        f: F,
    ) -> impl FnOnce(Self, StateProviderBox) -> Result<R, <Self as EthApiTypes>::Error> + Send + 'static
    where
        F: FnOnce(Self, StateCacheDb) -> Result<R, <Self as EthApiTypes>::Error> + Send + 'static,
        R: Send + 'static,
    {
        move |this, state| f(this, Self::execution_db(state))
    }

    /// Executes `f` of `kind` over state at `at`.
    ///
    /// With no hook, or when `at` is an unresolved `pending`/`latest` tag, delegates directly to
    /// reth. Otherwise opens and probes local state first so reth evaluates fresh account and
    /// storage history checkpoints; only a typed prune refusal hands `f` to the hook.
    pub fn execution_task<F, R>(
        &self,
        at: BlockId,
        kind: ExecutionKind,
        f: F,
    ) -> impl Future<Output = Result<R, <Self as EthApiTypes>::Error>> + Send
    where
        F: FnOnce(Self, StateCacheDb) -> Result<R, <Self as EthApiTypes>::Error> + Send + 'static,
        R: Send + 'static,
    {
        self.speculative_execution_task(at, kind, f, None)
    }

    /// Executes `f` of `kind` over state at `at`, running `pass` speculatively alongside `f`
    /// when the hook supplies a [`Speculator`].
    pub fn speculative_execution_task<F, R>(
        &self,
        at: BlockId,
        kind: ExecutionKind,
        f: F,
        pass: Option<SpeculativePass<Self>>,
    ) -> impl Future<Output = Result<R, <Self as EthApiTypes>::Error>> + Send
    where
        F: FnOnce(Self, StateCacheDb) -> Result<R, <Self as EthApiTypes>::Error> + Send + 'static,
        R: Send + 'static,
    {
        let at = self.normalize_block_id(at);
        let replay_block = if kind == ExecutionKind::Trace {
            self.take_replay_block(at)
        } else {
            self.clear_replay_block();
            None
        };
        let hook = self.pruned_history().filter(|_| !at.is_pending() && !at.is_latest()).cloned();
        let this = self.clone();
        async move {
            let Some(hook) = hook else {
                drop(pass);
                return this.spawn_blocking_io_with_state(at, Self::over_state(f)).await;
            };
            let started = Instant::now();
            let (f, pass, number, hash) = match this.local_attempt(at, f, pass).await? {
                LocalAttempt::Ran(result) => return Ok(result),
                LocalAttempt::Refused { f, pass, number, hash } => (f, pass, number, hash),
            };
            let replay_block = replay_block.filter(|block| {
                number.checked_add(1) == Some(block.number()) && block.parent_hash() == hash
            });
            let mut state = hook
                .state_at(number, hash, kind, started, replay_block)
                .await
                .map_err(Self::pruned_error)?;
            if let (Some(speculator), Some(pass)) = (state.speculator.take(), pass) {
                let api = this.clone();
                let deadline = state.deadline;
                drop(tokio::task::spawn_blocking(move || {
                    while let Some(guessed) = speculator.next_pass() {
                        let stopped = speculator.stopped();
                        if stopped.load(Ordering::Acquire) || Instant::now() >= deadline {
                            break;
                        }
                        let inspector = SpeculativeCancelInspector::new(stopped, deadline);
                        pass(api.clone(), Self::execution_db(guessed), inspector);
                    }
                }));
            }
            this.archived_task(number, state, f).await
        }
    }

    fn local_attempt<F, R, P>(
        &self,
        at: BlockId,
        f: F,
        pass: P,
    ) -> impl Future<Output = Result<LocalAttempt<R, F, P>, <Self as EthApiTypes>::Error>> + Send
    where
        F: FnOnce(Self, StateCacheDb) -> Result<R, <Self as EthApiTypes>::Error> + Send + 'static,
        R: Send + 'static,
        P: Send + 'static,
    {
        self.spawn_blocking_io(move |this: Self| {
            let local = this.provider().state_by_block_id(at).and_then(|state| {
                // Probe both account and storage history checkpoints since reth prunes them
                // independently; either refusal routes the whole execution to the archive.
                state.basic_account(&Address::ZERO)?;
                state.storage(Address::ZERO, B256::ZERO)?;
                Ok(state)
            });
            match local {
                Ok(state) => {
                    drop(pass);
                    Ok(LocalAttempt::Ran(f(this, Self::execution_db(state))?))
                }
                Err(err) if Self::refuses_pruned_state(&err) => match this.canonical_block(at)? {
                    Some((number, hash)) => Ok(LocalAttempt::Refused { f, pass, number, hash }),
                    None => Err(<Self as EthApiTypes>::Error::from_eth_err(err)),
                },
                Err(err) => Err(<Self as EthApiTypes>::Error::from_eth_err(err)),
            }
        })
    }

    /// Executes `f` over archived `state` for `number`, bounded by `state.deadline`. A failed
    /// conclusion overrides any return value from `f`.
    pub async fn archived_task<F, R>(
        &self,
        number: u64,
        state: PrunedState,
        f: F,
    ) -> Result<R, <Self as EthApiTypes>::Error>
    where
        F: FnOnce(Self, StateCacheDb) -> Result<R, <Self as EthApiTypes>::Error> + Send + 'static,
        R: Send + 'static,
    {
        let deadline = state.deadline;
        let conclude = state.conclude;
        let provider = state.state;
        let late = || {
            Self::pruned_error(PrunedHistoryError::new(format!(
                "execution over archived block {number} exceeded its deadline"
            )))
        };
        let task = self.spawn_blocking_io(move |this: Self| f(this, Self::execution_db(provider)));
        let (result, conclusion) =
            tokio::time::timeout_at(deadline.into(), async move { (task.await, conclude.await) })
                .await
                .map_err(|_| late())?;
        conclusion.map_err(Self::pruned_error)?;
        if Instant::now() > deadline {
            return Err(late());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Mutex, time::Duration};

    use alloy_consensus::{Header, SignableTransaction, TxLegacy};
    use alloy_primitives::{Address, Bytes, Signature, TxKind, U256};
    use base_common_consensus::{BaseBlock, BasePrimitives, BaseTxEnvelope};
    use base_common_rpc_types::BaseRpcTypes;
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_txpool::BasePooledTransaction;
    use reth_evm::{ConfigureEvm, Evm};
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::{Recovered, SealedBlock};
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_rpc::EthApi;
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::{
        helpers::{LoadBlock, LoadTransaction},
        node::RpcNodeCoreAdapter,
    };
    use reth_rpc_eth_types::TransactionSource;
    use reth_tasks::Runtime;
    use reth_transaction_pool::noop::NoopTransactionPool;

    use super::*;
    use crate::{
        BaseEthApiError, BaseTimeCache,
        eth::{receipt::BaseReceiptConverter, transaction::BaseTxInfoMapper},
    };

    type TestProvider = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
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

    const ACCOUNT: Address = Address::repeat_byte(0xaa);
    const LOCAL_BALANCE: u64 = 5;
    const ARCHIVED_BALANCE: u64 = 9;

    #[derive(Debug, Default)]
    struct FakeHistory {
        state: Option<Result<(), PrunedHistoryError>>,
        block: Option<RecoveredBlock<BaseBlock>>,
        location: Option<TransactionLocation>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeHistory {
        fn saw(&self, call: String) {
            self.calls.lock().expect("calls").push(call);
        }
    }

    impl PrunedHistory<BaseBlock> for FakeHistory {
        fn state_at(
            &self,
            number: u64,
            hash: B256,
            _kind: ExecutionKind,
            started: Instant,
            replay_block: Option<Arc<RecoveredBlock<BaseBlock>>>,
        ) -> BoxFuture<'_, Result<PrunedState, PrunedHistoryError>> {
            let replay = replay_block.as_ref().map(|block| block.number());
            self.saw(format!("state_at {number} {hash} replay={replay:?}"));
            let conclusion = self.state.clone().unwrap_or(Ok(()));
            Box::pin(async move {
                Ok(PrunedState {
                    state: Box::new(archived_state()),
                    conclude: Box::pin(async move { conclusion }),
                    deadline: started + Duration::from_secs(5),
                    speculator: None,
                })
            })
        }

        fn recovered_block(
            &self,
            number: u64,
            hash: B256,
        ) -> BoxFuture<'_, Result<Option<Arc<RecoveredBlock<BaseBlock>>>, PrunedHistoryError>>
        {
            self.saw(format!("recovered_block {number} {hash}"));
            let block = self.block.clone().map(Arc::new);
            Box::pin(async move { Ok(block) })
        }

        fn transaction_location(
            &self,
            hash: B256,
        ) -> BoxFuture<'_, Result<Option<TransactionLocation>, PrunedHistoryError>> {
            self.saw(format!("transaction_location {hash}"));
            let location = self.location;
            Box::pin(async move { Ok(location) })
        }
    }

    fn api(hook: Option<Arc<FakeHistory>>) -> (TestEthApi, B256, RecoveredBlock<BaseBlock>) {
        let chain_spec = Arc::new(BaseChainSpec::mainnet());
        let provider = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&chain_spec))
            .with_genesis_block();
        provider.add_account(ACCOUNT, ExtendedAccount::new(0, U256::from(LOCAL_BALANCE)));
        let genesis = provider.block_hash(0).expect("read").expect("genesis");
        let tx = TxLegacy { nonce: 3, gas_limit: 21_000, ..Default::default() };
        let tx: BaseTxEnvelope = tx.into_signed(Signature::test_signature()).into();
        let header = Header { number: 1, parent_hash: genesis, ..Default::default() };
        let block = BaseBlock {
            header: header.clone(),
            body: alloy_consensus::BlockBody { transactions: vec![tx], ..Default::default() },
        };
        let hash = header.hash_slow();
        provider.add_header(hash, header);
        let block = RecoveredBlock::new_sealed(
            SealedBlock::new_unchecked(block, hash),
            vec![Address::repeat_byte(0x11)],
        );
        let evm_config = BaseEvmConfig::base(chain_spec);
        let base_time = BaseTimeCache::default();
        let converter =
            RpcConverter::new(BaseReceiptConverter::new(provider.clone(), base_time.clone()))
                .with_mapper(BaseTxInfoMapper::new(provider.clone(), base_time.clone()));
        let inner = EthApi::builder(
            provider,
            NoopTransactionPool::<BasePooledTransaction>::new(),
            NoopNetwork::default(),
            evm_config,
        )
        .with_rpc_converter(converter)
        .task_spawner(Runtime::test())
        .build_inner();
        let api = BaseEthApi::new(inner, None, U256::ZERO, base_time);
        if let Some(hook) = hook {
            api.set_pruned_history(hook).expect("first hook");
        }
        (api, genesis, block)
    }

    fn archived_state() -> MockEthProvider<BasePrimitives> {
        let archived = MockEthProvider::<BasePrimitives>::new();
        archived.add_account(ACCOUNT, ExtendedAccount::new(0, U256::from(ARCHIVED_BALANCE)));
        archived
    }

    fn rpc_code(err: BaseEthApiError) -> i32 {
        jsonrpsee_types::ErrorObjectOwned::from(err).code()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn archived_task_enforces_conclusion_and_deadline() {
        let (api, _, _) = api(None);
        let run =
            |conclusion: Result<(), PrunedHistoryError>, deadline: Instant, delay: Duration| {
                let api = api.clone();
                async move {
                    let state = PrunedState {
                        state: Box::new(archived_state()),
                        conclude: Box::pin(async move { conclusion }),
                        deadline,
                        speculator: None,
                    };
                    api.archived_task(1, state, move |_, mut db| {
                        if !delay.is_zero() {
                            std::thread::sleep(delay);
                        }
                        Ok(revm::Database::basic(&mut db, ACCOUNT)
                            .map_err(BaseEthApiError::from_eth_err)?
                            .map(|acc| acc.balance))
                    })
                    .await
                }
            };

        assert_eq!(
            run(Ok(()), Instant::now() + Duration::from_secs(5), Duration::ZERO)
                .await
                .expect("archived"),
            Some(U256::from(ARCHIVED_BALANCE))
        );

        let err = run(
            Err(PrunedHistoryError::new("store down")),
            Instant::now() + Duration::from_secs(5),
            Duration::ZERO,
        )
        .await
        .expect_err("failed conclusion overrides result");
        assert_eq!(rpc_code(err), 4444);

        let err = run(Ok(()), Instant::now() + Duration::from_millis(80), Duration::from_secs(2))
            .await
            .expect_err("late execution fails");
        assert_eq!(rpc_code(err), 4444);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn identity_mismatches_and_hookless_view_are_enforced() {
        let (_, _, block) = api(None);
        let tx_hash = block.body().transactions[0].tx_hash();
        let serving = Arc::new(FakeHistory {
            block: Some(block.clone()),
            location: Some((1, block.hash(), 0)),
            ..Default::default()
        });
        let (api_with_hook, _, _) = api(Some(Arc::clone(&serving)));

        // Hook-less view never consults the hook.
        let hookless = api_with_hook.without_pruned_history();
        assert!(hookless.recovered_block(BlockId::number(1)).await.expect("local").is_none());
        assert!(
            hookless.transaction_and_block_and_maybe_bal(tx_hash).await.expect("local").is_none()
        );
        assert!(serving.calls.lock().expect("calls").is_empty());

        // Unset Safe/Finalized tags never consult the hook.
        for tag in [BlockNumberOrTag::Safe, BlockNumberOrTag::Finalized] {
            assert!(
                api_with_hook.recovered_block(BlockId::Number(tag)).await.expect("ok").is_none()
            );
        }
        assert!(serving.calls.lock().expect("calls").is_empty());

        // Hook-backed block and tx location succeed on match.
        let (source, served, bal) = api_with_hook
            .transaction_and_block_and_maybe_bal(tx_hash)
            .await
            .expect("ok")
            .expect("found");
        assert_eq!(served.hash(), block.hash());
        assert!(bal.is_none());
        assert!(matches!(source, TransactionSource::Block { index: 0, block_number: 1, .. }));

        // Wrong hash on returned block is refused as 4444.
        let wrong_hash = RecoveredBlock::new_sealed(
            SealedBlock::new_unchecked(block.clone_block(), B256::repeat_byte(0xee)),
            block.senders().to_vec(),
        );
        let (api_wrong, _, _) =
            api(Some(Arc::new(FakeHistory { block: Some(wrong_hash), ..Default::default() })));
        let err = api_wrong.recovered_block(BlockId::number(1)).await.expect_err("wrong hash");
        assert_eq!(rpc_code(err), 4444);

        // Wrong tx index at located position is refused as 4444.
        let (api_bad_idx, _, _) = api(Some(Arc::new(FakeHistory {
            block: Some(block),
            location: Some((1, served.hash(), 1)),
            ..Default::default()
        })));
        let err = api_bad_idx
            .transaction_and_block_and_maybe_bal(tx_hash)
            .await
            .expect_err("wrong index");
        assert_eq!(rpc_code(err), 4444);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replay_block_is_request_scoped_and_verifies_parent_hash() {
        let (_, genesis, block) = api(None);
        let serving = Arc::new(FakeHistory { block: Some(block.clone()), ..Default::default() });
        let (api_with_hook, _, _) = api(Some(Arc::clone(&serving)));

        // Outside a spawned task (`block_on`), replay tracking no-ops cleanly without panicking.
        assert!(api_with_hook.take_replay_block(block.parent_hash().into()).is_none());

        // Inside a spawned RPC task, `recovered_block(1)` records block 1 and `parent_hash` takes it.
        let api_task = api_with_hook.clone();
        let block_task = block.clone();
        tokio::spawn(async move {
            let loaded = api_task.recovered_block(BlockId::number(1)).await.expect("ok").unwrap();
            assert_eq!(loaded.hash(), block_task.hash());
            let taken = api_task.take_replay_block(block_task.parent_hash().into());
            assert_eq!(
                taken.as_ref().map(|b| b.hash()),
                Some(block_task.hash()),
                "same task requesting parent_hash must receive the recorded replay block"
            );
            assert!(
                api_task.take_replay_block(block_task.parent_hash().into()).is_none(),
                "replay block must be consumed once"
            );

            // Dropping the caller's Arc releases the block immediately; ReplayBlockCache holds
            // only a Weak reference and never pins full blocks after a non-trace request finishes.
            let unique = Arc::new(RecoveredBlock::clone(&block_task));
            api_task.record_replay_block(&unique);
            assert_eq!(
                Arc::strong_count(&unique),
                1,
                "replay cache must not hold a strong Arc to the block"
            );
            drop(unique);
            assert!(
                api_task.take_replay_block(block_task.parent_hash().into()).is_none(),
                "dropped block must not be pinned or returned for replay"
            );

            // Concurrent task must NOT inherit block 1 loaded by another task.
            let _held = api_task.recovered_block(BlockId::number(1)).await.expect("ok").unwrap();
            let other_api = api_task.clone();
            let other_parent: BlockId = block_task.parent_hash().into();
            let cross_task = tokio::spawn(async move { other_api.take_replay_block(other_parent) })
                .await
                .expect("join");
            assert!(
                cross_task.is_none(),
                "concurrent task must never inherit another task's block"
            );

            // `evm_env_at` (e.g. debug_traceCall / trace_call in a batch) clears the prior load.
            let _ = api_task.evm_env_at(BlockId::number(0)).await.expect("evm_env_at");
            assert!(
                api_task.take_replay_block(genesis.into()).is_none(),
                "evm_env_at must clear any prior recovered_block on the same task"
            );

            // Requesting the block's own hash (e.g. eth_simulateV1 / eth_callMany at end of block)
            // must NOT match parent_hash and must clear the slot.
            let _held = api_task.recovered_block(BlockId::number(1)).await.expect("ok").unwrap();
            assert!(
                api_task.take_replay_block(block_task.hash().into()).is_none(),
                "block's own hash must not match parent_hash"
            );
            assert!(
                api_task.take_replay_block(genesis.into()).is_none(),
                "mismatched take must still clear the slot"
            );
        })
        .await
        .expect("rpc task");
    }

    #[test]
    fn speculative_cancel_inspector_halts_long_compute_tx_on_stop_or_deadline() {
        let chain_spec = Arc::new(BaseChainSpec::mainnet());
        let evm_config = BaseEvmConfig::base(chain_spec);
        // Tight infinite loop: JUMPDEST PUSH1 0x00 JUMP (burns all gas with zero storage reads).
        let loop_code = Bytes::from_static(&[0x5b, 0x60, 0x00, 0x56]);
        let contract = Address::repeat_byte(0x42);
        let caller = Address::repeat_byte(0x11);

        let build_db = || {
            let provider = MockEthProvider::<BasePrimitives>::new();
            provider
                .add_account(caller, ExtendedAccount::new(0, U256::from(10_000_000_000_000u64)));
            provider.add_account(
                contract,
                ExtendedAccount::new(0, U256::ZERO).with_bytecode(loop_code.clone()),
            );
            TestEthApi::execution_db(Box::new(provider))
        };

        let tx: BaseTxEnvelope = TxLegacy {
            nonce: 0,
            gas_price: 1,
            gas_limit: 30_000_000,
            to: TxKind::Call(contract),
            ..Default::default()
        }
        .into_signed(Signature::test_signature())
        .into();
        let recovered = Recovered::new_unchecked(tx, caller);
        let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };

        // Case 1: stopped flag flips mid-transaction -> halts quickly instead of burning 30M gas.
        let stopped = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&stopped);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            trigger.store(true, Ordering::Release);
        });
        let mut db = build_db();
        let env = evm_config.evm_env(&header).expect("evm_env");
        let inspector = SpeculativeCancelInspector::new(
            Arc::clone(&stopped),
            Instant::now() + Duration::from_secs(30),
        );
        let mut evm = evm_config.evm_with_env_and_inspector(&mut db, env, inspector);
        let started = Instant::now();
        let outcome = evm.transact(evm_config.tx_env(&recovered));
        let elapsed = started.elapsed();
        flipper.join().expect("flipper");
        assert!(outcome.is_err(), "stopped flag must abort long compute tx with error");
        assert!(evm.inspector().cancelled, "inspector must record cancellation");
        assert!(
            elapsed < Duration::from_secs(2),
            "long compute tx halted promptly on stop: {elapsed:?}"
        );

        // Case 2: deadline expires mid-transaction -> halts quickly.
        let mut db = build_db();
        let env = evm_config.evm_env(&header).expect("evm_env");
        let inspector = SpeculativeCancelInspector::new(
            Arc::new(AtomicBool::new(false)),
            Instant::now() + Duration::from_millis(5),
        );
        let mut evm = evm_config.evm_with_env_and_inspector(&mut db, env, inspector);
        let started = Instant::now();
        let outcome = evm.transact(evm_config.tx_env(&recovered));
        let elapsed = started.elapsed();
        assert!(outcome.is_err(), "expired deadline must abort long compute tx with error");
        assert!(evm.inspector().cancelled, "inspector must record deadline cancellation");
        assert!(
            elapsed < Duration::from_secs(2),
            "long compute tx halted promptly on deadline: {elapsed:?}"
        );
    }
}
