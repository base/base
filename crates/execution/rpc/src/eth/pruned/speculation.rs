//! Speculative execution read-ahead, task-scoped weak [`ReplayBlockCache`], and mid-tx
//! [`SpeculativeCancelInspector`].
//!
//! Enforces T6 bounds on speculative passes:
//! - [`ReplayBlockCache`] holds `Weak<RecoveredBlock<B>>` keyed by `(tokio::task::Id, parent_hash)`
//!   so non-trace RPCs never pin full blocks in memory and `trace_call` / `debug_traceCall` can
//!   never replay an unrelated request's block `N + 1`.
//! - [`SpeculativeCancelInspector`] halts long compute-only speculative transactions every
//!   [`SPECULATIVE_CANCEL_CHECK_STRIDE`] EVM steps on stop or deadline.

use std::{
    num::NonZeroUsize,
    sync::{
        Arc, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use alloy_consensus::BlockHeader;
use alloy_eips::BlockId;
use reth_primitives_traits::RecoveredBlock;
use reth_rpc_eth_api::{RpcConvert, RpcNodeCore};
use reth_rpc_eth_types::StateCacheDb;
use reth_storage_api::{ProviderBlock, StateProviderBox};
use revm::{
    Inspector,
    context_interface::{ContextError, ContextTr},
    interpreter::{Interpreter, interpreter_types::LoopControl},
};

use crate::BaseEthApi;

/// Maximum per-task recovered blocks remembered between a request's block load and its immediate
/// `spawn_with_state_at_block(parent_hash, ...)` call.
pub const RECENT_REPLAY_BLOCKS: NonZeroUsize = NonZeroUsize::new(256).expect("non-zero");

/// Per-task cache of the most recently loaded recovered block awaiting a speculative trace replay,
/// paired with an optional transaction count limit (`Some(index + 1)` for `debug_traceTransaction`,
/// `None` for whole-block traces).
///
/// Stores [`Weak`] references so non-trace requests (`eth_getBlockBy*`, `eth_getBlockReceipts`,
/// finished tasks) never pin full blocks or sender vectors in memory once the caller drops its
/// [`Arc`]; active trace handlers still hold the strong [`Arc`] across
/// `spawn_with_state_at_block(block.parent_hash(), ...)`.
pub type ReplayBlockCache<B> =
    std::sync::Mutex<lru::LruCache<tokio::task::Id, (Weak<RecoveredBlock<B>>, Option<usize>)>>;

/// Recovered block and optional transaction prefix cap passed to `PrunedHistory::state_at` for
/// speculative trace read-ahead.
#[derive(Debug)]
pub struct ReplayHint<B: reth_primitives_traits::Block> {
    /// Recovered block `parent + 1` to replay ahead of the trace.
    pub block: Arc<RecoveredBlock<B>>,
    /// Maximum prefix of transactions to replay (`Some(index + 1)` for single-tx traces, `None`
    /// for whole-block traces).
    pub max_txs: Option<usize>,
}

/// EVM opcode steps between cancellation and deadline checks inside a speculative transaction.
/// Must be a power of two so the step mask stays branch-free.
pub const SPECULATIVE_CANCEL_CHECK_STRIDE: u64 = 4096;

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

/// Speculative driver paired with a pruned state session.
///
/// Runs the same execution against guessed values to discover and launch archive reads
/// concurrently ahead of the real execution; its result is discarded.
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

impl<N: RpcNodeCore, Rpc: RpcConvert> BaseEthApi<N, Rpc> {
    /// Records a weak reference to `block` for whole-block speculative replay on the current
    /// Tokio task.
    pub fn record_replay_block(&self, block: &Arc<RecoveredBlock<ProviderBlock<N::Provider>>>) {
        self.record_replay_block_inner(block, None);
    }

    /// Records a weak reference to `block` capped to its first `max_txs` transactions (for
    /// single-transaction traces like `debug_traceTransaction` at index `max_txs - 1`).
    pub fn record_replay_block_until(
        &self,
        block: &Arc<RecoveredBlock<ProviderBlock<N::Provider>>>,
        max_txs: usize,
    ) {
        self.record_replay_block_inner(block, Some(max_txs));
    }

    fn record_replay_block_inner(
        &self,
        block: &Arc<RecoveredBlock<ProviderBlock<N::Provider>>>,
        max_txs: Option<usize>,
    ) {
        if self.pruned_history().is_none() {
            return;
        }
        if let Some(id) = tokio::task::try_id() {
            self.inner
                .replay_blocks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .put(id, (Arc::downgrade(block), max_txs));
        }
    }

    /// Caps the current Tokio task's already-recorded replay block to its first `max_txs`
    /// transactions (used by `eth_callMany` after `recovered_block` records the full block).
    pub fn cap_replay_block(&self, max_txs: usize) {
        if self.pruned_history().is_none() {
            return;
        }
        if let Some(id) = tokio::task::try_id()
            && let Some((_, cap)) =
                self.inner.replay_blocks.lock().unwrap_or_else(PoisonError::into_inner).get_mut(&id)
        {
            *cap = Some(max_txs);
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
    pub fn take_replay_block(&self, at: BlockId) -> Option<ReplayHint<ProviderBlock<N::Provider>>> {
        self.pruned_history()?;
        let id = tokio::task::try_id()?;
        let (weak, max_txs) =
            self.inner.replay_blocks.lock().unwrap_or_else(PoisonError::into_inner).pop(&id)?;
        let block = weak.upgrade()?;
        matches!(at, BlockId::Hash(h) if h.block_hash == block.parent_hash())
            .then_some(ReplayHint { block, max_txs })
    }

    /// Spawns background speculative execution passes against `speculator` until it stops,
    /// finishes, or hits `deadline`.
    ///
    /// Concurrency is bounded by the [`PrunedHistory`] implementation returning `Some(speculator)`:
    /// [`Speculator`] instances must carry a bounded runner permit (for example
    /// `ArchiveHistory::speculative_runners`) so blocked passes cannot starve Tokio's blocking pool.
    pub fn spawn_speculative_passes(
        &self,
        speculator: Arc<dyn Speculator>,
        pass: SpeculativePass<Self>,
        deadline: Instant,
    ) {
        let api = self.clone();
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
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use alloy_consensus::{Header, SignableTransaction, TxLegacy};
    use alloy_primitives::{Address, Bytes, Signature, TxKind, U256};
    use base_common_consensus::{BasePrimitives, BaseTxEnvelope};
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use reth_evm::{ConfigureEvm, Evm};
    use reth_primitives_traits::Recovered;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_rpc_eth_api::helpers::{LoadBlock, LoadState};

    use super::{
        super::tests::{FakeHistory, TestEthApi, api},
        *,
    };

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
                taken.as_ref().map(|h| (h.block.hash(), h.max_txs)),
                Some((block_task.hash(), None)),
                "same task requesting parent_hash must receive the recorded replay block"
            );
            assert!(
                api_task.take_replay_block(block_task.parent_hash().into()).is_none(),
                "replay block must be consumed once"
            );

            // Single-transaction traces cap speculative replay to `tx_index + 1`.
            api_task.record_replay_block_until(&loaded, 3);
            let bounded = api_task.take_replay_block(block_task.parent_hash().into());
            assert_eq!(
                bounded.as_ref().map(|h| (h.block.hash(), h.max_txs)),
                Some((block_task.hash(), Some(3))),
                "record_replay_block_until must carry max_txs to state_at"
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
