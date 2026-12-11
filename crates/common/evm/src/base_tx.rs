//! Enshrined Base transaction execution.
//!
//! [`TxBaseExecutor`] runs the full Base transaction directly against the
//! block-execution journal. The *pre-call* pipeline runs around (not inside) an
//! EVM call frame: it authorizes the sender and payer, validates and advances
//! the transaction's 2D nonce, charges the Base transaction intrinsic gas schedule,
//! validates the fee caps, installs the transaction's delegation entry, and
//! pre-charges the gas payer. It then publishes the [transaction context]
//! (sender / payer / actor id) and dispatches the transaction's `calls` as real
//! EVM call frames, settling the final fee and refunding unused gas afterwards.
//!
//! Pre-call storage access goes through a gas-free [`JournalStorageProvider`], so
//! the enshrined schedule is the single source of gas accounting for the pre-call
//! work (no EIP-2929/2200 double-counting); the `calls` themselves are metered by
//! the EVM under the standard gas rules, drawing from a single pool of
//! `gas_limit - sender_intrinsic_gas`. The executor is invoked from
//! [`BaseEvm::transact_raw`] when the transaction is a Base transaction,
//! bypassing the mainnet single-frame handler.
//!
//! # Call execution
//!
//! `calls` is a two-level structure (`Vec<Vec<Call>>`): an ordered list of
//! **phases**, each an ordered list of calls. Phases draw from a single gas pool
//! and commit independently in sequence; the calls within a phase are atomic
//! (all-or-nothing). If any call in a phase reverts, that phase's state changes are discarded and every later phase is
//! skipped, but the gas already consumed is still charged and the transaction is
//! still included (nonce consumed, fee paid). Each call is dispatched from
//! `sender` to `call.to` with `msg.value == call.value` and `tx.origin == sender`.
//! Each call frame is given the whole remaining pool; as for any EVM frame, a
//! call that halts exceptionally (anything but `REVERT`) consumes all of it.
//!
//! Dispatching a call draws EIP-2929 account-access gas from the pool as a
//! `CALL` would: the cold account access cost for a cold `call.to` or the warm
//! access cost for a warm one, and the same again for the target of an EIP-7702
//! delegation at `call.to`. The precompiles, the coinbase, the
//! sender, the payer, and every account the pre-call pipeline touched start
//! warm.
//!
//! # Scope
//!
//! The number of committed phases (`committedPhases`) is reported on the
//! Base transaction receipt; the overall transaction status (all-phases-succeeded vs
//! reverted) is reported through the returned [`ExecutionResult`] variant
//! ([`ExecutionResult::Success`] vs [`ExecutionResult::Revert`]).
//!
//! [transaction context]: TxContextStorage
//! [`BaseEvm::transact_raw`]: crate::BaseEvm

use alloc::{boxed::Box, rc::Rc};

use alloy_evm::{Database as AlloyDatabase, EvmInternals};
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use base_common_consensus::{Predeploys, TxBaseConstants};
use base_common_precompiles::{NonceManagerStorage, TxContextStorage};
use base_execution_base_tx::{
    FeeCheck, FeeError, IntrinsicGas, NonceMode, NonceValidator, ResolvedSender,
    TransactionAuthorizer, TxBaseGasSchedule,
};
use base_precompile_storage::{JournalStorageProvider, StorageCtx};
use revm::{
    Inspector,
    context::{BlockEnv, LocalContextTr, TxEnv, journaled_state::account::JournaledAccountTr},
    context_interface::{
        Block, Cfg, ContextTr, JournalTr,
        context::take_error,
        result::{EVMError, ExecutionResult, InvalidTransaction, Output, ResultGas, SuccessReason},
    },
    handler::{EthFrame, EvmTr, FrameResult, Handler, PrecompileProvider},
    inspector::{InspectorEvmTr, InspectorHandler, JournalExt},
    interpreter::{
        CallInput, CallInputs, CallOutcome, CallScheme, CallValue, FrameInput, Gas,
        InstructionResult, InterpreterResult, SharedMemory,
        gas::{COLD_ACCOUNT_ACCESS_COST, WARM_STORAGE_READ_COST},
        interpreter::EthInterpreter,
        interpreter_action::FrameInit,
    },
    primitives::{KECCAK_EMPTY, hardfork::SpecId},
    state::Bytecode,
};

use crate::{
    BaseContext, BaseContextTr, BaseEvm, BaseFeature, BaseHaltReason, BaseSpecId, BaseTime,
    BaseTransaction, BaseTransactionError, BaseTxTr, L1BlockInfo, MeteredGas,
    TxBaseCommittedPhases, TxBaseExecutionMode, handler::BaseHandler,
};

/// EIP-3529 maximum gas refund quotient: refunds are capped at `gas_used / 5`.
/// Base is post-London, so this is constant across all live specs.
const MAX_REFUND_QUOTIENT: u64 = 5;

/// Maximum number of bisection steps the [`TxBaseExecutor::simulate`] gas-limit
/// search runs before returning the tightest verified-feasible pool it has found.
/// The `POOL_SEARCH_TOLERANCE_PER_MILLE` early exit normally terminates the
/// search in far fewer steps; this is a hard backstop against pathological ranges.
const POOL_SEARCH_MAX_ITERS: u32 = 16;

/// Early-exit tolerance (in parts-per-thousand) for the gas-limit search: once the
/// `(highest - lowest)` window is within this fraction of `highest`, the search
/// stops and returns `highest` (a verified-feasible pool). Mirrors the standard
/// reth/geth estimator's 1.5% `ESTIMATE_GAS_ERROR_RATIO`.
const POOL_SEARCH_TOLERANCE_PER_MILLE: u64 = 15;

/// The resolved pre-call context of a Base transaction: the authorized
/// sender and payer, and the gas/fee parameters needed to dispatch `calls` and
/// settle the fee.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TxBaseOutcome {
    /// The resolved transaction sender (the account dispatching `calls`).
    pub sender: Address,
    /// The resolved gas payer (the sender, for self-pay).
    pub payer: Address,
    /// The transaction's `gas_limit` (the sender-signed budget for sender
    /// authentication, intrinsic costs, account changes, and call execution).
    pub gas_limit: u64,
    /// Sender-intrinsic gas (intrinsic gas excluding payer authentication).
    pub sender_intrinsic: u64,
    /// EIP-7623 sender-side calldata floor: the minimum gas the transaction is
    /// metered against `gas_limit` regardless of how little its `calls` execute.
    /// `gas_limit` is guaranteed `>= sender_floor` (the transaction is rejected
    /// otherwise).
    pub sender_floor: u64,
    /// Payer-authentication gas charged to the payer on top of `gas_limit`,
    /// also used for the pre-charge and the EIP-7825 cap.
    pub payer_auth_cost: u64,
    /// Gas available to `calls` (`gas_limit - sender_intrinsic`).
    pub execution_gas_available: u64,
    /// EIP-1559 effective gas price for the transaction.
    pub effective: u128,
    /// Block base fee per gas.
    pub base_fee: u128,
    /// Whether the sender's protocol (basic) account nonce must be bumped
    /// (`nonce_key == 0`).
    pub bump_protocol_nonce: bool,
}

impl TxBaseOutcome {
    /// Applies the EIP-7623 floor to the sender portion of metered gas.
    #[must_use]
    pub const fn floored_sender_gas(&self, sender_gas: u64) -> u64 {
        if sender_gas < self.sender_floor { self.sender_floor } else { sender_gas }
    }

    /// Total metered gas for `sender_gas` of sender work, payer authentication
    /// included. Payer authentication already prices its bytes at the floor
    /// rate, so only the sender portion is floored:
    ///
    /// ```text
    /// max(sender_gas, sender_floor) + payer_auth_cost
    /// ```
    #[must_use]
    pub const fn metered_gas(&self, sender_gas: u64) -> u64 {
        self.floored_sender_gas(sender_gas).saturating_add(self.payer_auth_cost)
    }
}

/// The result of dispatching a Base transaction's `calls`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CallsResult {
    /// Total regular gas consumed by dispatched calls (across all phases,
    /// including the gas spent by a reverting phase up to its revert).
    call_gas_spent: u64,
    /// Net gas refund accumulated across all committed (successful) phases,
    /// pre-cap. This is the standard transaction-level refund counter: every
    /// call's `Gas::refunded()` (which may be negative — e.g. re-dirtying a slot
    /// a prior call cleared) is summed signed across the whole transaction, so
    /// offsetting SSTORE refunds cancel exactly as they would under a single
    /// continuous EVM execution. It is clamped to `>= 0` and capped per
    /// EIP-3529 only once, in [`TxBaseExecutor::settle_fees`].
    refund: i64,
    /// `true` if any phase reverted; later phases are then skipped.
    reverted: bool,
    /// The return data of the call that reverted the transaction, or on success
    /// the return data of the last call (empty when `calls` was empty), which
    /// is what a Base transaction `eth_call` returns.
    output: Bytes,
    /// Number of leading phases in `calls` that committed. Phases run in order
    /// and stop at the first revert, so every phase at or after this index
    /// reverted or was skipped. This is the Base transaction receipt's `committedPhases`.
    committed_phases: u64,
}

/// Executes enshrined Base transactions against the block-execution journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TxBaseExecutor;

impl TxBaseExecutor {
    /// Payer published to the `TxContext` precompile when simulating an open
    /// payer transaction before any payer has signed (its `payer_auth` does not
    /// recover).
    ///
    /// The real payer is unknown, so the estimate prices a payer with no prior
    /// state: the address is derived from the payer signature hash and the
    /// simulated block number, so it differs per transaction and per block and
    /// state cannot be placed at the simulated payer in advance without
    /// knowing the request and predicting the block it will be estimated at —
    /// which excludes the blanket attack of crediting one fixed public
    /// address. A caller who wants calls priced against a payer's real state
    /// supplies the payer's signature. The context cannot carry the zero
    /// address, which would read back as `tx.origin` (the sender).
    pub fn unsigned_open_payer(
        signed: &base_common_consensus::TxBaseSigned,
        sender: Address,
        block_number: U256,
    ) -> Address {
        let mut preimage = [0u8; 64];
        preimage[..32].copy_from_slice(signed.tx().payer_signature_hash(sender).as_slice());
        preimage[32..].copy_from_slice(&block_number.to_be_bytes::<32>());
        Address::from_word(keccak256(preimage))
    }

    /// Executes the Base transaction currently set on `evm`, mutating the
    /// journal in place and returning the [`ExecutionResult`]. A success result
    /// is returned for an included transaction whether or not its `calls`
    /// reverted ([`ExecutionResult::Revert`] reports a phase revert); only a
    /// *validity* failure surfaces an [`EVMError`], reverting all journal writes
    /// via a checkpoint so the transaction is not included.
    ///
    /// Honors `cfg.disable_fee_charge` exactly like the standard handler does for
    /// other transaction types. Signature verification, nonce validation and the
    /// fee-cap sanity check still run and the sender's protocol nonce is still
    /// bumped, but the payer's balance is not checked against the worst-case fee
    /// (revm's `calculate_caller_fee` returns before `ensure_enough_balance` under
    /// the flag), the payer is neither pre-charged nor settled (no fee reaches the
    /// payer, the vaults, or the beneficiary), and the result reports the
    /// **metered** gas net of the EIP-3529-capped refund
    /// ([`Self::metered_gas_used`]) rather than the gas-limit-billing reservation.
    pub fn execute<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
    ) -> Result<ExecutionResult<BaseHaltReason>, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        I: Inspector<BaseContext<DB>>,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug + JournalExt,
            >,
    {
        // Discard any committed phase count a previous transaction may have leaked
        // into the thread-local slot (e.g. via a panic caught between its `set` and
        // the `transact` caller's `take`), so this transaction's result can only
        // ever carry its own count. See [`TxBaseCommittedPhases`] panic safety.
        TxBaseCommittedPhases::clear();
        MeteredGas::clear();

        // The signed envelope is cloned out of the context because the pipeline
        // borrows `ctx` mutably (journal/account access) while needing the
        // envelope's fields throughout. The clone deep-copies the account-change
        // and call vectors; the auth blobs are ref-counted `Bytes`.
        let signed = evm
            .ctx()
            .tx()
            .base_tx_parts()
            .ok_or_else(|| BaseTransactionError::base_tx("transaction is not a Base transaction"))?
            .signed
            .clone();

        let ctx = evm.ctx_mut();
        let chain_id = ctx.cfg().chain_id();

        // Consensus-critical cross-chain-replay guard. The sender and payer
        // signature hashes commit to the transaction body's *embedded* `chain_id`,
        // not the local chain, so a signature produced for another chain verifies
        // bit-for-bit when the identical bytes are executed here. `validate_static`
        // rejects a chain-id mismatch at pool admission, but block inclusion
        // (direct build / Engine delivery / singular-batch derivation, which
        // preserves the original raw bytes) bypasses the pool. The equality MUST be
        // enforced here — the enshrined pipeline is the only choke point every
        // inclusion path shares — so a foreign-chain envelope cannot advance the
        // sender's nonce or charge their balance locally. Unlike ordinary typed
        // transactions, the Base transaction path bypasses revm's
        // `validate_against_state_and_deduct_caller` (see the L1BlockInfo refresh
        // below), so it does not inherit that path's chain-id check.
        if signed.tx().chain_id != chain_id {
            return Err(BaseTransactionError::base_tx("chain id mismatch").into());
        }

        let spec = ctx.cfg().spec();
        // Consensus-critical: the Base transaction type exists only from
        // Everest. Every ingress path gates it, but a block delivered by the
        // Engine API or P2P reaches execution directly.
        if !spec.is_feature_enabled(BaseFeature::TxBase) {
            return Err(Self::not_active_error().into());
        }
        // Consensus-critical: a clamped timestamp would silently shift the expiry
        // validation in the authorizer and nonce validator, so reject rather than
        // saturate. Block timestamps never approach `u64::MAX` in practice.
        let now: u64 = ctx
            .block()
            .timestamp()
            .try_into()
            .map_err(|_| BaseTransactionError::base_tx("block timestamp exceeds u64"))?;
        // Everest implies Denim, so `tx[1]` has already written this block's
        // millisecond part to `BaseTime`. Read through the database so the slot
        // is not warmed in the transaction's journal.
        let timestamp_millis_part =
            BaseTime::fetch_timestamp_millis_part(ctx.journal_mut().db_mut())
                .map_err(EVMError::Database)?;
        let now_ms = BaseTime { timestamp_millis_part }.timestamp_ms(now);
        let base_fee: u128 = u128::from(ctx.block().basefee());
        let block_number = ctx.block().number();
        // Reuse the original wire bytes captured during `from_encoded_tx` instead
        // of re-encoding: this avoids an allocation and the assumption that
        // re-encoding is byte-identical, which matters because the L1 data fee
        // is priced from these bytes.
        let encoded =
            ctx.tx().enveloped_tx().cloned().ok_or_else(|| {
                BaseTransactionError::base_tx("missing enveloped transaction bytes")
            })?;

        // Refresh the cached L1 block info for this block so the L1 and operator
        // fee components route correctly (the mainnet handler does this in
        // `validate_against_state_and_deduct_caller`; the Base transaction path bypasses it).
        if ctx.chain().l2_block != Some(block_number) {
            let fetched = L1BlockInfo::try_fetch(ctx.journal_mut().db_mut(), block_number, spec)
                .map_err(EVMError::Database)?;
            *ctx.chain_mut() = fetched;
        }

        let outcome = match Self::authorize_and_apply(ctx, &signed, now_ms, base_fee) {
            Ok(outcome) => outcome,
            Err(err) => {
                Self::discard_transaction_state(evm);
                return Err(err);
            }
        };

        // Consume the sender's nonce and publish the sender as `tx.origin`, then
        // pre-charge the payer the worst-case fee (so `calls` cannot spend the gas
        // reservation) unless fee charging is disabled, as it is for `eth_call`,
        // `eth_estimateGas` and unvalidated `eth_simulateV1`.
        let fee_charge_disabled = ctx.cfg().is_fee_charge_disabled();
        if let Err(err) = Self::consume_sender_nonce(ctx, &outcome) {
            Self::discard_transaction_state(evm);
            return Err(err);
        }
        let prepay = if fee_charge_disabled {
            U256::ZERO
        } else {
            match Self::prepay(ctx, &outcome, &encoded, spec) {
                Ok(prepay) => prepay,
                Err(err) => {
                    Self::discard_transaction_state(evm);
                    return Err(err);
                }
            }
        };

        // Mirror the mainnet handler's `load_accounts` pre-execution step, which
        // the Base transaction path bypasses: set the journal's EVM spec id and warm the
        // precompiles and (EIP-3651) the coinbase before dispatching calls, so a
        // call is charged identically to one in a normal transaction on the same
        // chain.
        if let Err(err) = Self::warm_pre_call_accounts(evm, &outcome) {
            Self::discard_transaction_state(evm);
            return Err(err);
        }

        let inspection =
            Self::start_inspection(evm, outcome.sender, encoded.clone(), outcome.gas_limit);
        let calls =
            match Self::execute_calls(evm, &signed, &outcome, outcome.execution_gas_available) {
                Ok(calls) => calls,
                Err(err) => {
                    Self::end_inspection(
                        evm,
                        inspection,
                        true,
                        Bytes::new(),
                        outcome.gas_limit,
                        outcome.gas_limit,
                    );
                    Self::discard_transaction_state(evm);
                    return Err(err);
                }
            };

        // With fee charging disabled nothing was pre-charged, so there is nothing
        // to settle: report the metered gas, as `eth_call` does for every other
        // transaction type, instead of the reservation that would have been billed.
        let gas_used = if fee_charge_disabled {
            Self::metered_gas_used(&outcome, &calls)
        } else {
            match Self::settle_fees(evm.ctx_mut(), &outcome, &calls, prepay, &encoded) {
                Ok(gas_used) => gas_used,
                Err(err) => {
                    Self::end_inspection(
                        evm,
                        inspection,
                        calls.reverted,
                        calls.output.clone(),
                        outcome.gas_limit,
                        outcome.gas_limit,
                    );
                    Self::discard_transaction_state(evm);
                    return Err(err);
                }
            }
        };

        Self::end_inspection(
            evm,
            inspection,
            calls.reverted,
            calls.output.clone(),
            outcome.gas_limit,
            gas_used,
        );
        let ctx = evm.ctx_mut();

        let logs = ctx.journal_mut().take_logs();

        ctx.journal_mut().commit_tx();
        ctx.chain_mut().clear_tx_l1_cost();

        // Parity with the mainnet handler's post-commit cleanup: reclaim the
        // `LocalContext` shared-memory buffer and drain the frame stack so no
        // stale state leaks into the next transaction when the `BaseEvm` is
        // reused across a block.
        evm.ctx().local_mut().clear();
        evm.frame_stack().clear();

        // Hand the committed phase count to the caller of `Evm::transact`, which
        // takes it on this thread as soon as the call returns and carries it with
        // the execution result to the receipt builder (see
        // [`TxBaseCommittedPhases`]). `transact` can only return a
        // `ResultAndState`, whose `output` already carries the transaction's revert
        // data. Published as the last step before returning — after the transaction
        // is fully settled and committed — so neither a `settle_fees` error nor a
        // panic in the journal teardown above can leave a stale count in the slot
        // for the next transaction; only the allocation-free result construction
        // below runs before the caller's `take`.
        TxBaseCommittedPhases::set(calls.committed_phases);
        // Likewise the metered gas, for the builder's transaction events: what this
        // transaction would have been billed without gas-limit billing, and the
        // payer-authentication gas the reserved budget adds on top of `gas_limit`.
        MeteredGas {
            gas_used: Self::metered_gas_used(&outcome, &calls),
            payer_auth_gas_reserved: Some(outcome.payer_auth_cost),
        }
        .set();

        // `gas_used` is already final: the billed budget under gas-limit billing (no refund at
        // all), otherwise metered gas net of the EIP-3529-capped refund (see `billable_gas` and
        // `metered_gas_used`). The `refunded` counter is therefore left 0.
        let result_gas = ResultGas::new_with_state_gas(gas_used, 0, 0, 0);
        if calls.reverted {
            // The transaction is still included (nonce consumed, fee paid). Logs
            // from phases that committed before the reverting phase survive.
            Ok(ExecutionResult::Revert { gas: result_gas, logs, output: calls.output })
        } else {
            Ok(ExecutionResult::Success {
                reason: SuccessReason::Return,
                gas: result_gas,
                logs,
                output: Output::Call(calls.output),
            })
        }
    }

    /// Read-only gas estimation for a Base transaction — the
    /// `eth_estimateGas` / `eth_call` path. Runs the same account-change apply,
    /// intrinsic-gas, and phased-`calls` pipeline as
    /// [`Self::execute`] to measure gas, then reverts every journal write so no
    /// state is committed.
    ///
    /// Unlike [`Self::execute`] it performs **no signature verification** and
    /// **no fee settlement**: like `eth_call`/`eth_estimateGas` for every other
    /// transaction type, estimation simulates from the request's `from` without a
    /// signature. This entrypoint is reachable only from the read-only RPC
    /// simulation path; block execution and txpool admission always go through
    /// [`Self::execute`] with full verification.
    ///
    /// Both the default-EOA (empty-`sender`) path and a named sender are
    /// supported. No signature is ever verified, but the auth blobs must have
    /// the shape [`TransactionAuthorizer::check`] accepts.
    ///
    /// In [`TxBaseExecutionMode::Call`] the calls run once at the
    /// transaction's gas limit and the reported gas is that run's metered gas.
    /// In [`TxBaseExecutionMode::Simulate`] the reported gas is the searched
    /// gas limit at which the calls succeed.
    ///
    /// Under gas-limit billing the `Simulate` figure is the sender's budget only:
    /// it leaves out payer authentication, which settlement adds on top as
    /// `payer_auth_cost`, so it can be used directly as `gas_limit`. The `Call`-mode
    /// figure (and [`Self::simulate_single_run`]) still includes
    /// `payer_auth_cost`; no RPC exposes it as a gas limit today.
    pub fn simulate<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
    ) -> Result<ExecutionResult<BaseHaltReason>, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        I: Inspector<BaseContext<DB>>,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug + JournalExt,
            >,
    {
        // Simulation settles nothing and publishes no metered gas, but it still runs on
        // a thread that may later `take()`: clear the slot so an unread value from an
        // earlier transaction cannot be attributed to a later one.
        MeteredGas::clear();

        // Clone the envelope before taking a mutable borrow of `ctx` (same
        // pattern as `execute`).
        let (signed, mode) = evm
            .ctx()
            .tx()
            .base_tx_parts()
            .map(|parts| (parts.signed.clone(), parts.mode))
            .ok_or_else(|| {
                BaseTransactionError::base_tx("transaction is not a Base transaction")
            })?;

        let ctx = evm.ctx_mut();
        if !ctx.cfg().spec().is_feature_enabled(BaseFeature::TxBase) {
            return Err(Self::not_active_error().into());
        }
        let from = ctx.tx().base.caller;
        let base_fee: u128 = u128::from(ctx.block().basefee());
        let encoded =
            ctx.tx().enveloped_tx().cloned().ok_or_else(|| {
                BaseTransactionError::base_tx("missing enveloped transaction bytes")
            })?;

        let outcome = match Self::simulate_resolve(ctx, &signed, from, base_fee) {
            Ok(outcome) => outcome,
            Err(err) => {
                Self::discard_transaction_state(evm);
                return Err(err);
            }
        };

        // Dispatch `calls` from the resolved sender so `tx.origin` reads correctly
        // and bump its protocol nonce, as the execution path does.
        if let Err(err) = Self::consume_sender_nonce(evm.ctx_mut(), &outcome) {
            Self::discard_transaction_state(evm);
            return Err(err);
        }

        // Warm precompiles/coinbase and set the journal spec id exactly as
        // [`Self::execute`] does, so the simulated `calls` are charged the same
        // warm-access gas a real execution would — keeping the estimate aligned.
        if let Err(err) = Self::warm_pre_call_accounts(evm, &outcome) {
            Self::discard_transaction_state(evm);
            return Err(err);
        }
        let inspection = Self::start_inspection(evm, outcome.sender, encoded, outcome.gas_limit);

        let ceiling_pool = outcome.execution_gas_available;
        if mode == TxBaseExecutionMode::Call {
            return Self::simulate_single_run(evm, &signed, &outcome, inspection, ceiling_pool);
        }

        // The estimate must return a gas *limit* that guarantees execution
        // succeeds, not the net charge. Two effects make that more than the gas a
        // single happy-path run consumes:
        //
        // 1. Refunds are credited to the payer *after* execution, so they never
        //    rejoin the call pool; the limit must cover the gross call spend.
        // 2. EIP-150 lets a `CALL` forward at most 63/64 of the gas available at
        //    the call site. The calls are measured here against a large pool (the
        //    request's `gas_limit`, defaulting to the block gas limit), so a
        //    contract that forwards "all but 1/64" across nested calls would, at a
        //    tighter `gas_limit == estimate`, forward less and could starve a deep
        //    callee — OOG-ing even though this simulation succeeded.
        //
        // Rather than guess a headroom factor, search for the minimum call pool at
        // which the calls still succeed — re-dispatching them at candidate pools
        // over fresh journal checkpoints (each reverted), exactly as standard
        // `eth_estimateGas` binary-searches the gas limit. The resolved sender,
        // installed delegation, and warmed accounts above are shared by every
        // probe, so only the call pool varies. Determinism of the Base transaction schedule
        // keeps the search to a handful of iterations.
        //
        // First run at the request's full pool: measures the baseline call spend
        // and decides whether the transaction can succeed at all. Probed under a
        // nested checkpoint so its writes (and logs) are rolled back before the
        // search reuses the resolved state.
        //
        // Probes are implementation details of gas estimation, not user-visible
        // executions. Suppress inspection while probing so `debug_traceCall`
        // records only the final canonical run rather than every bisection
        // candidate.
        let inspect = core::mem::replace(&mut evm.inspect, false);
        let ceiling = match Self::probe_calls(evm, &signed, &outcome, ceiling_pool) {
            Ok(ceiling) => ceiling,
            Err(err) => {
                evm.inspect = inspect;
                Self::end_inspection(
                    evm,
                    inspection,
                    true,
                    Bytes::new(),
                    outcome.gas_limit,
                    outcome.gas_limit,
                );
                Self::discard_transaction_state(evm);
                return Err(err);
            }
        };

        // A revert/halt even at the full pool is a genuine failure (not a gas
        // shortfall the search could fix): surface it like standard
        // `eth_estimateGas`. Re-run once un-reverted to capture the revert output
        // and any logs the committed phases emitted before the failing phase.
        if ceiling.reverted {
            evm.inspect = inspect;
            return Self::simulate_single_run(evm, &signed, &outcome, inspection, ceiling_pool);
        }

        let feasible_pool = match Self::search_estimate_pool(
            evm,
            &signed,
            &outcome,
            ceiling.call_gas_spent,
            ceiling_pool,
        ) {
            Ok(pool) => pool,
            Err(err) => {
                evm.inspect = inspect;
                Self::end_inspection(
                    evm,
                    inspection,
                    true,
                    Bytes::new(),
                    outcome.gas_limit,
                    outcome.gas_limit,
                );
                Self::discard_transaction_state(evm);
                return Err(err);
            }
        };

        // Final canonical run at the chosen pool (un-reverted) to capture the logs
        // and output at the returned gas limit, then discard all simulated state.
        evm.inspect = inspect;
        let final_calls = match Self::execute_calls(evm, &signed, &outcome, feasible_pool) {
            Ok(final_calls) => final_calls,
            Err(err) => {
                Self::end_inspection(
                    evm,
                    inspection,
                    true,
                    Bytes::new(),
                    outcome.gas_limit,
                    outcome.gas_limit,
                );
                Self::discard_transaction_state(evm);
                return Err(err);
            }
        };
        let logs = evm.ctx_mut().journal_mut().take_logs();

        // gas_limit = max(intrinsic + feasible_pool, sender_floor) + payer_auth_cost.
        // The on-chain call pool at this limit is `gas_limit - intrinsic` (payer
        // authentication is billed on top of the limit, not drawn from the pool),
        // so it is at least `feasible_pool` — the verified-feasible amount — and
        // the limit also covers the net charge (which never exceeds it). The
        // EIP-7623 floor raises the returned limit for a data-heavy transaction so
        // it is never rejected at admission (`gas_limit >= sender_floor`).
        //
        // Under gas-limit billing the declared limit is billed as-is and payer
        // authentication is billed on top of it, so folding `payer_auth_cost`
        // into the returned limit would charge it twice. The estimate is then the
        // sender budget alone: a transaction submitted at `gas_limit = estimate`
        // settles exactly `estimate + payer_auth_cost`, the reserved budget.
        let sender_budget =
            outcome.floored_sender_gas(outcome.sender_intrinsic.saturating_add(feasible_pool));
        let estimate_gas =
            if evm.ctx().cfg().spec().is_feature_enabled(BaseFeature::GasLimitBilling) {
                sender_budget
            } else {
                sender_budget.saturating_add(outcome.payer_auth_cost)
            };
        Self::end_inspection(
            evm,
            inspection,
            final_calls.reverted,
            final_calls.output.clone(),
            outcome.gas_limit,
            estimate_gas,
        );
        Self::discard_transaction_state(evm);
        let result_gas = ResultGas::new_with_state_gas(estimate_gas, 0, 0, 0);
        if final_calls.reverted {
            Ok(ExecutionResult::Revert { gas: result_gas, logs, output: final_calls.output })
        } else {
            Ok(ExecutionResult::Success {
                reason: SuccessReason::Return,
                gas: result_gas,
                logs,
                output: Output::Call(final_calls.output),
            })
        }
    }

    /// Runs the phased `calls` once at `pool` (un-reverted, so the output and
    /// logs are captured), closes the trace root, and discards all simulated
    /// state. Reports the metered gas of that run, with the EIP-7623 sender
    /// floor applied, as a success or a revert.
    fn simulate_single_run<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        signed: &base_common_consensus::TxBaseSigned,
        outcome: &TxBaseOutcome,
        inspection: Option<CallInputs>,
        pool: u64,
    ) -> Result<ExecutionResult<BaseHaltReason>, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        I: Inspector<BaseContext<DB>>,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug + JournalExt,
            >,
    {
        let calls = match Self::execute_calls(evm, signed, outcome, pool) {
            Ok(calls) => calls,
            Err(err) => {
                Self::end_inspection(
                    evm,
                    inspection,
                    true,
                    Bytes::new(),
                    outcome.gas_limit,
                    outcome.gas_limit,
                );
                Self::discard_transaction_state(evm);
                return Err(err);
            }
        };
        let logs = evm.ctx_mut().journal_mut().take_logs();
        let gross =
            outcome.metered_gas(outcome.sender_intrinsic.saturating_add(calls.call_gas_spent));
        Self::end_inspection(
            evm,
            inspection,
            calls.reverted,
            calls.output.clone(),
            outcome.gas_limit,
            gross,
        );
        Self::discard_transaction_state(evm);
        let gas = ResultGas::new_with_state_gas(gross, 0, 0, 0);
        if calls.reverted {
            Ok(ExecutionResult::Revert { gas, logs, output: calls.output })
        } else {
            Ok(ExecutionResult::Success {
                reason: SuccessReason::Return,
                gas,
                logs,
                output: Output::Call(calls.output),
            })
        }
    }

    /// Runs the phased `calls` at `pool` under a nested journal checkpoint and
    /// reverts every write (and log) they made, leaving the journal at the
    /// resolved pre-call state so the next probe starts identically. Used only by
    /// the [`Self::simulate`] gas-limit search; returns the measured
    /// [`CallsResult`] so the caller can read `reverted` / `call_gas_spent`.
    fn probe_calls<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        signed: &base_common_consensus::TxBaseSigned,
        outcome: &TxBaseOutcome,
        pool: u64,
    ) -> Result<CallsResult, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        I: Inspector<BaseContext<DB>>,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug + JournalExt,
            >,
    {
        let checkpoint = evm.ctx_mut().journal_mut().checkpoint();
        let calls = Self::execute_calls(evm, signed, outcome, pool)?;
        evm.ctx_mut().journal_mut().checkpoint_revert(checkpoint);
        Ok(calls)
    }

    /// Searches for the minimum call pool at which the `calls` still succeed,
    /// given that they already succeeded at `ceiling_pool` consuming
    /// `ceiling_spent`. Returns a verified-feasible pool in
    /// `[ceiling_spent, ceiling_pool]`.
    ///
    /// Fast path: the measured spend is usually itself feasible (no gas lost to
    /// EIP-150 forwarding), so a single probe at `ceiling_spent` resolves it. Only
    /// when that probe fails does it bisect upward, seeded with the standard
    /// `64/63` optimistic guess and bounded by [`POOL_SEARCH_MAX_ITERS`] and the
    /// [`POOL_SEARCH_TOLERANCE_PER_MILLE`] early exit. Every bound assigned to
    /// `highest` is a probe-verified success, so the returned value always
    /// succeeds.
    fn search_estimate_pool<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        signed: &base_common_consensus::TxBaseSigned,
        outcome: &TxBaseOutcome,
        ceiling_spent: u64,
        ceiling_pool: u64,
    ) -> Result<u64, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        I: Inspector<BaseContext<DB>>,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug + JournalExt,
            >,
    {
        // The calls consumed `ceiling_spent` at the full pool, so no smaller pool
        // can satisfy them; if `ceiling_spent` itself succeeds it is the answer.
        let spent = ceiling_spent.min(ceiling_pool);
        if spent >= ceiling_pool || !Self::probe_calls(evm, signed, outcome, spent)?.reverted {
            return Ok(spent);
        }

        // `lowest` is a pool known (or assumed) to be insufficient; `highest` is a
        // verified-feasible pool. Bisect to shrink the window onto the threshold.
        let mut lowest = spent;
        let mut highest = ceiling_pool;

        // Optimistic 64/63 seed (covers one forwarding level), verified before use.
        let seed = spent.saturating_mul(64) / 63;
        if seed > lowest && seed < highest {
            if Self::probe_calls(evm, signed, outcome, seed)?.reverted {
                lowest = seed;
            } else {
                highest = seed;
            }
        }

        let mut iters = 0;
        while lowest + 1 < highest && iters < POOL_SEARCH_MAX_ITERS {
            // Stop once the window is within the tolerated fraction of `highest`,
            // returning `highest` (a verified-feasible pool).
            if (highest - lowest).saturating_mul(1000)
                <= highest.saturating_mul(POOL_SEARCH_TOLERANCE_PER_MILLE)
            {
                break;
            }
            let mid = lowest + (highest - lowest) / 2;
            if Self::probe_calls(evm, signed, outcome, mid)?.reverted {
                lowest = mid;
            } else {
                highest = mid;
            }
            iters += 1;
        }

        Ok(highest)
    }

    /// Resolves the [`TxBaseOutcome`] for [`Self::simulate`]: checks the auth
    /// shape, prices intrinsic gas and checks it against the gas limit, then
    /// installs the delegation — no signature recovery — and advances the nonce
    /// without validating it, so calls that read the Nonce Manager see the
    /// sequence they would on inclusion. The payer balance is not checked.
    /// Storage writes land on the journal; the caller's checkpoint reverts them.
    fn simulate_resolve<DB>(
        ctx: &mut BaseContext<DB>,
        signed: &base_common_consensus::TxBaseSigned,
        sender: Address,
        base_fee: u128,
    ) -> Result<TxBaseOutcome, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug,
            >,
    {
        let tx = signed.tx();
        // EIP-7825: execution bounds `gas_limit` plus payer authentication by
        // the per-transaction cap, so simulate at most the gas a real
        // transaction could carry.
        let payer_auth_cost = IntrinsicGas::payer_auth_cost_of(signed);
        let gas_limit =
            tx.gas_limit.min(ctx.cfg().tx_gas_limit_cap().saturating_sub(payer_auth_cost));
        let max_fee = tx.max_fee_per_gas;
        let max_priority = tx.max_priority_fee_per_gas;
        // Use the declared payer (sponsor) so the payer published to the
        // `TxContext` precompile matches a real execution: a call that reads it
        // must see the same address it would on-chain, or it could take a
        // different path and skew the estimate. A named payer's signature is not
        // verified here. An open payer is the signer its `payer_auth` recovers
        // to; before a payer has signed (a stub that does not recover) the payer
        // is unknown and published as `unsigned_open_payer`, an account without
        // prior state, never the sender.
        let payer = signed
            .resolved_payer(sender)
            .unwrap_or_else(|_| Self::unsigned_open_payer(signed, sender, ctx.block().number()));
        TransactionAuthorizer::check(signed).map_err(BaseTransactionError::base_tx)?;

        let internals = EvmInternals::from_context(ctx);
        let mut provider = JournalStorageProvider::new(internals, Address::ZERO);

        let outcome = StorageCtx::enter(&mut provider, |sctx| {
            // 1. Intrinsic gas. It is a pure function of the signed transaction
            //    and its sender, so it equals what execution charges. Estimation
            //    does not validate the nonce. A `gas_limit` that cannot cover it
            //    is rejected before the delegation is installed.
            let (intrinsic, execution_gas_available) =
                Self::resolve_execution_gas(signed, sender, gas_limit)?;

            // 2. Install the delegation so the calls run against post-change
            //    code.
            if let Some(delegation) = TransactionAuthorizer::delegation(signed, sender)
                .map_err(BaseTransactionError::base_tx)?
            {
                delegation.install(sctx).map_err(BaseTransactionError::base_tx)?;
            }

            // 3. Advance a 2D nonce channel after the delegation, as
            //    inclusion does. The protocol nonce is bumped with the caller
            //    overwrite in `simulate`; nonce-free replay ids are not readable
            //    from the EVM, so they are not recorded.
            if !tx.nonce_key.is_zero() && tx.nonce_key != TxBaseConstants::NONCE_KEY_MAX {
                NonceManagerStorage::new(sctx)
                    .increment_nonce(sender, tx.nonce_key)
                    .map_err(BaseTransactionError::base_tx)?;
            }

            // 4. Publish the transaction context for the `TxContext` precompile.
            TxContextStorage::new(sctx)
                .set_context(sender, payer, Self::sender_actor_id(sender))
                .map_err(BaseTransactionError::base_tx)?;

            Ok(TxBaseOutcome {
                sender,
                payer,
                gas_limit,
                sender_intrinsic: intrinsic.sender_intrinsic(),
                sender_floor: intrinsic.sender_floor(),
                payer_auth_cost: intrinsic.payer_auth_cost,
                execution_gas_available,
                effective: FeeCheck::effective_gas_price(max_fee, max_priority, base_fee),
                base_fee,
                bump_protocol_nonce: tx.nonce_key.is_zero(),
            })
        });
        Self::finish_pre_call(&mut provider, outcome)
    }

    /// Runs the storage-backed pre-call pipeline (nonce check, authorization,
    /// delegation, nonce advance, intrinsic gas, fee-cap check) over a
    /// gas-free journal view and publishes the transaction context, returning the resolved
    /// [`TxBaseOutcome`]. Storage writes land on the journal directly; the
    /// caller discards the transaction on error. The payer's balance check is
    /// skipped when fee charging is disabled, since nothing will be charged.
    fn authorize_and_apply<DB>(
        ctx: &mut BaseContext<DB>,
        signed: &base_common_consensus::TxBaseSigned,
        now_ms: u64,
        base_fee: u128,
    ) -> Result<TxBaseOutcome, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug,
            >,
    {
        let tx = signed.tx();
        let nonce_key = tx.nonce_key;
        let gas_limit = tx.gas_limit;
        let max_fee = tx.max_fee_per_gas;
        let max_priority = tx.max_priority_fee_per_gas;
        let tx_gas_limit_cap = ctx.cfg().tx_gas_limit_cap();
        // Nothing is charged under `disable_fee_charge` (`eth_call`,
        // `eth_estimateGas`, unvalidated `eth_simulateV1`), so the payer's ability
        // to afford the worst-case fee is not checked either.
        let fee_charge_disabled = ctx.cfg().is_fee_charge_disabled();
        // Validity bounds are normalized to Unix milliseconds (seconds bounds are
        // scaled by 1000 per EIP-8430 Timestamp Normalization); `0` stays `0`
        // (disabled). The nonce-free replay ring records this normalized upper
        // bound and compares it against `now_ms`, so it MUST be the normalized
        // value. The raw `valid_after`/`valid_before` remain the
        // signed/encoded/replay-committed fields; only these comparisons use the
        // normalized view.
        let valid_after = tx.valid_after_ms();
        let valid_before = tx.valid_before_ms();

        // Consensus-level validity window on the millisecond axis (`now_ms`, the
        // block's millisecond timestamp). Enforced here so a block that includes
        // a transaction outside its window is invalid at execution, not merely
        // filtered by the mempool (`0` disables the respective bound). The upper
        // bound is the shared expiry rule (`TxBase::is_expired_at`): inclusive
        // for nonce-bearing transactions, exclusive for nonce-free ones, whose
        // replay ring only records a strictly-future `valid_before`.
        if valid_after != 0 && now_ms < valid_after {
            return Err(BaseTransactionError::base_tx("transaction is not yet valid").into());
        }
        if tx.is_expired_at(now_ms) {
            return Err(
                BaseTransactionError::base_tx("transaction validity window has expired").into()
            );
        }

        let internals = EvmInternals::from_context(ctx);
        let mut provider = JournalStorageProvider::new(internals, Address::ZERO);

        let outcome = StorageCtx::enter(&mut provider, |sctx| {
            // Ordering note: the delegation (3) writes journal state before the
            // nonce advances (4). Any `Err` returned from this closure propagates
            // out of `authorize_and_apply` and the caller discards the
            // transaction, so these earlier writes never persist for a rejected
            // transaction.

            // 1. Validate the nonce against the pre-transaction state, before any
            //    authentication or delegation work, so a stale transaction fails
            //    on a single read.
            let resolved_sender =
                ResolvedSender::resolve(signed).map_err(BaseTransactionError::base_tx)?;
            let sender = resolved_sender.account();
            let protocol_nonce = sctx
                .with_account_info(sender, |info| Ok(info.nonce))
                .map_err(BaseTransactionError::base_tx)?;
            NonceValidator::validate(
                tx,
                sender,
                protocol_nonce,
                &NonceManagerStorage::new(sctx),
                NonceMode::Inclusion,
                now_ms,
            )
            .map_err(BaseTransactionError::base_tx)?;

            // 2. Authenticate the sender and payer by secp256k1 recovery. This
            //    reads no state.
            let authorized = TransactionAuthorizer::authorize(signed, resolved_sender)
                .map_err(BaseTransactionError::base_tx)?;
            let payer = authorized.payer;

            // 3. Install the delegation indicator.
            if let Some(delegation) = &authorized.delegation {
                delegation.install(sctx).map_err(BaseTransactionError::base_tx)?;
            }

            // 4. Advance the nonce validated in step 1. The protocol nonce
            //    (key 0) is bumped with the caller.
            let mut nonce_mgr = NonceManagerStorage::new(sctx);
            let bump_protocol_nonce = if nonce_key == TxBaseConstants::NONCE_KEY_MAX {
                nonce_mgr
                    .check_and_mark_expiring_nonce(tx.replay_id(sender), valid_before, now_ms)
                    .map_err(BaseTransactionError::base_tx)?;
                false
            } else if nonce_key == U256::ZERO {
                true
            } else {
                nonce_mgr
                    .increment_nonce(sender, nonce_key)
                    .map_err(BaseTransactionError::base_tx)?;
                false
            };

            // 5. Intrinsic gas under the Base transaction schedule.
            let (intrinsic, execution_gas_available) =
                Self::resolve_execution_gas(signed, sender, gas_limit)?;
            // EIP-7825: the transaction may consume `gas_limit` plus the payer
            // authentication metered on top of it, and that total is bounded by
            // the per-transaction gas cap (from Azul).
            if FeeCheck::max_chargeable_gas(gas_limit, intrinsic.payer_auth_cost) > tx_gas_limit_cap
            {
                return Err(BaseTransactionError::base_tx(
                    "transaction gas exceeds the EIP-7825 per-transaction cap",
                ));
            }

            // 6. Fee caps and, when fees will be charged, the payer's balance. A
            //    fee-free execution reads nothing from the payer here, matching
            //    `simulate_resolve`, so the payer's warmth is the same on both paths.
            FeeCheck::validate_fees(max_fee, max_priority, base_fee)
                .map_err(BaseTransactionError::base_tx)?;
            if !fee_charge_disabled {
                let payer_balance = sctx
                    .with_account_info(payer, |info| Ok(info.balance))
                    .map_err(BaseTransactionError::base_tx)?;
                FeeCheck::validate_balance(
                    payer_balance,
                    gas_limit,
                    intrinsic.payer_auth_cost,
                    max_fee,
                )
                .map_err(|error| match error {
                    FeeError::InsufficientBalance { balance, required } => {
                        Self::payer_cannot_pay(balance, required)
                    }
                    error => BaseTransactionError::base_tx(error),
                })?;
            }

            // 7. Publish the transaction context (sender / payer / actor id) so it
            //    is readable by the `TxContext` precompile during `calls`.
            TxContextStorage::new(sctx)
                .set_context(sender, payer, Self::sender_actor_id(sender))
                .map_err(BaseTransactionError::base_tx)?;

            Ok(TxBaseOutcome {
                sender,
                payer,
                gas_limit,
                sender_intrinsic: intrinsic.sender_intrinsic(),
                sender_floor: intrinsic.sender_floor(),
                payer_auth_cost: intrinsic.payer_auth_cost,
                execution_gas_available,
                effective: FeeCheck::effective_gas_price(max_fee, max_priority, base_fee),
                base_fee,
                bump_protocol_nonce,
            })
        });
        Self::finish_pre_call(&mut provider, outcome)
    }

    /// Resolves the outcome of a storage-backed pre-call pipeline. A journal
    /// database failure observed anywhere in the pipeline is fatal, even when the
    /// pipeline stringified it into a transaction error or swallowed it: the
    /// state it read cannot be trusted, and reporting it as an invalid
    /// transaction would wrongly reject the block (or the transaction) instead of
    /// failing the node.
    fn finish_pre_call<E>(
        provider: &mut JournalStorageProvider<'_>,
        outcome: Result<TxBaseOutcome, BaseTransactionError>,
    ) -> Result<TxBaseOutcome, EVMError<E, BaseTransactionError>> {
        if let Some(error) = provider.take_database_error() {
            return Err(EVMError::Custom(error));
        }
        outcome.map_err(EVMError::Transaction)
    }

    /// Bumps the sender's protocol nonce (when the transaction uses the protocol
    /// nonce channel) and overwrites the placeholder `TxEnv` caller with the
    /// resolved sender so `tx.origin` (the `ORIGIN` opcode) reads correctly
    /// during `calls`. Runs for every executed transaction, whether or not fees
    /// are charged, and in [`Self::simulate`]: a simulation must still observe
    /// the nonce bump and the real origin.
    fn consume_sender_nonce<DB>(
        ctx: &mut BaseContext<DB>,
        outcome: &TxBaseOutcome,
    ) -> Result<(), EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        BaseContext<DB>:
            BaseContextTr + ContextTr<Db = DB, Tx = BaseTransaction<TxEnv>, Block = BlockEnv>,
    {
        ctx.tx.base.caller = outcome.sender;

        if outcome.bump_protocol_nonce {
            let mut sender_acc =
                ctx.journal_mut().load_account_mut(outcome.sender).map_err(EVMError::Database)?;
            sender_acc.bump_nonce();
        }
        Ok(())
    }

    /// Pre-charges the payer the worst-case fee, returning the amount debited.
    /// The full `gas_limit` (plus payer authentication) is reserved at the
    /// effective price — alongside the L1 and worst-case operator fee — so the
    /// `calls` cannot spend gas money. [`Self::settle_fees`] refunds the surplus
    /// over the billed gas; under gas-limit billing the billed gas is the whole
    /// reservation, so the gas surplus is zero. Skipped entirely when fee
    /// charging is disabled.
    fn prepay<DB>(
        ctx: &mut BaseContext<DB>,
        outcome: &TxBaseOutcome,
        encoded: &[u8],
        spec: BaseSpecId,
    ) -> Result<U256, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        BaseContext<DB>:
            BaseContextTr + ContextTr<Db = DB, Tx = BaseTransaction<TxEnv>, Block = BlockEnv>,
    {
        // Worst-case chargeable gas: the full sender budget plus payer
        // authentication, both billed at the effective price.
        let max_gas = FeeCheck::max_chargeable_gas(outcome.gas_limit, outcome.payer_auth_cost);
        let gas_charge =
            U256::from(max_gas).checked_mul(U256::from(outcome.effective)).ok_or_else(|| {
                BaseTransactionError::base_tx("Base transaction gas pre-charge overflow")
            })?;
        // `encoded` is the transaction's enveloped bytes, so any cached FastLZ size applies.
        let fastlz_size = ctx.tx.enveloped_tx_fastlz_size;
        let l1_cost =
            ctx.chain_mut().calculate_tx_l1_cost_with_fastlz_size(encoded, fastlz_size, spec);
        let operator_cost = ctx.chain().operator_fee_charge(encoded, U256::from(max_gas), spec);
        let prepay = gas_charge
            .checked_add(l1_cost)
            .and_then(|v| v.checked_add(operator_cost))
            .ok_or_else(|| BaseTransactionError::base_tx("Base transaction pre-charge overflow"))?;

        let mut payer_acc =
            ctx.journal_mut().load_account_mut(outcome.payer).map_err(EVMError::Database)?;
        let balance = *payer_acc.balance();
        let debited = balance
            .checked_sub(prepay)
            .ok_or_else(|| EVMError::Transaction(Self::payer_cannot_pay(balance, prepay)))?;
        payer_acc.set_balance(debited);

        Ok(prepay)
    }

    /// Dispatches the transaction's `calls` as EVM call frames, phase by phase,
    /// from a single gas `pool`. Each phase runs under a journal checkpoint: a
    /// successful phase commits and its gas refund counts; a reverting phase
    /// rolls back, is charged for the gas already
    /// consumed without refund, and skips every later phase.
    ///
    /// `pool` is the gas available to the calls (`gas_limit - sender_intrinsic`).
    /// Block execution passes `outcome.execution_gas_available`; the read-only
    /// estimate probes the same calls at several candidate pools to search for the
    /// minimum gas limit that succeeds, so it is supplied explicitly rather than
    /// read from `outcome`.
    fn execute_calls<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        signed: &base_common_consensus::TxBaseSigned,
        outcome: &TxBaseOutcome,
        pool: u64,
    ) -> Result<CallsResult, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        I: Inspector<BaseContext<DB>>,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug + JournalExt,
            >,
    {
        let mut remaining = pool;
        // Signed transaction-level refund counter: refunds are accounted across
        // the whole transaction, not per call. See [`CallsResult::refund`].
        let mut refund: i64 = 0;
        let mut committed_phases: u64 = 0;
        let mut last_output = Bytes::new();
        let mut first_call = true;

        for phase in &signed.tx().calls {
            let checkpoint = evm.ctx_mut().journal_mut().checkpoint();
            let mut phase_refund: i64 = 0;
            let mut phase_reverted = false;
            let mut phase_output = Bytes::new();

            for call in phase {
                let access_gas = Self::root_call_access_gas(evm, call.to, first_call)?;
                first_call = false;
                let Some(left) = remaining.checked_sub(access_gas) else {
                    phase_reverted = true;
                    break;
                };
                remaining = left;
                if Self::creates_account(evm, outcome.sender, call.to, call.value)? {
                    let Some(left) = remaining.checked_sub(TxBaseGasSchedule::NEW_ACCOUNT_COST)
                    else {
                        // The charge does not fit. Leave `remaining` at the
                        // unspent balance: `call_gas_spent` is
                        // `pool - remaining` for the whole transaction, so
                        // zeroing it would bill the entire call pool, including
                        // gas this phase never consumed.
                        phase_reverted = true;
                        break;
                    };
                    remaining = left;
                }
                let frame = Self::run_call(
                    evm,
                    outcome.sender,
                    call.to,
                    call.value,
                    call.data.clone(),
                    remaining,
                )?;
                let gas = frame.gas();
                // `run_call` caps the frame at `remaining`, so a call can never
                // report spending more than the pool held; treat a violation of
                // that EVM invariant as a hard error rather than silently clamping.
                remaining = remaining.checked_sub(gas.total_gas_spent()).ok_or_else(|| {
                    BaseTransactionError::base_tx(
                        "Base transaction call consumed more gas than the phase pool contained",
                    )
                })?;

                let result = frame.interpreter_result().result;
                if result.is_ok() {
                    // Accumulate the call's signed refund (it may be negative)
                    // so offsetting SSTORE refunds across calls cancel exactly,
                    // matching standard transaction-level refund accounting. The
                    // sum is clamped and EIP-3529-capped once in `settle_fees`.
                    phase_refund = phase_refund.saturating_add(gas.refunded());
                    last_output = frame.interpreter_result().output.clone();
                } else {
                    phase_reverted = true;
                    phase_output = frame.interpreter_result().output.clone();
                    break;
                }
            }

            if phase_reverted {
                evm.ctx_mut().journal_mut().checkpoint_revert(checkpoint);
                // This phase and every remaining (unexecuted) phase count as
                // reverted, per EIP-8430, so the count stops here.
                return Ok(CallsResult {
                    call_gas_spent: pool.saturating_sub(remaining),
                    refund,
                    reverted: true,
                    output: phase_output,
                    committed_phases,
                });
            }

            // revm's `checkpoint_commit` merges the phase savepoint into its
            // parent without finalizing the journal entries, so a committed phase
            // is still rolled back if the transaction is ultimately discarded
            // (see `discard_transaction_state`) — e.g. when a subsequent phase
            // surfaces a database error. Committed phases are only durable once
            // `commit_tx` runs.
            evm.ctx_mut().journal_mut().checkpoint_commit();
            committed_phases += 1;
            refund = refund.saturating_add(phase_refund);
        }

        Ok(CallsResult {
            call_gas_spent: pool.saturating_sub(remaining),
            refund,
            reverted: false,
            output: last_output,
            committed_phases,
        })
    }

    /// Opens the synthetic transaction root used to attach inspected Base transaction
    /// protocol calls to one connected trace arena.
    fn start_inspection<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        sender: Address,
        encoded: Bytes,
        gas_limit: u64,
    ) -> Option<CallInputs>
    where
        DB: AlloyDatabase,
        I: Inspector<BaseContext<DB>>,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug + JournalExt,
            >,
    {
        if !evm.inspect {
            return None;
        }
        let mut inputs = CallInputs {
            input: CallInput::Bytes(encoded),
            return_memory_offset: 0..0,
            gas_limit,
            reservoir: 0,
            bytecode_address: sender,
            known_bytecode: (KECCAK_EMPTY, Bytecode::default()),
            target_address: sender,
            caller: sender,
            value: CallValue::Transfer(U256::ZERO),
            scheme: CallScheme::Call,
            is_static: false,
            charged_new_account_state_gas: false,
        };
        let (ctx, inspector) = evm.ctx_inspector();
        let _ = inspector.call(ctx, &mut inputs);
        Some(inputs)
    }

    /// Closes the synthetic Base transaction trace root.
    fn end_inspection<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        inputs: Option<CallInputs>,
        reverted: bool,
        output: Bytes,
        gas_limit: u64,
        gas_used: u64,
    ) where
        DB: AlloyDatabase,
        I: Inspector<BaseContext<DB>>,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug + JournalExt,
            >,
    {
        let Some(inputs) = inputs else { return };
        // A sponsored transaction settles `gas_limit + payer_auth_cost` under gas-limit billing, more
        // than the sender's `gas_limit`; widen the root so it reports what the receipt bills.
        let mut gas = Gas::new(gas_limit.max(gas_used));
        let _ = gas.record_regular_cost(gas_used);
        let mut outcome = CallOutcome::new(
            InterpreterResult {
                result: if reverted {
                    InstructionResult::Revert
                } else {
                    InstructionResult::Return
                },
                output,
                gas,
            },
            0..0,
        );
        let (ctx, inspector) = evm.ctx_inspector();
        inspector.call_end(ctx, &inputs, &mut outcome);
    }

    /// EIP-2929 account-access gas for dispatching a root call to `to`, as the
    /// `CALL` opcode would charge it: [`COLD_ACCOUNT_ACCESS_COST`] if `to` is
    /// cold or [`WARM_STORAGE_READ_COST`] if it is warm, plus the same again
    /// for the delegation target if `to` carries an EIP-7702 delegation.
    /// Loading warms both accounts, so a repeated target and later accesses
    /// inside the call pay the warm rate.
    ///
    /// `target_prepaid` is set for the first call, whose target access
    /// intrinsic gas already charged (`IntrinsicGas::first_call`), so only its
    /// delegation target is charged here.
    fn root_call_access_gas<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        to: Address,
        target_prepaid: bool,
    ) -> Result<u64, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        BaseContext<DB>: ContextTr<Db = DB, Journal: JournalExt>,
    {
        let access_cost =
            |is_cold: bool| if is_cold { COLD_ACCOUNT_ACCESS_COST } else { WARM_STORAGE_READ_COST };
        let journal = evm.ctx_mut().journal_mut();
        let target = journal.load_account_with_code(to).map_err(EVMError::Database)?;
        let mut gas = if target_prepaid { 0 } else { access_cost(target.is_cold) };
        let delegate = target.data.info.code.as_ref().and_then(Bytecode::eip7702_address);
        if let Some(delegate) = delegate {
            let delegate = journal.load_account_with_code(delegate).map_err(EVMError::Database)?;
            gas += access_cost(delegate.is_cold);
        }
        Ok(gas)
    }

    /// Whether a call moving `value` from `sender` to `to` creates `to`, so it
    /// owes [`TxBaseGasSchedule::NEW_ACCOUNT_COST`]: `value` is non-zero,
    /// `to` is empty (EIP-161), and `sender` can cover `value` (an unaffordable
    /// call fails its balance check before the charge applies).
    fn creates_account<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        sender: Address,
        to: Address,
        value: U256,
    ) -> Result<bool, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        BaseContext<DB>: ContextTr<Db = DB, Journal: JournalExt>,
    {
        if value.is_zero() || to == sender {
            return Ok(false);
        }
        let journal = evm.ctx_mut().journal_mut();
        // `to` was already loaded (and its access charged) by
        // `root_call_access_gas`, and `sender` is warm from the pre-call
        // pipeline, so these loads warm nothing new.
        if !journal.load_account(to).map_err(EVMError::Database)?.data.is_empty() {
            return Ok(false);
        }
        let balance = journal.load_account(sender).map_err(EVMError::Database)?.data.info.balance;
        Ok(balance >= value)
    }

    /// Dispatches a single protocol call (`from = sender`, transferring `value`
    /// wei to `to`) as a top-level EVM call frame with `gas_limit` and runs it to
    /// completion, returning the [`FrameResult`]. Reuses the Base handler's frame
    /// loop and drives the configured inspector when inspection is enabled. A
    /// `value` the caller cannot afford reverts the frame like any other `CALL`,
    /// and a frame that halts exceptionally reports its whole `gas_limit` spent.
    fn run_call<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        caller: Address,
        to: Address,
        value: U256,
        data: Bytes,
        gas_limit: u64,
    ) -> Result<FrameResult, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        I: Inspector<BaseContext<DB>>,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>: BaseContextTr
            + ContextTr<
                Db = DB,
                Tx = BaseTransaction<TxEnv>,
                Block = BlockEnv,
                Journal: core::fmt::Debug + JournalExt,
            >,
    {
        // Resolve the bytecode at `to`, following an EIP-7702 delegation
        // designator to its target (mirrors `create_init_frame`).
        let known_bytecode = {
            let journal = evm.ctx_mut().journal_mut();
            let info = journal.load_account_with_code(to).map_err(EVMError::Database)?.info.clone();
            match info.code.as_ref().and_then(Bytecode::eip7702_address) {
                Some(delegated) => {
                    let target = journal
                        .load_account_with_code(delegated)
                        .map_err(EVMError::Database)?
                        .info
                        .clone();
                    (target.code_hash(), target.code.unwrap_or_default())
                }
                None => (info.code_hash(), info.code.unwrap_or_default()),
            }
        };

        let frame_input = FrameInput::Call(Box::new(CallInputs {
            input: CallInput::Bytes(data),
            return_memory_offset: 0..0,
            gas_limit,
            // Base never enables EIP-8037 (Amsterdam is `ForkCondition::Never`),
            // so the state-gas reservoir is always zero.
            reservoir: 0,
            bytecode_address: to,
            known_bytecode,
            target_address: to,
            caller,
            // `Transfer(value)` matches mainnet CALL semantics (`Apparent` is
            // reserved for `DELEGATECALL`): revm's frame init moves `value` from
            // `caller` to `to`, reverting the frame with `InsufficientBalance`
            // when the caller's spendable balance cannot cover it, and `msg.value`
            // reads as `value` inside the callee. This directly-built top-level
            // frame bypasses the `CALL` opcode gas site, so no value surcharge or
            // stipend applies: the value transfer is priced by the intrinsic
            // `TX_VALUE_COST`, and account access and creation by
            // `root_call_access_gas` and `NEW_ACCOUNT_COST` in `execute_calls`.
            value: CallValue::Transfer(value),
            scheme: CallScheme::Call,
            is_static: false,
            charged_new_account_state_gas: false,
        }));

        // Mirror the mainnet handler's first-frame init: wrap the
        // `LocalContext`'s shared memory buffer rather than allocating a fresh
        // one. The buffer is an `Rc<RefCell<Vec<u8>>>` owned by the context for
        // the EVM's lifetime, so this `Rc::clone` is a refcount bump (not a heap
        // allocation) and every call reuses the same backing allocation, growing
        // it to the high-water mark across calls. When `run_exec_loop` finishes
        // it drops the `SharedMemory` wrapper, which only decrements the refcount
        // — the underlying `Vec` allocation stays owned by the `LocalContext`, so
        // the next call reuses it (there is no "return to pool" step). The per-tx
        // buffer is reclaimed by the `local_mut().clear()` after `commit_tx` in
        // `execute`.
        //
        // Each call is a fresh call frame, so it must start with empty memory.
        // No frame is live here, and truncating keeps the allocation.
        let ctx = evm.ctx_mut();
        ctx.local().shared_memory_buffer().borrow_mut().clear();
        let mut memory =
            SharedMemory::new_with_buffer(Rc::clone(ctx.local().shared_memory_buffer()));
        memory.set_memory_limit(ctx.cfg().memory_limit());
        let frame_init = FrameInit { depth: 0, memory, frame_input };

        let mut handler = BaseHandler::<
            BaseEvm<DB, I, P>,
            EVMError<DB::Error, BaseTransactionError>,
            EthFrame<EthInterpreter>,
        >::new();
        let mut frame = if evm.inspect {
            handler.inspect_run_exec_loop(evm, frame_init)?
        } else {
            handler.run_exec_loop(evm, frame_init)?
        };

        // A top-level frame's database error is recorded on the context and the
        // interpreter halts with `FatalExternalError`; unlike a nested frame
        // (whose error is surfaced when its outcome is folded into the parent
        // via `EthFrame::return_result`), the root frame is returned directly by
        // `run_exec_loop` without that check. Mirror the mainnet
        // `Handler::execution_result` guard so a node-local DB failure raised
        // mid-call propagates as a fatal `Err` instead of being misread as a
        // deterministic call revert on this consensus-critical path.
        take_error::<EVMError<DB::Error, BaseTransactionError>, _>(evm.ctx_mut().error())?;

        // An exceptional halt consumes all of the frame's gas, as it does for a
        // nested frame and for the top frame of a normal transaction. The root
        // frame is returned without passing through either settlement step, so
        // only a plain out-of-gas would otherwise have been burned. A revert
        // keeps its unused gas.
        if frame.interpreter_result().result.is_halt() {
            frame.gas_mut().spend_all();
        }

        Ok(frame)
    }

    /// Mirrors the mainnet handler's `load_accounts` pre-execution step (minus
    /// the access-list handling, for which a Base transaction has no
    /// analogue): sets the journal's EVM spec id, warms the precompile address
    /// set, and warms the coinbase per EIP-3651 (Shanghai+). The Base transaction path runs
    /// `calls` directly without the single-frame handler, so without this the
    /// dispatched calls would execute against the journal's default spec id and
    /// a cold coinbase / precompile set — charging cold-access gas (2600) where a
    /// call in a normal transaction is charged warm (100) and otherwise drifting
    /// from EVM equivalence on the same chain.
    ///
    /// The sender and payer are warm like a normal transaction's caller. The
    /// execution pipeline has already loaded both; loading them here gives the
    /// estimate, which never pre-charges the payer, the same warm set.
    fn warm_pre_call_accounts<DB, I, P>(
        evm: &mut BaseEvm<DB, I, P>,
        outcome: &TxBaseOutcome,
    ) -> Result<(), EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>:
            BaseContextTr + ContextTr<Db = DB, Tx = BaseTransaction<TxEnv>, Block = BlockEnv>,
    {
        let (ctx, precompiles) = evm.ctx_precompiles();

        let gen_spec = ctx.cfg().spec();
        let eth_spec: SpecId = gen_spec.into();
        ctx.journal_mut().set_spec_id(eth_spec);

        // Inject the precompile addresses when the spec changed them or the
        // journal has not been warmed yet, matching `pre_execution::load_accounts`.
        let precompiles_changed = precompiles.set_spec(gen_spec);
        if precompiles_changed || ctx.journal_mut().precompile_addresses().is_empty() {
            ctx.journal_mut().warm_precompiles(precompiles.warm_addresses());
        }

        // EIP-3651: the COINBASE address starts warm from Shanghai onward.
        if eth_spec.is_enabled_in(SpecId::SHANGHAI) {
            let coinbase = ctx.block().beneficiary();
            ctx.journal_mut().warm_coinbase_account(coinbase);
        }

        for account in [outcome.sender, outcome.payer] {
            ctx.journal_mut().load_account(account).map_err(EVMError::Database)?;
        }
        Ok(())
    }

    /// Discards all transaction-scoped EVM state.
    ///
    /// Used both after execution failures and to roll back successful read-only
    /// simulations. Mirrors the mainnet handler's `catch_error` cleanup by
    /// discarding the transaction, clearing the cached L1 cost, and draining the
    /// frame stack and local context. A database error raised inside a nested
    /// subcall surfaces while the parent frame is still on the stack, so draining
    /// both prevents stale frame/local state from leaking into the next
    /// transaction when a `BaseEvm` is reused.
    fn discard_transaction_state<DB, I, P>(evm: &mut BaseEvm<DB, I, P>)
    where
        DB: AlloyDatabase,
        P: PrecompileProvider<BaseContext<DB>, Output = InterpreterResult>,
        BaseContext<DB>:
            BaseContextTr + ContextTr<Db = DB, Tx = BaseTransaction<TxEnv>, Block = BlockEnv>,
    {
        let ctx = evm.ctx_mut();
        ctx.journal_mut().discard_tx();
        ctx.chain_mut().clear_tx_l1_cost();
        evm.ctx().local_mut().clear();
        evm.frame_stack().clear();
    }

    /// Settles the final fee against the pre-charged amount: caps the gas refund,
    /// computes the billable gas, refunds the surplus to the payer, and routes
    /// the base fee, priority tip, L1 cost, and operator fee to their vaults.
    /// Returns the gas used reported in the result. Only runs when fees are
    /// charged; a fee-charge-disabled execution reports
    /// [`Self::metered_gas_used`] instead and moves no balances.
    fn settle_fees<DB>(
        ctx: &mut BaseContext<DB>,
        outcome: &TxBaseOutcome,
        calls: &CallsResult,
        prepay: U256,
        encoded: &[u8],
    ) -> Result<u64, EVMError<DB::Error, BaseTransactionError>>
    where
        DB: AlloyDatabase,
        BaseContext<DB>:
            BaseContextTr + ContextTr<Db = DB, Tx = BaseTransaction<TxEnv>, Block = BlockEnv>,
    {
        // Sender-intrinsic + call gas, less the EIP-3529-capped refund, plus payer
        // authentication; or, under gas-limit billing, the whole reserved budget.
        // See [`Self::billable_gas`] for how this relates to the estimate path.
        let spec = ctx.cfg().spec();
        let billable_gas = Self::billable_gas(outcome, calls, spec);

        let fee = U256::from(billable_gas)
            .checked_mul(U256::from(outcome.effective))
            .ok_or_else(|| BaseTransactionError::base_tx("Base transaction fee overflow"))?;
        let base_fee_amount =
            U256::from(billable_gas).checked_mul(U256::from(outcome.base_fee)).ok_or_else(
                || BaseTransactionError::base_tx("Base transaction base-fee amount overflow"),
            )?;
        let priority_amount = fee.checked_sub(base_fee_amount).ok_or_else(|| {
            BaseTransactionError::base_tx("Base transaction priority amount underflow")
        })?;
        let fastlz_size = ctx.tx.enveloped_tx_fastlz_size;
        let l1_cost =
            ctx.chain_mut().calculate_tx_l1_cost_with_fastlz_size(encoded, fastlz_size, spec);
        let operator_cost =
            ctx.chain().operator_fee_charge(encoded, U256::from(billable_gas), spec);

        // Refund the surplus of the worst-case pre-charge. The pre-charge bounds
        // every component above (full `gas_limit`/operator at the effective
        // price), so the subtraction never underflows.
        let total_cost =
            fee.checked_add(l1_cost).and_then(|v| v.checked_add(operator_cost)).ok_or_else(
                || BaseTransactionError::base_tx("Base transaction settled cost overflow"),
            )?;
        let refund_amount = prepay.checked_sub(total_cost).ok_or_else(|| {
            BaseTransactionError::base_tx("settled fee exceeds the worst-case pre-charge")
        })?;

        {
            let mut payer_acc =
                ctx.journal_mut().load_account_mut(outcome.payer).map_err(EVMError::Database)?;
            // Consistent with the checked-arithmetic discipline used elsewhere in
            // this file: `refund_amount <= prepay <= original_balance`, so the sum
            // cannot overflow, but surface a violation rather than minting ETH by
            // clamping to `U256::MAX`.
            let balance = payer_acc.balance().checked_add(refund_amount).ok_or_else(|| {
                BaseTransactionError::base_tx("Base transaction payer refund balance overflow")
            })?;
            payer_acc.set_balance(balance);
        }

        let beneficiary = ctx.block().beneficiary();
        for (recipient, amount) in [
            (Predeploys::BASE_FEE_VAULT, base_fee_amount),
            (beneficiary, priority_amount),
            (Predeploys::L1_FEE_VAULT, l1_cost),
            (Predeploys::OPERATOR_FEE_VAULT, operator_cost),
        ] {
            ctx.journal_mut().balance_incr(recipient, amount).map_err(EVMError::Database)?;
        }

        Ok(billable_gas)
    }

    /// Folds the signed transaction-level refund counter into the final applied
    /// refund: clamps a net-negative counter to zero (a net negative grants no
    /// refund, never adds to gas owed), then applies EIP-3529's `gross_used / 5`
    /// ceiling. Accounting refunds signed across the whole transaction — rather
    /// than flooring each call's refund at zero — is what makes offsetting SSTORE
    /// refunds across calls cancel exactly, as under one continuous execution.
    fn capped_refund(signed_refund: i64, gross_used: u64) -> u64 {
        u64::try_from(signed_refund.max(0)).unwrap_or(0).min(gross_used / MAX_REFUND_QUOTIENT)
    }

    /// The gas billed for a Base transaction: sender-intrinsic plus the gas
    /// its `calls` consumed, less the EIP-3529-capped refund, plus payer
    /// authentication (billed on top of the sender budget).
    ///
    /// The refund-cap denominator (`gross_used`) includes `sender_intrinsic` —
    /// like mainnet, where intrinsic gas counts toward the `gas_used / 5` ceiling —
    /// but deliberately excludes `payer_auth`: payer authentication carries no
    /// SSTORE/SELFDESTRUCT refund of its own, so it must not inflate the refund
    /// ceiling. (Mainnet has no payer-auth concept, so this is a Base-transaction-specific
    /// choice rather than literal mainnet parity.)
    ///
    /// This is the **net consensus charge** used by [`Self::settle_fees`]. The
    /// read-only estimate ([`Self::simulate`]) uses the gross amount instead —
    /// `sender_intrinsic + call_gas_spent + payer_auth` — because refunds are
    /// credited after execution and are never available to the call pool during
    /// execution, so the gas limit must cover the full gross spend.
    ///
    /// The EIP-7623 floor applies to the sender portion
    /// ([`TxBaseOutcome::metered_gas`]): a data-heavy transaction whose `calls`
    /// execute cheaply still pays `sender_floor + payer_auth_cost`. Mirrors
    /// revm's `eip7623_check_gas_floor`,
    /// which compares the floor against the post-refund gas used.
    ///
    /// Under gas-limit billing ([`BaseFeature::GasLimitBilling`]) the charge is the
    /// reserved budget instead, `gas_limit + payer_auth_cost`: exactly what
    /// [`Self::prepay`] pre-charged and what the block executor and the builder
    /// reserve against the block gas limit, regardless of what the `calls`
    /// consumed. The payer's surplus refund is then zero and the fee is fixed by
    /// public inputs before the `calls` run. The estimate ([`Self::simulate`])
    /// correspondingly stops folding `payer_auth_cost` into the returned limit, since
    /// settlement adds it on top of whatever limit the sender declares.
    ///
    /// Only consulted when fees are charged. A fee-charge-disabled execution
    /// reports [`Self::metered_gas_used`] regardless of the feature, so
    /// `eth_call`-style simulation of a Base transaction stays metered like
    /// that of every other transaction type.
    fn billable_gas(outcome: &TxBaseOutcome, calls: &CallsResult, spec: BaseSpecId) -> u64 {
        if spec.is_feature_enabled(BaseFeature::GasLimitBilling) {
            return FeeCheck::max_chargeable_gas(outcome.gas_limit, outcome.payer_auth_cost);
        }
        Self::metered_gas_used(outcome, calls)
    }

    /// The gas a Base transaction metered: sender-intrinsic plus the gas its
    /// `calls` consumed, less the EIP-3529-capped refund, raised to the sender's
    /// EIP-7623 floor, plus payer authentication (see [`TxBaseOutcome::metered_gas`]).
    /// This is the pre-gas-limit-billing charge (see [`Self::billable_gas`]) and what a
    /// fee-charge-disabled execution reports as its gas used.
    fn metered_gas_used(outcome: &TxBaseOutcome, calls: &CallsResult) -> u64 {
        let gross_used = outcome.sender_intrinsic.saturating_add(calls.call_gas_spent);
        let refund = Self::capped_refund(calls.refund, gross_used);
        outcome.metered_gas(gross_used.saturating_sub(refund))
    }

    /// Computes the Base transaction intrinsic gas and the gas left for `calls`.
    /// Shared by both pipelines so intrinsic pricing is computed identically for
    /// execution and estimation.
    ///
    /// Errors when `gas_limit` is below either the EIP-7623 sender floor or
    /// sender-intrinsic gas. Both are checked because neither dominates: the
    /// floor excludes the state-dependent costs but meters data at the higher
    /// rate.
    fn resolve_execution_gas(
        signed: &base_common_consensus::TxBaseSigned,
        sender: Address,
        gas_limit: u64,
    ) -> Result<(IntrinsicGas, u64), BaseTransactionError> {
        let intrinsic = IntrinsicGas::compute(signed, sender);
        if gas_limit < intrinsic.sender_floor() {
            return Err(BaseTransactionError::base_tx(
                "Base transaction gas limit is below the EIP-7623 calldata floor",
            ));
        }
        let execution_gas_available =
            intrinsic.execution_gas_available(gas_limit).ok_or_else(|| {
                BaseTransactionError::base_tx("Base transaction gas limit is below intrinsic gas")
            })?;
        Ok((intrinsic, execution_gas_available))
    }

    /// The rejection for a payer whose balance cannot cover the worst-case fee.
    ///
    /// Reported as revm's `LackOfFundForMaxFee` (not a Base-transaction-specific
    /// error) so the builder skips the transaction like any other one that
    /// cannot pay, rather than aborting the payload: a payer's balance can
    /// change after admission, including earlier in the same block.
    fn payer_cannot_pay(balance: U256, required: U256) -> BaseTransactionError {
        BaseTransactionError::Base(InvalidTransaction::LackOfFundForMaxFee {
            fee: Box::new(required),
            balance: Box::new(balance),
        })
    }

    /// The rejection for a Base transaction under a spec before Everest.
    fn not_active_error() -> BaseTransactionError {
        BaseTransactionError::base_tx("Base transactions are not active before Everest")
    }

    /// The sender actor id published to the `TxContext` precompile: the sender
    /// address, right-aligned in a 32-byte word.
    fn sender_actor_id(sender: Address) -> B256 {
        sender.into_word()
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering};

    use alloy_evm::{
        Evm, EvmError, FromTxWithEncoded,
        precompiles::{DynPrecompile, PrecompileInput, PrecompilesMap},
    };
    use alloy_primitives::{Address, B256, Bytes, U256, address, bytes, keccak256};
    use alloy_sol_types::SolCall;
    use base_common_consensus::{
        AccountChange, BaseTxEnvelope, Call, Delegation, Predeploys, TxBase, TxBaseSigned,
    };
    use base_common_precompiles::ITransactionContext;
    use k256::ecdsa::SigningKey;
    use revm::{
        Database,
        bytecode::Bytecode,
        context::{BlockEnv, CfgEnv, Context},
        database::InMemoryDB,
        database_interface::DBErrorMarker,
        inspector::NoOpInspector,
        precompile::PrecompileOutput,
        state::{AccountInfo, EvmState},
    };

    use super::*;
    use crate::{
        BaseEvm, BaseSpecId, BaseTransaction, BaseUpgrade, Builder, DefaultBase,
        TxBaseExecutionMode,
    };

    const CHAIN_ID: u64 = 8453;
    const NOW: u64 = 1_000;
    const BASE_FEE: u64 = 1_000_000_000;
    const BENEFICIARY: Address = address!("0x00000000000000000000000000000000000000bb");

    /// Extra execution gas the warmth probes burn via `JUMPDEST` no-ops (1 gas
    /// each). These probes carry little calldata and do almost no work, so their
    /// `calls` otherwise spend less than the EIP-7623 calldata-floor premium
    /// (`6 gas/token`) — the floor would then clamp both the cold and the warm
    /// outcome to the same value and mask the 2,100-vs-100 SLOAD delta the tests
    /// measure. Padding execution above the floor keeps that delta observable.
    const WARMTH_PROBE_PAD_GAS: u64 = 5_000;

    /// `JUMPDEST * WARMTH_PROBE_PAD_GAS` (each a 1-gas straight-line no-op) then
    /// `PUSH1 0; SLOAD; STOP`. The padding is *deployed* code, not transaction
    /// bytes, so it raises only execution gas — never `tx_payload_cost` — and the
    /// intrinsic breakdown is unchanged from the bare `60005400` probe.
    fn warmth_probe_loader_code() -> Bytes {
        let mut code = vec![0x5bu8; WARMTH_PROBE_PAD_GAS as usize];
        code.extend_from_slice(&[0x60, 0x00, 0x54, 0x00]);
        Bytes::from(code)
    }

    fn signing_key(byte: u8) -> SigningKey {
        SigningKey::from_slice(&[byte; 32]).unwrap()
    }

    fn eoa_address(key: &SigningKey) -> Address {
        let point = key.verifying_key().to_encoded_point(false);
        Address::from_slice(&keccak256(&point.as_bytes()[1..])[12..])
    }

    /// 65-byte `r || s || v` signature (`v` in `{27, 28}`, low-s) over `hash`.
    fn eoa_sig(key: &SigningKey, hash: B256) -> Bytes {
        let (signature, recid) = key.sign_prehash_recoverable(hash.as_slice()).unwrap();
        let mut out = vec![0u8; 65];
        out[..64].copy_from_slice(&signature.to_bytes());
        out[64] = recid.to_byte() + 27;
        Bytes::from(out)
    }

    fn base_tx() -> TxBase {
        TxBase {
            chain_id: CHAIN_ID,
            sender: None,
            nonce_key: U256::ZERO,
            nonce_sequence: 0,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 1_000_000_000,
            max_fee_per_gas: 5_000_000_000,
            gas_limit: 1_000_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: None,
        }
    }

    fn eoa_signed(tx: TxBase, key: &SigningKey) -> TxBaseSigned {
        let hash = tx.sender_signature_hash();
        TxBaseSigned::new(tx, eoa_sig(key, hash), Bytes::new())
    }

    fn into_base_tx(signed: &TxBaseSigned) -> BaseTransaction<revm::context::TxEnv> {
        let envelope = BaseTxEnvelope::Base(signed.clone());
        let encoded: Bytes = alloy_eips::eip2718::Encodable2718::encoded_2718(&envelope).into();
        BaseTransaction::from_encoded_tx(&envelope, Address::ZERO, encoded)
    }

    /// Runs `signed` once as `sender` on the read-only `eth_call` path
    /// ([`TxBaseExecutionMode::Call`]) against `evm`'s current state. The result
    /// reports the metered charge ([`TxBaseOutcome::metered_gas`] of sender
    /// intrinsic plus call-pool gas, gross of refunds). Settlement reports the
    /// reserved budget instead, because gas-limit billing is active wherever
    /// Base transactions are, so tests that pin execution-gas accounting measure it here.
    fn metered_call(
        evm: &mut BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap>,
        signed: &TxBaseSigned,
        sender: Address,
    ) -> ExecutionResult<BaseHaltReason> {
        let mut call = into_base_tx(signed);
        call.base.caller = sender;
        if let Some(parts) = call.base_tx.as_mut() {
            parts.mode = TxBaseExecutionMode::Call;
        }
        evm.transact_raw(call).expect("eth_call simulation runs").result
    }

    /// Builds an EVM with `balance` funded to `sender`, optionally deploying
    /// `code` at the given contract addresses.
    fn evm_with_accounts(
        balance: U256,
        sender: Address,
        contracts: &[(Address, Bytes)],
    ) -> BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap> {
        let mut db = InMemoryDB::default();
        db.insert_account_info(sender, AccountInfo { balance, ..Default::default() });
        for (addr, code) in contracts {
            db.insert_account_info(
                *addr,
                AccountInfo {
                    code_hash: keccak256(code),
                    code: Some(Bytecode::new_raw(code.clone())),
                    ..Default::default()
                },
            );
        }
        Context::base()
            .with_db(db)
            .with_cfg(
                CfgEnv::new_with_spec(BaseSpecId::new(BaseUpgrade::Everest))
                    .with_chain_id(CHAIN_ID),
            )
            .with_block(BlockEnv {
                number: U256::from(1u64),
                timestamp: U256::from(NOW),
                basefee: BASE_FEE,
                beneficiary: BENEFICIARY,
                ..Default::default()
            })
            .build_with_inspector(NoOpInspector)
    }

    fn evm_with(
        balance: U256,
        sender: Address,
    ) -> BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap> {
        evm_with_accounts(balance, sender, &[])
    }

    fn seed_account_code(
        evm: &mut BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap>,
        address: Address,
        code: Bytes,
    ) {
        let db = evm.ctx_mut().journal_mut().db_mut();
        let mut info = db.basic(address).expect("in-memory account read").unwrap_or_default();
        info.code_hash = keccak256(&code);
        info.code = Some(Bytecode::new_raw(code));
        db.insert_account_info(address, info);
    }

    fn journal_account_code(
        evm: &mut BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap>,
        address: Address,
    ) -> Bytes {
        evm.ctx_mut()
            .journal_mut()
            .load_account_with_code(address)
            .expect("in-memory account code load")
            .info
            .code
            .as_ref()
            .map_or_else(Bytes::new, Bytecode::original_bytes)
    }

    /// The EIP-7623 floor is applied to the settled sender charge: a data-heavy
    /// transaction whose `calls` execute cheaply is billed
    /// `sender_floor + payer_auth_cost`, while one that outspends the floor
    /// pays the standard branch. Payer authentication is the same either way.
    /// Under gas-limit billing neither branch applies: the charge is the reserved
    /// budget, `gas_limit + payer_auth_cost`, whatever the `calls` spent or
    /// refunded.
    #[test]
    fn billable_gas_applies_the_eip7623_sender_floor() {
        // `billable_gas` reads only the feature from the spec. Denim predates both
        // the feature and Base transactions themselves, so it stands in for a spec without it.
        let metered = BaseSpecId::new(BaseUpgrade::Denim);
        assert!(!metered.is_feature_enabled(BaseFeature::GasLimitBilling));
        let reserved = BaseSpecId::new(BaseUpgrade::Everest);
        assert!(reserved.is_feature_enabled(BaseFeature::GasLimitBilling));

        let base = TxBaseOutcome {
            sender: Address::ZERO,
            payer: Address::ZERO,
            gas_limit: 1_000_000,
            sender_intrinsic: 100_000,
            sender_floor: 130_000,
            payer_auth_cost: 5_000,
            execution_gas_available: 900_000,
            effective: u128::from(BASE_FEE),
            base_fee: u128::from(BASE_FEE),
            bump_protocol_nonce: false,
        };

        // Cheap execution: sender_intrinsic + call_gas_spent (110_000) is below the
        // 130_000 floor, so the sender portion is raised to the floor.
        let cheap = CallsResult {
            call_gas_spent: 10_000,
            refund: 0,
            reverted: false,
            output: Bytes::new(),
            committed_phases: 0,
        };
        assert_eq!(
            TxBaseExecutor::billable_gas(&base, &cheap, metered),
            base.sender_floor + base.payer_auth_cost,
        );

        // Heavy execution: sender_intrinsic + call_gas_spent (600_000) clears the
        // floor, so the standard post-refund branch is billed.
        let heavy = CallsResult { call_gas_spent: 500_000, ..cheap.clone() };
        assert_eq!(
            TxBaseExecutor::billable_gas(&base, &heavy, metered),
            base.sender_intrinsic + heavy.call_gas_spent + base.payer_auth_cost,
        );

        // Gas-limit billing: the reserved budget is billed regardless of spend,
        // floor, or refund.
        let reserved_budget = base.gas_limit + base.payer_auth_cost;
        let refunding = CallsResult { refund: 100_000, ..heavy.clone() };
        for calls in [&cheap, &heavy, &refunding] {
            assert_eq!(TxBaseExecutor::billable_gas(&base, calls, reserved), reserved_budget);
        }
    }

    #[test]
    fn eoa_self_pay_transaction_executes_and_charges_sender() {
        let key = signing_key(0x22);
        let sender = eoa_address(&key);
        let signed = eoa_signed(base_tx(), &key);

        let initial_balance = U256::from(10u64).pow(U256::from(18u64));
        let mut evm = evm_with(initial_balance, sender);
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("Base tx should execute");

        let result = outcome.result;
        assert!(result.is_success(), "expected success, got {result:?}");
        assert!(result.gas().tx_gas_used() > 0);

        // The sender's protocol nonce was bumped and, with no explicit delegation
        // entry, the code-less EOA sender stays code-less.
        let sender_acc = outcome.state.get(&sender).expect("sender in state");
        assert_eq!(sender_acc.info.nonce, 1);
        assert!(sender_acc.info.is_empty_code_hash(), "sender must not be implicitly delegated");
        let ExecutionResult::Success { logs, .. } = &result else { unreachable!() };
        assert!(logs.is_empty(), "no delegation event without a delegation entry");
        assert!(sender_acc.info.balance < initial_balance, "payer should be debited");

        // Fees were routed: base fee to the vault, priority tip to the beneficiary.
        assert!(outcome.state.contains_key(&Predeploys::BASE_FEE_VAULT));
        assert!(outcome.state.contains_key(&BENEFICIARY));
    }

    /// A dispatched call carrying `value` moves that wei from the sender to the
    /// call target, matching mainnet `CALL` value semantics.
    #[test]
    fn eoa_call_transfers_value_to_recipient() {
        let key = signing_key(0x51);
        let sender = eoa_address(&key);
        let recipient = address!("0x00000000000000000000000000000000000000e1");
        let transfer = U256::from(1_000_000u64);

        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: recipient, value: transfer, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);

        let initial_balance = U256::from(10u64).pow(U256::from(18u64));
        let mut evm = evm_with_accounts(initial_balance, sender, &[(recipient, bytes!("00"))]);
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("value transfer should run");

        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
        let recipient_acc = outcome.state.get(&recipient).expect("recipient in state");
        assert_eq!(recipient_acc.info.balance, transfer, "recipient credited the call value");
    }

    /// Execution publishes the sender to the `TxContext` precompile:
    /// `getTransactionSenderActorId()` returns the sender address right-aligned
    /// in a 32-byte word.
    #[test]
    fn calls_read_the_sender_actor_id_from_tx_context() {
        let key = signing_key(0x53);
        let sender = eoa_address(&key);
        let reader = address!("0x00000000000000000000000000000000000000e2");

        // Calls `getTransactionSenderActorId()` and stores the returned word in
        // slot 0.
        let selector = ITransactionContext::getTransactionSenderActorIdCall::SELECTOR;
        let mut code = vec![0x63];
        code.extend_from_slice(&selector);
        // PUSH1 0xe0 SHL PUSH1 0 MSTORE: the selector at memory[0..4].
        code.extend_from_slice(&[0x60, 0xe0, 0x1b, 0x60, 0x00, 0x52]);
        // CALL(gas, TxContext, 0, 0, 4, 0, 32).
        code.extend_from_slice(&[0x60, 0x20, 0x60, 0x00, 0x60, 0x04, 0x60, 0x00, 0x60, 0x00, 0x73]);
        code.extend_from_slice(TxContextStorage::ADDRESS.as_slice());
        code.extend_from_slice(&[0x5a, 0xf1]);
        // POP PUSH1 0 MLOAD PUSH1 0 SSTORE STOP.
        code.extend_from_slice(&[0x50, 0x60, 0x00, 0x51, 0x60, 0x00, 0x55, 0x00]);

        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: reader, value: U256::ZERO, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);

        let initial_balance = U256::from(10u64).pow(U256::from(18u64));
        let mut evm = evm_with_accounts(initial_balance, sender, &[(reader, Bytes::from(code))]);
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("Base tx should execute");

        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
        let stored =
            outcome.state.get(&reader).expect("reader in state").storage[&U256::ZERO].present_value;
        assert_eq!(B256::from(stored), sender.into_word());
    }

    /// A value-bearing call to an account that does not exist pays
    /// `NEW_ACCOUNT_COST` on top of the same call to an existing account.
    #[test]
    fn value_call_to_new_account_charges_account_creation() {
        let key = signing_key(0x53);
        let sender = eoa_address(&key);
        let recipient = address!("0x00000000000000000000000000000000000000e3");
        // Burns enough gas that both runs bill above the EIP-7623 calldata floor.
        let burner = address!("0x00000000000000000000000000000000000000e5");
        let mut burner_code = vec![0x5bu8; WARMTH_PROBE_PAD_GAS as usize];
        burner_code.push(0x00);
        let burner_code = Bytes::from(burner_code);
        let initial_balance = U256::from(10u64).pow(U256::from(18u64));
        let mut tx = base_tx();
        tx.calls = vec![vec![
            Call { to: recipient, value: U256::from(1u64), data: Bytes::new() },
            Call { to: burner, value: U256::ZERO, data: Bytes::new() },
        ]];
        let signed = eoa_signed(tx, &key);

        let metered = |accounts: &[(Address, Bytes)]| {
            let mut evm = evm_with_accounts(initial_balance, sender, accounts);
            let result = metered_call(&mut evm, &signed, sender);
            assert!(result.is_success(), "expected success, got {result:?}");
            result.tx_gas_used()
        };

        assert_eq!(
            metered(&[(burner, burner_code.clone())])
                - metered(&[(recipient, bytes!("00")), (burner, burner_code)]),
            TxBaseGasSchedule::NEW_ACCOUNT_COST
        );
    }

    /// A new-account charge that does not fit in the remaining call pool reverts
    /// the phase and meters only the gas already consumed. Zeroing the shared
    /// remainder would report the whole pool as spent.
    #[test]
    fn unaffordable_new_account_charge_does_not_burn_the_unspent_pool() {
        let key = signing_key(0x54);
        let sender = eoa_address(&key);
        let recipient = address!("0x00000000000000000000000000000000000000e4");
        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: recipient, value: U256::from(1u64), data: Bytes::new() }]];

        let intrinsic = IntrinsicGas::compute(&eoa_signed(tx.clone(), &key), sender);
        tx.gas_limit = intrinsic.sender_intrinsic() + TxBaseGasSchedule::NEW_ACCOUNT_COST - 1;
        let signed = eoa_signed(tx, &key);

        let initial_balance = U256::from(10u64).pow(U256::from(18u64));
        let mut evm = evm_with(initial_balance, sender);
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("tx should be included");

        assert!(!outcome.result.is_success(), "phase should revert when creation gas does not fit");
        assert_eq!(
            outcome.result.tx_gas_used(),
            signed.tx().gas_limit,
            "gas-limit billing settles the declared limit"
        );

        // The recipient's access is intrinsic and nothing else was spent, so the
        // metered charge is sender-intrinsic gas, raised to the EIP-7623 floor.
        let metered = metered_call(&mut evm_with(initial_balance, sender), &signed, sender);
        assert!(!metered.is_success(), "phase should revert when creation gas does not fit");
        assert_eq!(
            metered.tx_gas_used(),
            intrinsic.sender_intrinsic().max(intrinsic.sender_floor()),
            "unspent call gas must not be metered as spent"
        );
        assert!(metered.tx_gas_used() < signed.tx().gas_limit);
    }

    /// A call whose `value` exceeds the sender's spendable balance (after the
    /// self-pay gas prepay) reverts its phase like any other `CALL`: the
    /// transaction is still included and charged gas, but the recipient is not
    /// credited and the phase's state changes are rolled back.
    #[test]
    fn eoa_call_reverts_when_sender_cannot_cover_value() {
        let key = signing_key(0x52);
        let sender = eoa_address(&key);
        let recipient = address!("0x00000000000000000000000000000000000000e2");

        let mut tx = base_tx();
        // 1e18 wei — far more than the funded balance below.
        let transfer = U256::from(10u64).pow(U256::from(18u64));
        tx.calls = vec![vec![Call { to: recipient, value: transfer, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);

        // 1e16 wei covers worst-case gas (gas_limit 1e6 * max_fee 5e9 = 5e15) but
        // is far below the 1e18 call value, so the value transfer cannot succeed.
        let initial_balance = U256::from(10u64).pow(U256::from(16u64));
        let mut evm = evm_with_accounts(initial_balance, sender, &[(recipient, bytes!("00"))]);
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("tx should be included");

        assert!(!outcome.result.is_success(), "phase should revert on insufficient value");
        let recipient_balance =
            outcome.state.get(&recipient).map_or(U256::ZERO, |acc| acc.info.balance);
        assert!(recipient_balance.is_zero(), "recipient must not be credited on revert");
    }

    /// Cross-chain-replay guard: a Base transaction envelope signed for a foreign chain
    /// must be rejected at inclusion, not just at pool admission. The sender and
    /// payer signature hashes commit to the transaction's embedded `chain_id`, so
    /// the same bytes verify on any chain; only `TxBaseExecutor::execute`'s
    /// chain-id equality check stops it from advancing the nonce or charging the
    /// balance locally. Regression for the txpool-only `validate_static` gate.
    #[test]
    fn foreign_chain_id_is_rejected_at_inclusion() {
        let key = signing_key(0xa1);
        let sender = eoa_address(&key);
        let mut tx = base_tx();
        tx.chain_id = 1;
        let signed = eoa_signed(tx, &key);
        assert_eq!(signed.tx().chain_id, 1);

        let initial_balance = U256::from(10u64).pow(U256::from(18u64));
        let mut evm = evm_with(initial_balance, sender);
        assert_eq!(evm.ctx().cfg().chain_id(), CHAIN_ID);

        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        let EVMError::Transaction(BaseTransactionError::TxBase(reason)) = err else {
            panic!("foreign-chain Base tx must be rejected as a validity error, got {err:?}");
        };
        assert!(reason.contains("chain id mismatch"), "unexpected reason: {reason}");
    }

    /// The chain-id guard rejects only mismatches: an envelope whose embedded
    /// `chain_id` equals the local chain still executes normally.
    #[test]
    fn matching_chain_id_still_executes() {
        let key = signing_key(0xa2);
        let sender = eoa_address(&key);
        let mut tx = base_tx();
        tx.chain_id = CHAIN_ID;
        let signed = eoa_signed(tx, &key);

        let initial_balance = U256::from(10u64).pow(U256::from(18u64));
        let mut evm = evm_with(initial_balance, sender);
        let outcome =
            evm.transact_raw(into_base_tx(&signed)).expect("local-chain Base tx should execute");

        assert!(outcome.result.is_success());
        let sender_acc = outcome.state.get(&sender).expect("sender in state");
        assert_eq!(sender_acc.info.nonce, 1);
        assert!(sender_acc.info.balance < initial_balance);
    }

    /// A protocol nonce at `u64::MAX` cannot be bumped, so a key-0 transaction
    /// carrying that sequence would stay includable forever. Inclusion rejects it.
    #[test]
    fn saturated_protocol_nonce_is_rejected() {
        let key = signing_key(0x21);
        let sender = eoa_address(&key);
        let signed = eoa_signed(TxBase { nonce_sequence: u64::MAX, ..base_tx() }, &key);
        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        let db = evm.ctx_mut().journal_mut().db_mut();
        let mut info = db.basic(sender).expect("account").unwrap_or_default();
        info.nonce = u64::MAX;
        db.insert_account_info(sender, info);

        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        assert!(err.to_string().contains("u64::MAX"), "got {err}");
    }

    #[test]
    fn two_dimensional_nonce_is_incremented() {
        let key = signing_key(0x2a);
        let sender = eoa_address(&key);
        let nonce_key = U256::from(7);
        let current_nonce = 3;
        let nonce_slot = NonceManagerStorage::nonce_slot(sender, nonce_key).unwrap();

        let mut tx = base_tx();
        tx.nonce_key = nonce_key;
        tx.nonce_sequence = current_nonce;
        let signed = eoa_signed(tx, &key);
        let storage = [(NonceManagerStorage::ADDRESS, nonce_slot, U256::from(current_nonce))];
        let mut evm = evm_with_accounts_and_storage(
            U256::from(10u64).pow(U256::from(18u64)),
            sender,
            &[],
            &storage,
        );

        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("Base tx should execute");
        assert!(outcome.result.is_success());

        let nonce_account =
            outcome.state.get(&NonceManagerStorage::ADDRESS).expect("nonce manager in state");
        let stored_nonce =
            nonce_account.storage.get(&nonce_slot).expect("nonce slot updated").present_value;
        assert_eq!(stored_nonce, U256::from(current_nonce + 1));
        assert!(
            outcome.result.logs().iter().all(|log| log.address != NonceManagerStorage::ADDRESS),
            "the protocol nonce increment must not add a receipt log"
        );
    }

    /// A call that reads its own 2D nonce during simulation sees the
    /// post-increment sequence, as it would on inclusion.
    #[test]
    fn simulate_calls_see_the_advanced_two_dimensional_nonce() {
        let key = signing_key(0x2b);
        let sender = eoa_address(&key);
        let reader = address!("0x00000000000000000000000000000000000000ab");
        let nonce_key = 7u8;
        let current_nonce = 3u8;

        // STATICCALL getNonce(sender, nonce_key) and revert unless it returns
        // current_nonce + 1.
        let mut code = vec![0x63];
        code.extend_from_slice(&keccak256("getNonce(address,uint256)")[..4]);
        code.extend_from_slice(&[0x60, 0xe0, 0x1b, 0x60, 0x00, 0x52, 0x73]);
        code.extend_from_slice(sender.as_slice());
        code.extend_from_slice(&[0x60, 0x04, 0x52, 0x60, nonce_key, 0x60, 0x24, 0x52]);
        code.extend_from_slice(&[0x60, 0x20, 0x60, 0x00, 0x60, 0x44, 0x60, 0x00, 0x73]);
        code.extend_from_slice(NonceManagerStorage::ADDRESS.as_slice());
        code.extend_from_slice(&[0x5a, 0xfa, 0x50, 0x60, 0x00, 0x51, 0x60, current_nonce + 1]);
        let ok = u8::try_from(code.len() + 8).unwrap();
        code.extend_from_slice(&[0x14, 0x60, ok, 0x57, 0x60, 0x00, 0x80, 0xfd, 0x5b, 0x00]);

        let mut tx = base_tx();
        tx.nonce_key = U256::from(nonce_key);
        tx.nonce_sequence = current_nonce.into();
        tx.calls = vec![vec![Call { to: reader, value: U256::ZERO, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);
        let nonce_slot = NonceManagerStorage::nonce_slot(sender, U256::from(nonce_key)).unwrap();
        let mut evm = evm_with_accounts_and_storage(
            U256::from(10u64).pow(U256::from(18u64)),
            sender,
            &[(reader, code.into())],
            &[(NonceManagerStorage::ADDRESS, nonce_slot, U256::from(current_nonce))],
        );
        let mut call = into_base_tx(&signed);
        call.base.caller = sender;
        if let Some(parts) = call.base_tx.as_mut() {
            parts.mode = TxBaseExecutionMode::Call;
        }

        let outcome = evm.transact_raw(call).expect("call simulation runs");
        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
    }

    #[test]
    fn transact_raw_rejects_delegation_over_ordinary_sender_code_without_replacing_it() {
        let key = signing_key(0x23);
        let sender = eoa_address(&key);
        let ordinary_code = bytes!("60006000");
        let target = address!("0x00000000000000000000000000000000000000dd");
        let mut tx = base_tx();
        tx.sender = Some(sender);
        tx.account_changes = vec![AccountChange::Delegation(Delegation { target })];
        let signed = named_signed(tx, &key);
        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        seed_account_code(&mut evm, sender, ordinary_code.clone());

        let error = evm.transact_raw(into_base_tx(&signed)).unwrap_err();

        let EVMError::Transaction(BaseTransactionError::TxBase(reason)) = error else {
            panic!("ordinary sender code must reject delegation inclusion, got {error:?}");
        };
        assert!(
            reason.contains("delegation cannot replace non-delegation code"),
            "unexpected delegation rejection: {reason}"
        );
        assert_eq!(journal_account_code(&mut evm, sender), ordinary_code);
    }

    /// Inclusion validates the nonce before authorizing or applying account
    /// changes, so a stale transaction is rejected for its nonce even when an
    /// account change would also fail.
    #[test]
    fn stale_nonce_is_rejected_before_account_changes() {
        let key = signing_key(0x25);
        let sender = eoa_address(&key);
        let ordinary_code = bytes!("60006000");
        let mut tx = base_tx();
        tx.sender = Some(sender);
        tx.account_changes = vec![AccountChange::Delegation(Delegation {
            target: address!("0x00000000000000000000000000000000000000dd"),
        })];
        let signed = named_signed(tx, &key);
        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        seed_account_code(&mut evm, sender, ordinary_code.clone());
        let db = evm.ctx_mut().journal_mut().db_mut();
        let mut info = db.basic(sender).expect("account").unwrap_or_default();
        info.nonce = 1;
        db.insert_account_info(sender, info);

        let error = evm.transact_raw(into_base_tx(&signed)).unwrap_err();

        let EVMError::Transaction(BaseTransactionError::TxBase(reason)) = error else {
            panic!("a stale nonce must reject inclusion, got {error:?}");
        };
        assert!(reason.contains("below the channel nonce"), "unexpected rejection: {reason}");
        assert_eq!(journal_account_code(&mut evm, sender), ordinary_code);
    }

    /// A delegation must consume the protocol nonce: inclusion accepts it on
    /// nonce key 0, leaving the delegated account with a non-zero nonce, and
    /// rejects it on a 2D nonce lane or nonce-free.
    #[test]
    fn delegation_requires_protocol_nonce() {
        let key = signing_key(0x27);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000dd");
        let transact = |nonce_key: U256| {
            let mut tx = base_tx();
            tx.nonce_key = nonce_key;
            tx.account_changes = vec![AccountChange::Delegation(Delegation { target })];
            let signed = eoa_signed(tx, &key);
            let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
            evm.transact_raw(into_base_tx(&signed))
        };

        let outcome = transact(U256::ZERO).expect("delegation on the protocol nonce executes");
        assert!(outcome.result.is_success());
        let sender_acc = outcome.state.get(&sender).expect("sender in state");
        assert_eq!(sender_acc.info.nonce, 1);
        assert!(!sender_acc.info.is_empty_code_hash(), "delegation indicator must be installed");

        for nonce_key in [U256::from(7), TxBaseConstants::NONCE_KEY_MAX] {
            let error = transact(nonce_key).unwrap_err();
            let EVMError::Transaction(BaseTransactionError::TxBase(reason)) = error else {
                panic!("a delegation off the protocol nonce must reject inclusion, got {error:?}");
            };
            assert!(
                reason.contains("must use the protocol nonce"),
                "unexpected rejection: {reason}"
            );
        }
    }

    #[test]
    fn explicit_zero_delegation_remains_cleared() {
        let key = signing_key(0x24);
        let sender = eoa_address(&key);
        let mut tx = base_tx();
        tx.account_changes = vec![AccountChange::Delegation(Delegation { target: Address::ZERO })];
        let signed = eoa_signed(tx, &key);
        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        seed_account_code(
            &mut evm,
            sender,
            Bytecode::new_eip7702(address!("0x00000000000000000000000000000000000000dd"))
                .original_bytes(),
        );

        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("clear should execute");
        let sender_acc = outcome.state.get(&sender).expect("sender in state");
        assert!(sender_acc.info.is_empty_code_hash(), "explicit zero target must remain cleared");

        let ExecutionResult::Success { logs, .. } = &outcome.result else {
            panic!("expected successful clear, got {:?}", outcome.result);
        };
        assert!(logs.is_empty(), "delegation updates emit no protocol logs");
    }

    #[test]
    fn simulate_rejects_delegation_over_ordinary_sender_code_and_rolls_back() {
        let key = signing_key(0x25);
        let sender = eoa_address(&key);
        let ordinary_code = bytes!("60016000");
        let target = address!("0x00000000000000000000000000000000000000dd");
        let mut tx = base_tx();
        tx.sender = Some(sender);
        tx.account_changes = vec![AccountChange::Delegation(Delegation { target })];
        let signed = named_signed(tx, &key);
        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        seed_account_code(&mut evm, sender, ordinary_code.clone());
        evm.ctx_mut().tx = into_base_tx(&signed);
        evm.ctx_mut().tx.base.caller = sender;

        let error = TxBaseExecutor::simulate(&mut evm).unwrap_err();

        let EVMError::Transaction(BaseTransactionError::TxBase(reason)) = error else {
            panic!("ordinary sender code must reject delegation simulation, got {error:?}");
        };
        assert!(
            reason.contains("delegation cannot replace non-delegation code"),
            "unexpected delegation rejection: {reason}"
        );
        assert_eq!(journal_account_code(&mut evm, sender), ordinary_code);
    }

    #[test]
    fn simulate_explicit_zero_delegation_clears_without_logs() {
        let key = signing_key(0x26);
        let sender = eoa_address(&key);
        let mut tx = base_tx();
        tx.account_changes = vec![AccountChange::Delegation(Delegation { target: Address::ZERO })];
        let signed = eoa_signed(tx, &key);
        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        seed_account_code(
            &mut evm,
            sender,
            Bytecode::new_eip7702(address!("0x00000000000000000000000000000000000000dd"))
                .original_bytes(),
        );
        evm.ctx_mut().tx = into_base_tx(&signed);
        evm.ctx_mut().tx.base.caller = sender;

        let result = TxBaseExecutor::simulate(&mut evm).expect("clear should simulate");
        let ExecutionResult::Success { logs, .. } = result else {
            panic!("expected successful simulation, got {result:?}");
        };
        assert!(logs.is_empty(), "delegation updates emit no protocol logs");
    }

    #[test]
    fn simulate_estimate_covers_execution_gas_without_a_signature() {
        let key = signing_key(0x77);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000c5");

        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);
        let initial = U256::from(10u64).pow(U256::from(18u64));

        // Reference: the metered charge of the fully-signed transaction (the
        // `eth_call` path) and its settled charge, then estimate over the same
        // shape with the sender supplied as `from` (the signature is never
        // recovered on the simulate path).
        let charges = || {
            let fresh = || evm_with_accounts(initial, sender, &[(target, bytes!("00"))]);
            let settled = fresh()
                .transact_raw(into_base_tx(&signed))
                .expect("tx should execute")
                .result
                .gas()
                .tx_gas_used();
            let metered = metered_call(&mut fresh(), &signed, sender).tx_gas_used();
            let mut evm_sim = fresh();
            evm_sim.ctx_mut().tx = into_base_tx(&signed);
            evm_sim.ctx_mut().tx.base.caller = sender;
            let sim_result =
                TxBaseExecutor::simulate(&mut evm_sim).expect("estimation should succeed");
            assert!(sim_result.is_success(), "estimation should report success");
            (settled, metered, sim_result.tx_gas_used())
        };

        // The estimate is a gas *limit* that must cover the metered execution
        // charge. This transaction calls a STOP contract (no nested calls, no
        // SSTORE/SELFDESTRUCT), so it loses no gas to EIP-150 forwarding and earns
        // no refund, so the estimate is the metered charge exactly. Gas-limit
        // billing settles the declared limit rather than the metered charge.
        let (settled, metered, sim_gas) = charges();
        assert!(sim_gas > 0, "estimated gas should be positive");
        assert_eq!(sim_gas, metered);
        assert_eq!(
            settled,
            base_tx().gas_limit,
            "gas-limit billing must settle a self-paid transaction at its declared limit",
        );

        // Estimation never commits: a fresh execution after it still bumps the
        // nonce from zero, proving no nonce was consumed by the simulation.
        let mut evm_after = evm_with_accounts(initial, sender, &[(target, bytes!("00"))]);
        let after = evm_after.transact_raw(into_base_tx(&signed)).expect("tx should execute");
        assert_eq!(after.state.get(&sender).expect("sender").info.nonce, 1);
    }

    // ---- Gas-limit billing (BaseFeature::GasLimitBilling) ----

    /// Operator fee scalar seeded into the `L1Block` predeploy for the settlement
    /// tests, so the operator fee is gas-proportional and distinguishes a charge
    /// on metered gas from one on the reserved budget.
    const OPERATOR_FEE_SCALAR: u32 = 1;

    /// `L1Block` storage entry carrying [`OPERATOR_FEE_SCALAR`] (and a zero
    /// operator-fee constant) in the packed operator-fee scalars slot.
    fn operator_fee_storage() -> (Address, U256, U256) {
        let mut slot = [0u8; 32];
        slot[L1BlockInfo::OPERATOR_FEE_SCALAR_OFFSET..L1BlockInfo::OPERATOR_FEE_SCALAR_OFFSET + 4]
            .copy_from_slice(&OPERATOR_FEE_SCALAR.to_be_bytes());
        (
            Predeploys::L1_BLOCK_INFO,
            L1BlockInfo::OPERATOR_FEE_SCALARS_SLOT,
            U256::from_be_bytes(slot),
        )
    }

    /// Operator fee owed on `gas` under [`operator_fee_storage`] (post-Jovian
    /// `gas * scalar * 100` wei).
    fn operator_fee(gas: u64) -> U256 {
        U256::from(gas)
            * U256::from(OPERATOR_FEE_SCALAR)
            * U256::from(L1BlockInfo::OPERATOR_FEE_JOVIAN_MULTIPLIER)
    }

    /// Funding given to the payer in the settlement tests.
    fn settlement_funding() -> U256 {
        U256::from(10u64).pow(U256::from(18u64))
    }

    /// An EVM for the settlement tests: `payer` funded, `contracts` deployed, the
    /// operator fee scalar seeded, and the spec set to `upgrade`.
    fn settlement_evm(
        upgrade: BaseUpgrade,
        payer: Address,
        contracts: &[(Address, Bytes)],
    ) -> BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap> {
        let mut evm = evm_with_accounts_and_storage(
            settlement_funding(),
            payer,
            contracts,
            &[operator_fee_storage()],
        );
        evm.ctx_mut().cfg.spec = BaseSpecId::new(upgrade);
        evm
    }

    /// What settling one Base transaction moved: the gas the result reports,
    /// the payer's debit, each fee recipient's credit, and the resulting state.
    struct Settlement {
        success: bool,
        gas_used: u64,
        /// What the executor published for the builder's events.
        metered: MeteredGas,
        paid: U256,
        state: EvmState,
        tip: U256,
        burned: U256,
        l1_fee: U256,
        operator_fee: U256,
    }

    impl Settlement {
        /// Total credited to fee recipients; equals `paid` when settlement neither
        /// mints nor burns.
        fn received(&self) -> U256 {
            self.tip + self.burned + self.l1_fee + self.operator_fee
        }

        /// The protocol nonce of `address` after the transaction.
        fn nonce(&self, address: Address) -> u64 {
            self.state.get(&address).map(|acc| acc.info.nonce).unwrap_or_default()
        }
    }

    /// Executes the fully-signed `signed` under `upgrade`, paid by `payer`.
    fn settle(
        upgrade: BaseUpgrade,
        signed: &TxBaseSigned,
        payer: Address,
        contracts: &[(Address, Bytes)],
    ) -> Settlement {
        settle_on(&mut settlement_evm(upgrade, payer, contracts), signed, payer)
    }

    /// Executes the fully-signed `signed` on `evm`, a [`settlement_evm`] that
    /// funded `payer`.
    fn settle_on(
        evm: &mut BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap>,
        signed: &TxBaseSigned,
        payer: Address,
    ) -> Settlement {
        let outcome = evm.transact_raw(into_base_tx(signed)).expect("tx should execute");
        let metered = MeteredGas::take().expect("a settled transaction publishes its metered gas");
        let balance = |address: Address| {
            outcome.state.get(&address).map(|acc| acc.info.balance).unwrap_or_default()
        };
        Settlement {
            success: outcome.result.is_success(),
            gas_used: outcome.result.tx_gas_used(),
            metered,
            paid: settlement_funding() - balance(payer),
            tip: balance(BENEFICIARY),
            burned: balance(Predeploys::BASE_FEE_VAULT),
            l1_fee: balance(Predeploys::L1_FEE_VAULT),
            operator_fee: balance(Predeploys::OPERATOR_FEE_VAULT),
            state: outcome.state,
        }
    }

    /// Estimates `signed` under `upgrade` from `from` (no signature recovered),
    /// with `payer` funded; returns the recommended gas limit.
    fn estimate(
        upgrade: BaseUpgrade,
        signed: &TxBaseSigned,
        from: Address,
        payer: Address,
        contracts: &[(Address, Bytes)],
    ) -> u64 {
        let mut evm = settlement_evm(upgrade, payer, contracts);
        evm.ctx_mut().tx = into_base_tx(signed);
        evm.ctx_mut().tx.base.caller = from;
        if let Some(parts) = evm.ctx_mut().tx.base_tx.as_mut() {
            parts.mode = TxBaseExecutionMode::Simulate;
        }
        let result = TxBaseExecutor::simulate(&mut evm).expect("estimate succeeds");
        assert!(result.is_success(), "estimate should report success, got {result:?}");
        result.tx_gas_used()
    }

    /// Under gas-limit billing, active wherever Base transactions are, a self-paid
    /// transaction is billed and reports its whole `gas_limit`, however little the
    /// `calls` consume: base-fee burn, coinbase tip and operator fee are all
    /// computed on the limit, and nothing is minted or burned.
    #[test]
    fn gas_limit_billing_settles_self_pay_at_the_declared_limit() {
        let key = signing_key(0x78);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000c6");
        let contracts = [(target, bytes!("00"))];

        let tx = TxBase {
            calls: vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]],
            ..base_tx()
        };
        let gas_limit = tx.gas_limit;
        let priority_fee = tx.max_priority_fee_per_gas;
        let effective = u128::from(BASE_FEE) + priority_fee;
        assert!(effective <= tx.max_fee_per_gas, "fixture must not be capped by max_fee");
        let signed = eoa_signed(tx, &key);

        let metered = metered_call(
            &mut settlement_evm(BaseUpgrade::Everest, sender, &contracts),
            &signed,
            sender,
        );
        assert!(metered.is_success());
        assert!(metered.tx_gas_used() < gas_limit, "fixture must leave gas unused");

        let billed = settle(BaseUpgrade::Everest, &signed, sender, &contracts);
        assert!(billed.success);
        assert_eq!(billed.gas_used, gas_limit, "result must report the reserved budget");
        // The metered gas survives for telemetry; a self-paid transaction reserves no
        // payer authentication, so the reserved budget is the limit alone.
        assert_eq!(
            billed.metered,
            MeteredGas { gas_used: metered.tx_gas_used(), payer_auth_gas_reserved: Some(0) }
        );
        assert_eq!(billed.tip, U256::from(priority_fee) * U256::from(gas_limit));
        assert_eq!(billed.burned, U256::from(BASE_FEE) * U256::from(gas_limit));
        assert_eq!(billed.operator_fee, operator_fee(gas_limit));
        assert_eq!(
            billed.paid,
            U256::from(effective) * U256::from(gas_limit) + billed.l1_fee + billed.operator_fee
        );
        assert_eq!(billed.paid, billed.received(), "billing must neither mint nor burn");
    }

    /// A transaction whose only call reverts (the validity-transaction shape) is
    /// still included, and under gas-limit billing it settles its declared budget
    /// with the full priority fee going to the sequencer rather than the metered
    /// cost of the early revert.
    #[test]
    fn gas_limit_billing_settles_a_reverting_call_at_the_declared_limit() {
        let key = signing_key(0x79);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000c7");
        // PUSH1 0, PUSH1 0, REVERT.
        let contracts = [(target, bytes!("60006000fd"))];

        let tx = TxBase {
            calls: vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]],
            ..base_tx()
        };
        let gas_limit = tx.gas_limit;
        let priority_fee = tx.max_priority_fee_per_gas;
        let signed = eoa_signed(tx, &key);

        let metered = metered_call(
            &mut settlement_evm(BaseUpgrade::Everest, sender, &contracts),
            &signed,
            sender,
        );
        assert!(!metered.is_success(), "the call must revert");
        assert!(metered.tx_gas_used() < gas_limit, "the revert must leave gas unused");

        let billed = settle(BaseUpgrade::Everest, &signed, sender, &contracts);
        assert!(!billed.success, "the call must still revert");
        assert_eq!(billed.gas_used, gas_limit, "result must report the reserved budget");
        assert_eq!(
            billed.metered,
            MeteredGas { gas_used: metered.tx_gas_used(), payer_auth_gas_reserved: Some(0) }
        );
        assert_eq!(billed.tip, U256::from(priority_fee) * U256::from(gas_limit));
        assert_eq!(billed.burned, U256::from(BASE_FEE) * U256::from(gas_limit));
        assert_eq!(billed.operator_fee, operator_fee(gas_limit));
        assert_eq!(billed.paid, billed.received(), "billing must neither mint nor burn");
    }

    /// Under gas-limit billing the estimate excludes payer authentication, because
    /// settlement adds `payer_auth_cost` on top of whatever limit the sender declares:
    /// a sponsored transaction settles its declared limit plus `payer_auth_cost` once,
    /// rather than paying for payer authentication twice.
    #[test]
    fn gas_limit_billing_estimate_excludes_payer_auth_so_it_is_billed_once() {
        let key = signing_key(0x38);
        let sender = eoa_address(&key);
        let payer_key = signing_key(0x39);
        let payer = eoa_address(&payer_key);
        let target = address!("0x00000000000000000000000000000000000000ca");
        let contracts = [(target, bytes!("00"))];

        let tx = TxBase {
            payer: Some(TxBaseConstants::OPEN_PAYER),
            calls: vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]],
            ..base_tx()
        };
        let effective = u128::from(BASE_FEE) + tx.max_priority_fee_per_gas;
        let intrinsic_of = |signed: &TxBaseSigned| IntrinsicGas::compute(signed, sender);

        // Estimate the way `eth_estimateGas` does: nobody has signed yet, so both
        // auth blobs are 65-byte placeholders of all-non-zero bytes (the RPC's
        // `STUB_AUTH_FILL`). No real signature costs more.
        let placeholder = Bytes::from([0xff_u8; 65]);
        let unsigned = TxBaseSigned::new(tx.clone(), placeholder.clone(), placeholder);
        let estimated = intrinsic_of(&unsigned);
        assert!(
            estimated.payer_auth_cost > 0,
            "a sponsored transaction meters payer authentication"
        );

        // The estimate is the sender budget alone: sender-intrinsic gas (which
        // already holds the STOP target's cold access as the first call), raised
        // to the sender's EIP-7623 floor, with no payer authentication folded in.
        let estimate_gas = estimate(BaseUpgrade::Everest, &unsigned, sender, payer, &contracts);
        assert_eq!(
            estimate_gas,
            estimated.sender_intrinsic().max(estimated.sender_floor()),
            "the estimate must exclude `payer_auth_cost` under gas-limit billing",
        );

        // Sign at exactly `gas_limit = estimate`, as a wallet would, with no slack.
        let declared_tx = TxBase { gas_limit: estimate_gas, ..tx };
        let declared = TxBaseSigned::new(
            declared_tx.clone(),
            eoa_sig(&key, declared_tx.sender_signature_hash()),
            eoa_sig(&payer_key, declared_tx.payer_signature_hash(sender)),
        );
        let actual = intrinsic_of(&declared);
        // Real signatures never cost more than the placeholders, so the estimate still
        // clears the sender floor and leaves the calls at least the searched pool.
        assert!(actual.sender_intrinsic() <= estimated.sender_intrinsic());
        assert!(actual.sender_floor() <= estimated.sender_floor());

        let billed = settle(BaseUpgrade::Everest, &declared, payer, &contracts);
        assert!(billed.success, "`gas_limit = estimate` must be a sufficient limit");
        // Billed once: the declared limit plus the real payer authentication.
        assert_eq!(billed.gas_used, estimate_gas + actual.payer_auth_cost);
        assert_eq!(
            billed.paid,
            U256::from(effective) * U256::from(billed.gas_used)
                + billed.l1_fee
                + operator_fee(billed.gas_used)
        );
        assert_eq!(billed.paid, billed.received(), "billing must neither mint nor burn");
    }

    /// A sponsored transaction publishes, for the builder's events, the gas it would have
    /// been billed without gas-limit billing (payer authentication included) and the reserved
    /// payer authentication (`payer_auth_cost`) that the bill adds on top of the declared limit,
    /// so `gas_used == gas_limit + payer_auth_gas_reserved`.
    #[test]
    fn gas_limit_billing_publishes_metered_gas_and_reserved_payer_auth_for_a_sponsored_tx() {
        let key = signing_key(0x3a);
        let sender = eoa_address(&key);
        let payer_key = signing_key(0x3b);
        let payer = eoa_address(&payer_key);
        let target = address!("0x00000000000000000000000000000000000000cb");
        let contracts = [(target, bytes!("00"))];

        let tx = TxBase {
            payer: Some(TxBaseConstants::OPEN_PAYER),
            calls: vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]],
            ..base_tx()
        };
        let gas_limit = tx.gas_limit;
        let sender_auth = eoa_sig(&key, tx.sender_signature_hash());
        let payer_auth = eoa_sig(&payer_key, tx.payer_signature_hash(sender));
        let signed = TxBaseSigned::new(tx, sender_auth, payer_auth);
        let payer_auth_cost = IntrinsicGas::payer_auth_cost_of(&signed);
        assert!(payer_auth_cost > 0, "a sponsored transaction reserves payer authentication");

        let metered = metered_call(
            &mut settlement_evm(BaseUpgrade::Everest, payer, &contracts),
            &signed,
            sender,
        );
        assert!(metered.is_success());
        assert!(metered.tx_gas_used() < gas_limit, "the fixture must leave gas unused");

        let billed = settle(BaseUpgrade::Everest, &signed, payer, &contracts);
        assert!(billed.success);
        assert_eq!(billed.gas_used, gas_limit + payer_auth_cost);
        assert_eq!(
            billed.metered,
            MeteredGas {
                gas_used: metered.tx_gas_used(),
                payer_auth_gas_reserved: Some(payer_auth_cost)
            }
        );
    }

    /// Records the gas spent by the last frame to close, which for an inspected
    /// Base transaction is the synthetic transaction root.
    #[derive(Debug, Default)]
    struct RootGasSpent(Option<u64>);

    impl<CTX> Inspector<CTX> for RootGasSpent {
        fn call_end(&mut self, _: &mut CTX, _: &CallInputs, outcome: &mut CallOutcome) {
            self.0 = Some(outcome.result.gas.total_gas_spent());
        }
    }

    /// Under gas-limit billing a sponsored transaction settles
    /// `gas_limit + payer_auth_cost`, more than the sender's `gas_limit`. The trace
    /// root reports that billed gas, as the receipt does, instead of capping it
    /// at `gas_limit`.
    #[test]
    fn gas_limit_billing_trace_root_reports_the_billed_gas_of_a_sponsored_tx() {
        let key = signing_key(0x3c);
        let sender = eoa_address(&key);
        let payer_key = signing_key(0x3d);
        let payer = eoa_address(&payer_key);
        let target = address!("0x00000000000000000000000000000000000000cc");
        let contracts = [(target, bytes!("00"))];

        let tx = TxBase {
            payer: Some(TxBaseConstants::OPEN_PAYER),
            calls: vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]],
            ..base_tx()
        };
        let gas_limit = tx.gas_limit;
        let sender_auth = eoa_sig(&key, tx.sender_signature_hash());
        let payer_auth = eoa_sig(&payer_key, tx.payer_signature_hash(sender));
        let signed = TxBaseSigned::new(tx, sender_auth, payer_auth);
        let payer_auth_cost = IntrinsicGas::payer_auth_cost_of(&signed);
        assert!(payer_auth_cost > 0, "a sponsored transaction reserves payer authentication");

        let mut evm = settlement_evm(BaseUpgrade::Everest, payer, &contracts)
            .with_inspector(RootGasSpent::default());
        evm.set_inspector_enabled(true);
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("tx should execute");
        let _ = MeteredGas::take();
        assert!(outcome.result.is_success());
        assert_eq!(outcome.result.tx_gas_used(), gas_limit + payer_auth_cost);
        assert_eq!(
            evm.components().1.0,
            Some(gas_limit + payer_auth_cost),
            "the trace root must report the billed gas, not the sender's gas limit"
        );
    }

    /// With fee charging disabled, as `eth_call`, `eth_estimateGas` and
    /// unvalidated `eth_simulateV1` run, a self-paid transaction under gas-limit
    /// billing still consumes its nonce and moves its `value`, but pays no fee
    /// (nothing reaches the vaults or the coinbase) and reports the gas it
    /// metered rather than the reserved budget the same transaction is billed
    /// when fees are charged. The figure equals the `Call`-mode simulation's only
    /// because this fixture earns no refund: fee-free `execute` is net of the
    /// capped refund like standard `eth_call`, while `simulate` in `Call` mode is
    /// gross (see `fee_charge_disabled_execution_nets_the_capped_refund`).
    #[test]
    fn fee_charge_disabled_execution_meters_gas_and_moves_no_fees() {
        let key = signing_key(0x7a);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000c8");
        let contracts = [(target, bytes!("00"))];
        let value = U256::from(7);

        let tx = TxBase {
            calls: vec![vec![Call { to: target, value, data: Bytes::new() }]],
            ..base_tx()
        };
        let gas_limit = tx.gas_limit;
        let signed = eoa_signed(tx, &key);

        let metered = metered_call(
            &mut settlement_evm(BaseUpgrade::Everest, sender, &contracts),
            &signed,
            sender,
        );
        assert!(metered.is_success());
        let metered_gas = metered.tx_gas_used();
        assert!(metered_gas < gas_limit, "fixture must leave gas unused");

        let mut fee_free = settlement_evm(BaseUpgrade::Everest, sender, &contracts);
        fee_free.ctx_mut().cfg.disable_fee_charge = true;
        let unbilled = settle_on(&mut fee_free, &signed, sender);
        assert!(unbilled.success);
        assert_eq!(unbilled.gas_used, metered_gas, "must report metered gas, not the limit");
        assert_eq!(unbilled.paid, value, "only the call's value may leave the sender");
        assert_eq!(unbilled.received(), U256::ZERO, "no fee may reach any recipient");
        assert_eq!(unbilled.nonce(sender), 1, "the protocol nonce is still consumed");

        let billed = settle(BaseUpgrade::Everest, &signed, sender, &contracts);
        assert!(billed.success);
        assert_eq!(billed.gas_used, gas_limit, "fees on: the reserved budget is billed");
        assert!(billed.paid > value, "fees on: the sender pays for the reservation");
        assert_eq!(billed.paid - value, billed.received());
        assert_eq!(billed.nonce(sender), 1);
    }

    /// A sponsored transaction executed with fee charging disabled leaves the
    /// payer's balance untouched and reports the metered gas including payer
    /// authentication, below the `gas_limit + payer_auth_cost` budget it is billed
    /// when fees are charged; the sender's nonce is consumed either way.
    #[test]
    fn fee_charge_disabled_execution_does_not_debit_a_sponsoring_payer() {
        let key = signing_key(0x7b);
        let sender = eoa_address(&key);
        let payer_key = signing_key(0x7c);
        let payer = eoa_address(&payer_key);
        let target = address!("0x00000000000000000000000000000000000000c9");
        let contracts = [(target, bytes!("00"))];

        let tx = TxBase {
            payer: Some(TxBaseConstants::OPEN_PAYER),
            calls: vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]],
            ..base_tx()
        };
        let gas_limit = tx.gas_limit;
        let sender_auth = eoa_sig(&key, tx.sender_signature_hash());
        let payer_auth = eoa_sig(&payer_key, tx.payer_signature_hash(sender));
        let signed = TxBaseSigned::new(tx, sender_auth, payer_auth);
        let intrinsic = IntrinsicGas::compute(&signed, sender);
        assert!(
            intrinsic.payer_auth_cost > 0,
            "a sponsored transaction meters payer authentication"
        );

        let metered = metered_call(
            &mut settlement_evm(BaseUpgrade::Everest, payer, &contracts),
            &signed,
            sender,
        );
        assert!(metered.is_success());
        let metered_gas = metered.tx_gas_used();
        assert!(
            metered_gas < gas_limit + intrinsic.payer_auth_cost,
            "fixture must leave gas unused"
        );

        let mut fee_free = settlement_evm(BaseUpgrade::Everest, payer, &contracts);
        fee_free.ctx_mut().cfg.disable_fee_charge = true;
        let unbilled = settle_on(&mut fee_free, &signed, payer);
        assert!(unbilled.success);
        assert_eq!(unbilled.gas_used, metered_gas, "must report metered gas, not the budget");
        assert_eq!(unbilled.paid, U256::ZERO, "the payer must not be debited");
        assert_eq!(unbilled.received(), U256::ZERO, "no fee may reach any recipient");
        assert_eq!(unbilled.nonce(payer), 0, "a sponsoring payer's nonce is never touched");
        assert_eq!(unbilled.nonce(sender), 1, "the sender's protocol nonce is consumed");

        let billed = settle(BaseUpgrade::Everest, &signed, payer, &contracts);
        assert!(billed.success);
        assert_eq!(billed.gas_used, gas_limit + intrinsic.payer_auth_cost);
        assert_eq!(billed.paid, billed.received());
        assert!(billed.paid > U256::ZERO);
    }

    /// A fee-free execution whose call earns an EIP-3529 refund reports the gas
    /// net of the capped refund, as standard `eth_call` does, below the gross
    /// spend the `Call`-mode simulation reports (the pool the call needs) by
    /// exactly that refund; with fees on the reserved limit is billed regardless.
    #[test]
    fn fee_charge_disabled_execution_nets_the_capped_refund() {
        let key = signing_key(0x7d);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000cb");
        // `JUMPDEST * WARMTH_PROBE_PAD_GAS` keeps the net spend above the EIP-7623
        // floor, then `PUSH1 1 PUSH1 0 SSTORE` (slot 0: 0 -> 1) and
        // `PUSH1 0 PUSH1 0 SSTORE` (slot 0: 1 -> 0) `STOP`.
        let mut code = vec![0x5bu8; WARMTH_PROBE_PAD_GAS as usize];
        code.extend_from_slice(&[0x60, 0x01, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x00, 0x55, 0x00]);
        let contracts = [(target, Bytes::from(code))];

        // EIP-2929/EIP-3529 schedule, by hand. The first SSTORE pays the cold slot
        // access plus SSTORE_SET (original 0, writing non-zero); the second finds a
        // dirty slot and pays the warm SLOAD rate, and restoring the original zero
        // refunds SSTORE_SET minus that warm rate. The cold account access of
        // `target` is intrinsic, as the first call.
        const PUSH1_GAS: u64 = 3;
        const COLD_SLOAD_COST: u64 = 2_100;
        const SSTORE_SET: u64 = 20_000;
        const CALL_GAS_SPENT: u64 = WARMTH_PROBE_PAD_GAS
            + 4 * PUSH1_GAS
            + COLD_SLOAD_COST
            + SSTORE_SET
            + WARM_STORAGE_READ_COST;
        const RESTORE_ZERO_REFUND: u64 = SSTORE_SET - WARM_STORAGE_READ_COST;
        const EIP3529_REFUND_QUOTIENT: u64 = 5;

        let tx = TxBase {
            calls: vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]],
            ..base_tx()
        };
        let gas_limit = tx.gas_limit;
        let signed = eoa_signed(tx, &key);
        let intrinsic = IntrinsicGas::compute(&signed, sender);
        let gross = intrinsic.sender_intrinsic() + CALL_GAS_SPENT;
        let capped_refund = RESTORE_ZERO_REFUND.min(gross / EIP3529_REFUND_QUOTIENT);
        let net = gross - capped_refund;
        assert!(capped_refund > 0, "fixture must earn a refund");
        assert!(net > intrinsic.sender_floor(), "the EIP-7623 floor must not mask the refund");

        let metered = metered_call(
            &mut settlement_evm(BaseUpgrade::Everest, sender, &contracts),
            &signed,
            sender,
        );
        assert!(metered.is_success(), "expected success, got {metered:?}");
        assert_eq!(metered.tx_gas_used(), gross, "`Call`-mode simulation is gross of refund");

        let mut fee_free = settlement_evm(BaseUpgrade::Everest, sender, &contracts);
        fee_free.ctx_mut().cfg.disable_fee_charge = true;
        let unbilled = settle_on(&mut fee_free, &signed, sender);
        assert!(unbilled.success);
        assert_eq!(unbilled.gas_used, net, "must report metered gas net of the capped refund");
        assert_eq!(metered.tx_gas_used() - unbilled.gas_used, capped_refund);
        assert_eq!(unbilled.paid, U256::ZERO, "nothing may leave the sender");
        assert_eq!(unbilled.received(), U256::ZERO, "no fee may reach any recipient");
        assert_eq!(unbilled.nonce(sender), 1, "the protocol nonce is still consumed");
        let slot = unbilled.state.get(&target).and_then(|acc| acc.storage.get(&U256::ZERO));
        assert_eq!(slot.map(|s| s.present_value), Some(U256::ZERO), "slot 0 is restored");

        let billed = settle(BaseUpgrade::Everest, &signed, sender, &contracts);
        assert!(billed.success);
        assert_eq!(billed.gas_used, gas_limit, "fees on: the reserved budget is billed");
    }

    /// With fee charging disabled nothing is charged, so a payer who cannot afford
    /// the worst-case fee is not rejected: the standard handler skips
    /// `ensure_enough_balance` under the flag, and so must the Base transaction path. With
    /// fees on the same transaction is rejected as unable to pay.
    #[test]
    fn fee_charge_disabled_execution_skips_the_payer_balance_check() {
        let key = signing_key(0x7e);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000cc");
        let contracts = [(target, bytes!("00"))];
        let value = U256::from(5);

        let tx = TxBase {
            calls: vec![vec![Call { to: target, value, data: Bytes::new() }]],
            ..base_tx()
        };
        let signed = eoa_signed(tx, &key);
        let worst_case_fee =
            U256::from(signed.tx().gas_limit) * U256::from(signed.tx().max_fee_per_gas);
        assert!(value < worst_case_fee, "fixture must not afford the worst-case fee");

        // The sender holds only the call's `value`.
        let evm = |disable_fee_charge: bool| {
            let mut evm = evm_with_accounts(value, sender, &contracts);
            evm.ctx_mut().cfg.disable_fee_charge = disable_fee_charge;
            evm
        };

        let err = evm(false).transact_raw(into_base_tx(&signed)).unwrap_err();
        assert!(
            matches!(
                err,
                EVMError::Transaction(BaseTransactionError::Base(
                    InvalidTransaction::LackOfFundForMaxFee { .. }
                ))
            ),
            "fees on: an underfunded payer is rejected, got {err:?}"
        );

        let metered = metered_call(&mut evm(true), &signed, sender).tx_gas_used();
        let mut fee_free = evm(true);
        let outcome = fee_free.transact_raw(into_base_tx(&signed)).expect("fee-free execution");
        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
        assert_eq!(outcome.result.tx_gas_used(), metered, "must report metered gas");
        let balance = |address: Address| {
            outcome.state.get(&address).map(|acc| acc.info.balance).unwrap_or_default()
        };
        assert_eq!(balance(sender), U256::ZERO, "only the call's value leaves the sender");
        assert_eq!(balance(target), value, "the call's value is delivered");
        assert_eq!(balance(BENEFICIARY), U256::ZERO, "no fee reaches the beneficiary");
        assert_eq!(balance(Predeploys::BASE_FEE_VAULT), U256::ZERO);
        assert_eq!(outcome.state.get(&sender).map(|acc| acc.info.nonce), Some(1));
    }

    /// Builds an EVM with `balance` funded to `sender`, deploying `code` at
    /// each contract address and pre-seeding the given `(address, slot, value)`
    /// storage entries. Used by estimate tests that need known storage state.
    fn evm_with_accounts_and_storage(
        balance: U256,
        sender: Address,
        contracts: &[(Address, Bytes)],
        storage: &[(Address, U256, U256)],
    ) -> BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap> {
        let mut db = InMemoryDB::default();
        db.insert_account_info(sender, AccountInfo { balance, ..Default::default() });
        for (addr, code) in contracts {
            db.insert_account_info(
                *addr,
                AccountInfo {
                    code_hash: keccak256(code),
                    code: Some(Bytecode::new_raw(code.clone())),
                    ..Default::default()
                },
            );
        }
        for &(addr, slot, value) in storage {
            db.insert_account_storage(addr, slot, value).unwrap();
        }
        Context::base()
            .with_db(db)
            .with_cfg(
                CfgEnv::new_with_spec(BaseSpecId::new(BaseUpgrade::Everest))
                    .with_chain_id(CHAIN_ID),
            )
            .with_block(BlockEnv {
                number: U256::from(1u64),
                timestamp: U256::from(NOW),
                basefee: BASE_FEE,
                beneficiary: BENEFICIARY,
                ..Default::default()
            })
            .build_with_inspector(NoOpInspector)
    }

    #[test]
    fn simulate_estimate_covers_gross_gas_when_sstore_refund_earned() {
        // Proof that the estimate returns the GROSS call spend, not the net
        // billable charge. The target contract clears storage slot 0 (pre-seeded
        // to 1), earning an EIP-3529 SSTORE_CLEARS refund (~4800 gas). The net
        // charge `charge_gas` (gross less the refund, raised to the EIP-7623 floor
        // so the limit is admissible) as gas_limit leaves the call pool one
        // refund-unit short; the refund swamps any calldata-encoding
        // variance between the two gas-limit values (~16 gas), so that run
        // reliably OOGs. Assertions:
        //   - estimate_gas >= the metered gross charge, and > charge_gas
        //   - executing at gas_limit = charge_gas reverts (pool too small)
        //   - executing at gas_limit = estimate_gas succeeds
        //
        // Target bytecode: PUSH1 0, PUSH1 0, SSTORE (slot 0 ← 0), STOP.
        let key = signing_key(0x7b);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000e1");
        // PUSH1 0, PUSH1 0, SSTORE, STOP
        let sstore_clears = bytes!("600060005500");
        let initial = U256::from(10u64).pow(U256::from(18u64));
        // Slot 0 starts non-zero so the SSTORE (slot 0 ← 0) earns a refund.
        let storage = [(target, U256::ZERO, U256::from(1u64))];

        // EIP-3529 refund for clearing a non-zero slot.
        const SSTORE_CLEARS_REFUND: u64 = 4_800;

        // --- reference run at a generous limit to obtain the gross charge ---
        let mut tx_ref = base_tx();
        tx_ref.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed_ref = eoa_signed(tx_ref, &key);
        let mut evm_ref = evm_with_accounts_and_storage(
            initial,
            sender,
            &[(target, sstore_clears.clone())],
            &storage,
        );
        let gross_gas = metered_call(&mut evm_ref, &signed_ref, sender).tx_gas_used();
        let sender_floor = IntrinsicGas::compute(&signed_ref, sender).sender_floor();
        let charge_gas = (gross_gas - SSTORE_CLEARS_REFUND).max(sender_floor);

        // --- estimate (simulation never commits state) ---
        let mut tx_sim = base_tx();
        tx_sim.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed_sim = eoa_signed(tx_sim, &key);
        let mut evm_sim = evm_with_accounts_and_storage(
            initial,
            sender,
            &[(target, sstore_clears.clone())],
            &storage,
        );
        evm_sim.ctx_mut().tx = into_base_tx(&signed_sim);
        evm_sim.ctx_mut().tx.base.caller = sender;
        let estimate_gas = TxBaseExecutor::simulate(&mut evm_sim)
            .expect("estimation should succeed")
            .tx_gas_used();

        // The estimate covers the gross charge, so it strictly exceeds the net
        // charge because a refund was earned.
        assert!(estimate_gas >= gross_gas, "estimate must cover the gross charge");
        assert!(
            estimate_gas > charge_gas,
            "estimate_gas ({estimate_gas}) must exceed net charge ({charge_gas}): \
             refund must not reduce the gas limit"
        );

        // --- execute at gas_limit = charge_gas → must revert (OOG: refund was
        //     subtracted from pool but is not available during execution) ---
        let mut tx_low = base_tx();
        tx_low.gas_limit = charge_gas;
        tx_low.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed_low = eoa_signed(tx_low, &key);
        let mut evm_low = evm_with_accounts_and_storage(
            initial,
            sender,
            &[(target, sstore_clears.clone())],
            &storage,
        );
        let result_low =
            evm_low.transact_raw(into_base_tx(&signed_low)).expect("tx should not error");
        assert!(
            matches!(result_low.result, ExecutionResult::Revert { .. }),
            "execution at gas_limit = charge_gas must revert: call pool too small \
             because net charge subtracted the refund"
        );

        // --- execute at gas_limit = estimate_gas → must succeed ---
        let mut tx_ok = base_tx();
        tx_ok.gas_limit = estimate_gas;
        tx_ok.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed_ok = eoa_signed(tx_ok, &key);
        let mut evm_ok =
            evm_with_accounts_and_storage(initial, sender, &[(target, sstore_clears)], &storage);
        let result_ok = evm_ok.transact_raw(into_base_tx(&signed_ok)).expect("tx should not error");
        assert!(
            result_ok.result.is_success(),
            "execution at gas_limit = estimate_gas must succeed"
        );
    }

    #[test]
    fn simulate_estimate_covers_63_64_gas_retention_in_nested_calls() {
        // Proof that the estimate accounts for EIP-150's 63/64 gas forwarding
        // rule in nested calls. A forwarder contract calls a gas-sink contract
        // using `GAS` (all remaining gas); the sink does 100 cold SLOADs of
        // distinct slots (~210 000 gas). With a naive gas limit equal to the
        // metered charge, the 1/64 retained by the forwarder at each hop
        // leaves the sink short; the binary search finds the minimum feasible
        // pool and returns a strictly larger estimate. Assertions:
        //   - estimate_gas > charge_gas (search exceeded raw charge)
        //   - executing at gas_limit = charge_gas reverts (sink OOGs, forwarder
        //     reverts because it checks the CALL return value)
        //   - executing at gas_limit = estimate_gas succeeds
        //
        // Sink bytecode (0xe3): PUSH1 100 counter, loop: DUP1 (slot = counter),
        //   SLOAD, POP, PUSH1 1, SWAP1, SUB, DUP1, PUSH1 2 (JUMPDEST), JUMPI,
        //   POP, STOP.
        // Forwarder bytecode (0xe2): 5×PUSH1 0, PUSH20 sink, GAS, CALL, ISZERO,
        //   PUSH1 <revert_label>, JUMPI, STOP, JUMPDEST, PUSH1 0, PUSH1 0, REVERT.
        //   Reverts when the inner CALL fails, propagating sink OOG to the phase.
        let key = signing_key(0x7c);
        let sender = eoa_address(&key);
        let forwarder = address!("0x00000000000000000000000000000000000000e2");
        let sink = address!("0x00000000000000000000000000000000000000e3");

        // Sink: PUSH1 100, JUMPDEST@2, DUP1, SLOAD (cold per-slot), POP, PUSH1 1,
        //       SWAP1, SUB, DUP1, PUSH1 2, JUMPI, POP, STOP
        let sink_code = bytes!("60645b80545060019003806002575000");
        // Forwarder: PUSH1 0 ×5, PUSH20 sink (0xe3), GAS, CALL, ISZERO,
        //            PUSH1 0x26 (=38), JUMPI, STOP, JUMPDEST@38, PUSH1 0, PUSH1 0, REVERT
        // Offset check: 5×2=10, PUSH20=1+20=21 → ends @31, GAS@31, CALL@32,
        //               ISZERO@33, PUSH1 0x26 @34, JUMPI@36, STOP@37,
        //               JUMPDEST@38 ← matches 0x26 ✓
        let mut fwd_bytes = Vec::new();
        fwd_bytes.extend_from_slice(bytes!("6000600060006000600073").as_ref());
        fwd_bytes.extend_from_slice(sink.as_slice());
        fwd_bytes.extend_from_slice(bytes!("5af115602657005b60006000fd").as_ref());
        let fwd_code = Bytes::from(fwd_bytes);

        let initial = U256::from(10u64).pow(U256::from(18u64));

        // --- reference run at a generous limit for the metered charge ---
        let mut tx_ref = base_tx();
        tx_ref.calls = vec![vec![Call { to: forwarder, value: U256::ZERO, data: Bytes::new() }]];
        let signed_ref = eoa_signed(tx_ref, &key);
        let mut evm_ref = evm_with_accounts(
            initial,
            sender,
            &[(forwarder, fwd_code.clone()), (sink, sink_code.clone())],
        );
        let reference = metered_call(&mut evm_ref, &signed_ref, sender);
        assert!(reference.is_success(), "reference run should succeed");
        let charge_gas = reference.tx_gas_used();

        // --- estimate (binary search must go beyond ceiling_spent) ---
        let mut tx_sim = base_tx();
        tx_sim.calls = vec![vec![Call { to: forwarder, value: U256::ZERO, data: Bytes::new() }]];
        let signed_sim = eoa_signed(tx_sim, &key);
        let mut evm_sim = evm_with_accounts(
            initial,
            sender,
            &[(forwarder, fwd_code.clone()), (sink, sink_code.clone())],
        );
        evm_sim.ctx_mut().tx = into_base_tx(&signed_sim);
        evm_sim.ctx_mut().tx.base.caller = sender;
        let estimate_gas = TxBaseExecutor::simulate(&mut evm_sim)
            .expect("estimation should succeed")
            .tx_gas_used();

        // The search must find a strictly larger limit to cover the 63/64 loss.
        assert!(
            estimate_gas > charge_gas,
            "estimate_gas ({estimate_gas}) must exceed the metered charge ({charge_gas}): \
             the 63/64 retention requires a higher gas limit than the raw spend"
        );

        // --- execute at gas_limit = charge_gas → must revert (sink OOGs) ---
        let mut tx_low = base_tx();
        tx_low.gas_limit = charge_gas;
        tx_low.calls = vec![vec![Call { to: forwarder, value: U256::ZERO, data: Bytes::new() }]];
        let signed_low = eoa_signed(tx_low, &key);
        let mut evm_low = evm_with_accounts(
            initial,
            sender,
            &[(forwarder, fwd_code.clone()), (sink, sink_code.clone())],
        );
        let result_low =
            evm_low.transact_raw(into_base_tx(&signed_low)).expect("tx should not error");
        assert!(
            matches!(result_low.result, ExecutionResult::Revert { .. }),
            "execution at gas_limit = charge_gas must revert: sink OOGs under 63/64 forwarding"
        );

        // --- execute at gas_limit = estimate_gas → must succeed ---
        let mut tx_ok = base_tx();
        tx_ok.gas_limit = estimate_gas;
        tx_ok.calls = vec![vec![Call { to: forwarder, value: U256::ZERO, data: Bytes::new() }]];
        let signed_ok = eoa_signed(tx_ok, &key);
        let mut evm_ok =
            evm_with_accounts(initial, sender, &[(forwarder, fwd_code), (sink, sink_code)]);
        let result_ok = evm_ok.transact_raw(into_base_tx(&signed_ok)).expect("tx should not error");
        assert!(
            result_ok.result.is_success(),
            "execution at gas_limit = estimate_gas must succeed"
        );
    }

    #[test]
    fn simulate_supports_named_sender_path() {
        // The named-sender path is estimable: simulation prices the k1
        // authentication without verifying the signature.
        let key = signing_key(0x78);
        let sender = eoa_address(&key);

        let mut tx = base_tx();
        tx.sender = Some(sender);
        let signed = named_signed(tx, &key);

        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        evm.ctx_mut().tx = into_base_tx(&signed);
        evm.ctx_mut().tx.base.caller = sender;

        let result =
            TxBaseExecutor::simulate(&mut evm).expect("named-sender estimation should succeed");
        assert!(result.is_success(), "estimation should report success");
        assert!(result.tx_gas_used() > 0, "estimated gas should be positive");
    }

    /// In open payer mode the account recovered from `payer_auth` pays gas, so
    /// an unfunded sender's transaction executes against the payer's balance.
    #[test]
    fn open_payer_is_charged_instead_of_the_sender() {
        let key = signing_key(0x34);
        let sender = eoa_address(&key);
        let payer_key = signing_key(0x35);
        let payer = eoa_address(&payer_key);

        let tx = TxBase { payer: Some(TxBaseConstants::OPEN_PAYER), ..base_tx() };
        let sender_auth = eoa_sig(&key, tx.sender_signature_hash());
        let payer_auth = eoa_sig(&payer_key, tx.payer_signature_hash(sender));
        let signed = TxBaseSigned::new(tx, sender_auth, payer_auth);

        let initial = U256::from(10u64).pow(U256::from(18u64));
        let mut evm = evm_with(initial, payer);
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("open-payer tx executes");

        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
        assert!(outcome.state[&payer].info.balance < initial, "payer must be charged");
        assert!(outcome.state[&sender].info.balance.is_zero(), "sender must not be charged");
    }

    /// A k1 payer's signature bytes are covered by its authentication cost, so
    /// a sponsored transaction whose execution clears the EIP-7623 floor meters
    /// exactly the k1 authentication on top of the sender's gas, and gas-limit
    /// billing settles the declared limit plus that same authentication.
    #[test]
    fn sponsored_k1_payer_settles_at_the_k1_authentication_cost() {
        let key = signing_key(0x36);
        let sender = eoa_address(&key);
        let payer_key = signing_key(0x37);
        let payer = eoa_address(&payer_key);
        let loader = address!("0x00000000000000000000000000000000000000c9");

        let tx = TxBase {
            payer: Some(TxBaseConstants::OPEN_PAYER),
            calls: vec![vec![Call { to: loader, value: U256::ZERO, data: Bytes::new() }]],
            ..base_tx()
        };
        let sender_auth = eoa_sig(&key, tx.sender_signature_hash());
        let payer_auth = eoa_sig(&payer_key, tx.payer_signature_hash(sender));
        let signed = TxBaseSigned::new(tx, sender_auth, payer_auth);
        let intrinsic = IntrinsicGas::compute(&signed, sender);
        assert_eq!(
            intrinsic.payer_auth_cost,
            TxBaseGasSchedule::AUTH_EXEC_K1 + TxBaseGasSchedule::COLD_SLOAD
        );

        let initial = U256::from(10u64).pow(U256::from(18u64));
        let fresh = || evm_with_accounts(initial, payer, &[(loader, warmth_probe_loader_code())]);
        let outcome = fresh().transact_raw(into_base_tx(&signed)).expect("sponsored tx executes");
        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
        assert_eq!(outcome.result.tx_gas_used(), signed.tx().gas_limit + intrinsic.payer_auth_cost);

        // The probe's access is intrinsic (the first call); it runs its
        // padding, PUSH1 (3) and a cold SLOAD (2_100).
        let call_gas = WARMTH_PROBE_PAD_GAS + 3 + TxBaseGasSchedule::COLD_SLOAD;
        let sender_gas = intrinsic.sender_intrinsic() + call_gas;
        assert!(sender_gas > intrinsic.sender_floor(), "execution must clear the floor");
        let metered = metered_call(&mut fresh(), &signed, sender);
        assert!(metered.is_success(), "expected success, got {metered:?}");
        assert_eq!(metered.tx_gas_used(), sender_gas + intrinsic.payer_auth_cost);
    }

    /// The sender estimates an open payer transaction before any payer has
    /// signed: a `payer_auth` that does not recover still simulates, with the
    /// payer unknown rather than the sender.
    #[test]
    fn simulate_prices_an_open_payer_that_has_not_signed() {
        let key = signing_key(0x36);
        let sender = eoa_address(&key);
        let tx = TxBase { payer: Some(TxBaseConstants::OPEN_PAYER), ..base_tx() };
        let sender_auth = eoa_sig(&key, tx.sender_signature_hash());
        // `v = 0xff` is never a valid recovery byte.
        let signed = TxBaseSigned::new(tx, sender_auth, Bytes::from(vec![0xffu8; 65]));
        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        evm.ctx_mut().tx = into_base_tx(&signed);
        evm.ctx_mut().tx.base.caller = sender;
        if let Some(parts) = evm.ctx_mut().tx.base_tx.as_mut() {
            parts.mode = TxBaseExecutionMode::Simulate;
        }

        let result = TxBaseExecutor::simulate(&mut evm).expect("an unsigned open payer simulates");
        assert!(result.is_success(), "expected success, got {result:?}");
    }

    /// Before any payer has signed, the calls see a payer with no prior state.
    /// The published payer is never the sender and changes with the
    /// transaction and the block, so state placed at the payer one simulation
    /// saw is not seen by the next block's simulation of the same transaction.
    #[test]
    fn simulate_publishes_an_unsigned_open_payer_without_prior_state() {
        let key = signing_key(0x37);
        let sender = eoa_address(&key);
        let reader = address!("0x00000000000000000000000000000000000000e9");

        // Calls `getTransactionPayer()` and returns `(payer, BALANCE(payer))`.
        let selector = ITransactionContext::getTransactionPayerCall::SELECTOR;
        let mut code = vec![0x63];
        code.extend_from_slice(&selector);
        // PUSH1 0xe0 SHL PUSH1 0 MSTORE: the selector at memory[0..4].
        code.extend_from_slice(&[0x60, 0xe0, 0x1b, 0x60, 0x00, 0x52]);
        // CALL(gas, TxContext, 0, 0, 4, 0, 32).
        code.extend_from_slice(&[0x60, 0x20, 0x60, 0x00, 0x60, 0x04, 0x60, 0x00, 0x60, 0x00, 0x73]);
        code.extend_from_slice(TxContextStorage::ADDRESS.as_slice());
        code.extend_from_slice(&[0x5a, 0xf1]);
        // POP PUSH1 0 MLOAD BALANCE PUSH1 0x20 MSTORE PUSH1 0x40 PUSH1 0 RETURN.
        code.extend_from_slice(&[
            0x50, 0x60, 0x00, 0x51, 0x31, 0x60, 0x20, 0x52, 0x60, 0x40, 0x60, 0x00, 0xf3,
        ]);

        let unsigned_open_payer = |nonce_key: u64| {
            let tx = TxBase {
                payer: Some(TxBaseConstants::OPEN_PAYER),
                nonce_key: U256::from(nonce_key),
                calls: vec![vec![Call { to: reader, value: U256::ZERO, data: Bytes::new() }]],
                ..base_tx()
            };
            let sender_auth = eoa_sig(&key, tx.sender_signature_hash());
            // `v = 0xff` is never a valid recovery byte.
            TxBaseSigned::new(tx, sender_auth, Bytes::from(vec![0xffu8; 65]))
        };
        let read_payer = |evm: &mut BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap>,
                          signed: &TxBaseSigned,
                          block: u64| {
            evm.ctx_mut().block.number = U256::from(block);
            let result = metered_call(evm, signed, sender);
            assert!(result.is_success(), "expected success, got {result:?}");
            let output = result.output().expect("the reader returns data");
            assert_eq!(output.len(), 64);
            (
                Address::from_word(B256::from_slice(&output[..32])),
                U256::from_be_slice(&output[32..]),
            )
        };

        let initial = U256::from(10u64).pow(U256::from(18u64));
        let mut evm = evm_with_accounts(initial, sender, &[(reader, Bytes::from(code))]);
        let first = unsigned_open_payer(0);

        let (payer, balance) = read_payer(&mut evm, &first, 1);
        assert_ne!(payer, sender, "an unsigned open payer is never the sender");
        assert_ne!(payer, Address::ZERO);
        assert_eq!(balance, U256::ZERO);

        // State placed at the payer the previous block's simulation saw.
        evm.ctx_mut()
            .journal_mut()
            .db_mut()
            .insert_account_info(payer, AccountInfo { balance: U256::ONE, ..Default::default() });

        let (next_payer, next_balance) = read_payer(&mut evm, &first, 2);
        assert_ne!(next_payer, payer, "the payer changes with the block");
        assert_ne!(next_payer, sender);
        assert_eq!(next_balance, U256::ZERO, "the payer has no prior state");

        let (other_payer, other_balance) = read_payer(&mut evm, &unsigned_open_payer(1), 2);
        assert_ne!(other_payer, next_payer, "the payer changes with the transaction");
        assert_eq!(other_balance, U256::ZERO);
    }

    #[test]
    fn underfunded_payer_is_rejected() {
        let key = signing_key(0x33);
        let sender = eoa_address(&key);
        let signed = eoa_signed(base_tx(), &key);

        // Far below the worst-case charge (gas_limit · max_fee_per_gas).
        let mut evm = evm_with(U256::from(1_000u64), sender);
        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        assert!(
            matches!(
                err,
                EVMError::Transaction(BaseTransactionError::Base(
                    InvalidTransaction::LackOfFundForMaxFee { .. }
                ))
            ),
            "got {err:?}"
        );
        // An invalid-transaction error, so the builder skips the transaction
        // instead of aborting the payload.
        assert!(err.as_invalid_tx_err().is_some());
    }

    #[test]
    fn single_phase_call_executes_against_contract_code() {
        // Contract that simply STOPs: `0x00`.
        let target = address!("0x00000000000000000000000000000000000000c1");
        let key = signing_key(0x44);
        let sender = eoa_address(&key);

        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);

        let mut evm = evm_with_accounts(
            U256::from(10u64).pow(U256::from(18u64)),
            sender,
            &[(target, bytes!("00"))],
        );
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("call tx should execute");
        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
    }

    #[test]
    fn reverting_call_includes_tx_with_revert_status() {
        // Contract that REVERTs with empty data: PUSH1 0, PUSH1 0, REVERT.
        let target = address!("0x00000000000000000000000000000000000000c2");
        let key = signing_key(0x55);
        let sender = eoa_address(&key);

        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);

        let initial = U256::from(10u64).pow(U256::from(18u64));
        let mut evm = evm_with_accounts(initial, sender, &[(target, bytes!("60006000fd"))]);
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("tx should still be included");

        // The phase reverted, but the transaction is included: nonce consumed and
        // the payer charged.
        assert!(matches!(outcome.result, ExecutionResult::Revert { .. }));
        let sender_acc = outcome.state.get(&sender).expect("sender in state");
        assert_eq!(sender_acc.info.nonce, 1);
        assert!(sender_acc.info.balance < initial, "payer should still be charged");
    }

    /// Database error returned by [`StorageFailDb`] when a gated address is read.
    #[derive(Debug)]
    struct StorageUnavailable;

    impl core::fmt::Display for StorageUnavailable {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("storage temporarily unavailable")
        }
    }

    impl core::error::Error for StorageUnavailable {}

    impl DBErrorMarker for StorageUnavailable {}

    /// Wraps an [`InMemoryDB`] and fails every `storage` read for a single
    /// address, modelling a node-local backend failure (e.g. a missing trie
    /// node) encountered while an EVM call executes an `SLOAD`. All other reads
    /// delegate to the inner database.
    #[derive(Debug)]
    struct StorageFailDb {
        inner: InMemoryDB,
        fail_storage_at: Address,
    }

    impl Database for StorageFailDb {
        type Error = StorageUnavailable;

        fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
            Ok(self.inner.basic(address).expect("infallible"))
        }

        fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytecode, Self::Error> {
            Ok(self.inner.code_by_hash(code_hash).expect("infallible"))
        }

        fn storage(&mut self, address: Address, index: U256) -> Result<U256, Self::Error> {
            if address == self.fail_storage_at {
                return Err(StorageUnavailable);
            }
            Ok(self.inner.storage(address, index).expect("infallible"))
        }

        fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
            Ok(self.inner.block_hash(number).expect("infallible"))
        }
    }

    #[test]
    fn db_failure_during_call_propagates_as_error_not_revert() {
        // A node-local database failure raised *inside* a call's execution (here
        // an `SLOAD` the backend cannot serve) must abort the whole transaction
        // as a fatal `EVMError::Database`, never be folded into the deterministic
        // "phase reverted" path — otherwise a node that hits the failure would
        // include the tx as reverted while a healthy node would execute it,
        // forking consensus.
        let target = address!("0x00000000000000000000000000000000000000c7");
        let key = signing_key(0x77);
        let sender = eoa_address(&key);

        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);

        // Target code: PUSH1 0x00, SLOAD, STOP. The `SLOAD` forces a storage read
        // of `target`, which the wrapping database refuses to serve.
        let code = bytes!("60005400");
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            sender,
            AccountInfo { balance: U256::from(10u64).pow(U256::from(18u64)), ..Default::default() },
        );
        db.insert_account_info(
            target,
            AccountInfo {
                code_hash: keccak256(&code),
                code: Some(Bytecode::new_raw(code)),
                ..Default::default()
            },
        );
        let db = StorageFailDb { inner: db, fail_storage_at: target };

        let mut evm = Context::base()
            .with_db(db)
            .with_cfg(
                CfgEnv::new_with_spec(BaseSpecId::new(BaseUpgrade::Everest))
                    .with_chain_id(CHAIN_ID),
            )
            .with_block(BlockEnv {
                number: U256::from(1u64),
                timestamp: U256::from(NOW),
                basefee: BASE_FEE,
                beneficiary: BENEFICIARY,
                ..Default::default()
            })
            .build_with_inspector(NoOpInspector);

        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        assert!(
            matches!(err, EVMError::Database(_)),
            "DB failure during a call must surface as a fatal database error, got {err:?}",
        );
    }

    #[test]
    fn db_failure_during_pre_call_is_fatal_not_an_invalid_transaction() {
        // The pre-call pipeline reads the nonce manager through the journal
        // storage provider. A backend failure there must abort as a fatal error:
        // an invalid-transaction error would let a node with a transient storage
        // fault reject a valid block.
        const NONCE_MANAGER: Address = address!("0x813000000000000000000000000000000000aa01");
        let key = signing_key(0x78);
        let sender = eoa_address(&key);
        let mut tx = base_tx();
        tx.nonce_key = U256::from(7);
        let signed = eoa_signed(tx, &key);

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            sender,
            AccountInfo { balance: U256::from(10u64).pow(U256::from(18u64)), ..Default::default() },
        );
        let db = StorageFailDb { inner: db, fail_storage_at: NONCE_MANAGER };

        let mut evm = Context::base()
            .with_db(db)
            .with_cfg(
                CfgEnv::new_with_spec(BaseSpecId::new(BaseUpgrade::Everest))
                    .with_chain_id(CHAIN_ID),
            )
            .with_block(BlockEnv {
                number: U256::from(1u64),
                timestamp: U256::from(NOW),
                basefee: BASE_FEE,
                beneficiary: BENEFICIARY,
                ..Default::default()
            })
            .build_with_inspector(NoOpInspector);

        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        assert!(err.is_fatal(), "pre-call DB failure must be fatal, got {err:?}");
        assert!(!err.is_invalid_tx_err(), "pre-call DB failure is not an invalid tx: {err:?}");
    }

    #[test]
    fn call_warms_coinbase_per_eip3651() {
        // EIP-3651: a dispatched call must see the coinbase pre-warmed, exactly
        // as a call in a normal transaction does. `BALANCE(coinbase)` therefore
        // costs warm access (100) rather than cold (2600). We compare it against
        // an otherwise-identical `BALANCE` of an untouched address (cold) and
        // require the coinbase read to be strictly cheaper; without coinbase
        // warming both reads are cold and the gas is identical.
        fn balance_of(addr: Address) -> Bytes {
            // PUSH20 <addr>, BALANCE, STOP
            let mut code = Vec::with_capacity(23);
            code.push(0x73);
            code.extend_from_slice(addr.as_slice());
            code.push(0x31);
            code.push(0x00);
            Bytes::from(code)
        }

        let target = address!("0x00000000000000000000000000000000000000c8");
        let cold_account = address!("0x00000000000000000000000000000000000000dd");

        let run = |code: Bytes, signer: u8| -> u64 {
            let key = signing_key(signer);
            let sender = eoa_address(&key);
            let mut tx = base_tx();
            tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
            let signed = eoa_signed(tx, &key);
            let mut evm = evm_with_accounts(
                U256::from(10u64).pow(U256::from(18u64)),
                sender,
                &[(target, code)],
            );
            let result = metered_call(&mut evm, &signed, sender);
            assert!(result.is_success(), "expected success, got {result:?}");
            result.tx_gas_used()
        };

        // Both calls are byte-for-byte identical except the address read, so the
        // only gas difference is the cold-vs-warm access cost of that address.
        let warm_coinbase_gas = run(balance_of(BENEFICIARY), 0x78);
        let cold_account_gas = run(balance_of(cold_account), 0x79);

        assert!(
            warm_coinbase_gas < cold_account_gas,
            "BALANCE(coinbase) ({warm_coinbase_gas}) must be cheaper than a cold \
             BALANCE ({cold_account_gas}) because EIP-3651 pre-warms the coinbase",
        );
    }

    #[test]
    fn warmth_does_not_leak_across_transactions() {
        let key = signing_key(0x66);
        let sender = eoa_address(&key);

        let loader = address!("0x00000000000000000000000000000000000000c8");
        // JUMPDEST padding (see `warmth_probe_loader_code`) then PUSH1 0, SLOAD,
        // STOP: the padding keeps execution above the EIP-7623 floor so the
        // cold-vs-warm SLOAD delta below is not masked by the floor clamp.
        let loader_code = warmth_probe_loader_code();

        let mut evm = evm_with_accounts(
            U256::from(10u64).pow(U256::from(18u64)),
            sender,
            &[(loader, loader_code)],
        );

        let mut warm_tx = base_tx();
        warm_tx.calls = vec![vec![Call { to: loader, value: U256::ZERO, data: Bytes::new() }]];
        let warm_signed = eoa_signed(warm_tx, &key);
        let warm_outcome =
            evm.transact_raw(into_base_tx(&warm_signed)).expect("tx should be included");
        assert!(matches!(warm_outcome.result, ExecutionResult::Success { .. }));
        revm::DatabaseCommit::commit(evm.ctx_mut().journal_mut().db_mut(), warm_outcome.state);

        // Tx 1 already bumped the protocol nonce (0 -> 1) (committed above), so
        // tx 2 is a second-use transaction:
        // base AA_BASE_COST 12_000
        // payload EIP-2028 DA over account_changes, calls, metadata 220
        // nonce_key protocol nonce (key 0) 0
        // sender_auth ECRECOVER 3_000 + config SLOAD 2_100 5_100
        // first_call cold loader account (COLD_ACCOUNT_ACCESS_COST)
        // call JUMPDEST pad (WARMTH_PROBE_PAD_GAS) + PUSH1 (3) + COLD SLOAD (2_100) + STOP
        // total 19_423 + COLD_ACCOUNT_ACCESS_COST + WARMTH_PROBE_PAD_GAS
        let mut load_tx = base_tx();
        load_tx.nonce_sequence = 1;
        load_tx.calls = vec![vec![Call { to: loader, value: U256::ZERO, data: Bytes::new() }]];
        let load_signed = eoa_signed(load_tx, &key);
        let load_result = metered_call(&mut evm, &load_signed, sender);
        assert!(matches!(load_result, ExecutionResult::Success { .. }));

        assert_eq!(
            load_result.tx_gas_used(),
            19_423 + COLD_ACCOUNT_ACCESS_COST + WARMTH_PROBE_PAD_GAS,
            "loader SLOAD must be COLD (2_100); a warm read (100) would be 2_000 \
             less, meaning tx 1's warmth leaked across the transaction boundary",
        );
    }

    #[test]
    fn committed_phase_warms_later_phase() {
        // Intra-transaction warmth: a phase that SLOADs and COMMITS must leave
        // the slot warm for a later phase in the SAME tx, so the second SLOAD is
        // charged warm (100), not cold (2100).
        // This exercises `checkpoint_commit` merging a phase's warmth into the parent
        // journal, the flip side of the discard path, and reachable only WITHIN a tx before
        // `finalize`.
        let key = signing_key(0x66);
        let sender = eoa_address(&key);

        let loader = address!("0x00000000000000000000000000000000000000c8");
        // JUMPDEST padding (see `warmth_probe_loader_code`) then PUSH1 0, SLOAD,
        // STOP: the padding keeps each phase's execution above the EIP-7623 floor
        // so the intra-transaction cold-vs-warm SLOAD delta is not masked.
        let loader_code = warmth_probe_loader_code();

        let mut evm = evm_with_accounts(
            U256::from(10u64).pow(U256::from(18u64)),
            sender,
            &[(loader, loader_code)],
        );

        let mut tx = base_tx();
        tx.calls = vec![
            vec![Call { to: loader, value: U256::ZERO, data: Bytes::new() }],
            vec![Call { to: loader, value: U256::ZERO, data: Bytes::new() }],
        ];
        let signed = eoa_signed(tx, &key);
        let result = metered_call(&mut evm, &signed, sender);
        assert!(matches!(result, ExecutionResult::Success { .. }));

        // First-use, single-tx, two phases each calling `loader`:
        // base AA_BASE_COST 12_000
        // payload EIP-2028 DA over account_changes, calls, metadata 392
        // nonce_key protocol nonce (key 0), even on first use 0
        // sender_auth ECRECOVER 3_000 + config SLOAD 2_100 5_100
        // first_call cold loader account in phase 0 (COLD_ACCOUNT_ACCESS_COST)
        // access warm loader account in phase 1 (WARM_STORAGE_READ_COST)
        // call phase 0 JUMPDEST pad + PUSH1 (3) + COLD SLOAD (2_100) + STOP
        // call phase 1 JUMPDEST pad + PUSH1 (3) + WARM SLOAD (100) + STOP
        // total 19_698 + COLD_ACCOUNT_ACCESS_COST + WARM_STORAGE_READ_COST
        // + 2 * WARMTH_PROBE_PAD_GAS (the pad runs once per phase)
        assert_eq!(
            result.tx_gas_used(),
            19_698 + COLD_ACCOUNT_ACCESS_COST + WARM_STORAGE_READ_COST + 2 * WARMTH_PROBE_PAD_GAS,
            "phase 1's SLOAD must be WARM (100): committed phase 0 warmed \
             (loader, slot 0). A cold read (2_100) would be 2_000 more, meaning \
             the committed phase's warmth failed to carry across phases",
        );
    }

    #[test]
    fn validation_error_discards_warmth() {
        let key = signing_key(0x66);
        let sender = eoa_address(&key);

        let loader = address!("0x00000000000000000000000000000000000000c8");
        // JUMPDEST padding (see `warmth_probe_loader_code`) then PUSH1 0, SLOAD,
        // STOP: the padding keeps execution above the EIP-7623 floor so the
        // cold-vs-warm SLOAD delta below is not masked by the floor clamp.
        let loader_code = warmth_probe_loader_code();

        let mut evm = evm_with_accounts(
            U256::from(10u64).pow(U256::from(18u64)),
            sender,
            &[(loader, loader_code)],
        );

        let mut invalid_tx = base_tx();
        invalid_tx.nonce_sequence = 5;
        invalid_tx.calls =
            vec![vec![Call { to: loader, value: U256::ZERO, data: bytes!("60006000fd") }]];
        let invalid_signed = eoa_signed(invalid_tx, &key);
        let invalid_outcome = evm.transact_raw(into_base_tx(&invalid_signed)).unwrap_err();
        assert!(
            matches!(invalid_outcome, EVMError::Transaction(BaseTransactionError::TxBase(_))),
            "validation error should surface as a validation error, got {invalid_outcome:?}",
        );

        let mut load_tx = base_tx();
        load_tx.calls = vec![vec![Call { to: loader, value: U256::ZERO, data: Bytes::new() }]];
        let load_signed = eoa_signed(load_tx, &key);
        let load_result = metered_call(&mut evm, &load_signed, sender);
        assert!(matches!(load_result, ExecutionResult::Success { .. }));

        // `load_tx` is a self-paying EOA transaction with one phase calling
        // `loader` (PUSH1 0, SLOAD, STOP). Its gas splits into the Base transaction
        // sender-intrinsic charge (including the loader's cold access as the
        // first call) plus the dispatched call:
        // base AA_BASE_COST 12_000
        // payload EIP-2028 DA over account_changes, calls, metadata 220
        // nonce_key protocol nonce (key 0), even on first use 0
        // sender_auth ECRECOVER 3_000 + config SLOAD 2_100 5_100
        // first_call cold loader account (COLD_ACCOUNT_ACCESS_COST)
        // call JUMPDEST pad (WARMTH_PROBE_PAD_GAS) + PUSH1 (3) + COLD SLOAD (2_100) + STOP
        // total 19_423 + COLD_ACCOUNT_ACCESS_COST + WARMTH_PROBE_PAD_GAS
        assert_eq!(
            load_result.tx_gas_used(),
            19_423 + COLD_ACCOUNT_ACCESS_COST + WARMTH_PROBE_PAD_GAS,
            "loader SLOAD must be COLD (2_100); a warm read (100) would be 2_000 \
             less, meaning the discarded invalid tx leaked warmth",
        );
    }

    #[test]
    fn later_phase_skipped_after_earlier_phase_reverts() {
        // Phase 0 reverts; phase 1 must not run. Phase 1 targets a contract that
        // would SSTORE a marker — its absence proves the phase was skipped.
        let reverter = address!("0x00000000000000000000000000000000000000c3");
        let storer = address!("0x00000000000000000000000000000000000000c4");
        let key = signing_key(0x66);
        let sender = eoa_address(&key);

        let mut tx = base_tx();
        tx.calls = vec![
            vec![Call { to: reverter, value: U256::ZERO, data: Bytes::new() }],
            vec![Call { to: storer, value: U256::ZERO, data: Bytes::new() }],
        ];
        let signed = eoa_signed(tx, &key);

        let mut evm = evm_with_accounts(
            U256::from(10u64).pow(U256::from(18u64)),
            sender,
            &[
                (reverter, bytes!("60006000fd")),
                // PUSH1 1, PUSH1 0, SSTORE, STOP
                (storer, bytes!("600160005500")),
            ],
        );
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("tx should be included");
        assert!(matches!(outcome.result, ExecutionResult::Revert { .. }));
        // The storer's slot 0 must be unset because phase 1 was skipped.
        let storer_acc = outcome.state.get(&storer);
        let slot0 = storer_acc.and_then(|a| a.storage.get(&U256::ZERO)).map(|s| s.present_value);
        assert!(slot0.is_none() || slot0 == Some(U256::ZERO), "phase 1 should have been skipped");
    }

    /// Signs `tx` for a named sender as `K1_AUTHENTICATOR || sig`.
    fn named_signed(tx: TxBase, signer: &SigningKey) -> TxBaseSigned {
        let hash = tx.sender_signature_hash();
        let mut auth = Vec::with_capacity(85);
        auth.extend_from_slice(TxBaseConstants::K1_AUTHENTICATOR.as_slice());
        auth.extend_from_slice(&eoa_sig(signer, hash));
        TxBaseSigned::new(tx, Bytes::from(auth), Bytes::new())
    }

    /// A named sender must sign with its own key.
    #[test]
    fn named_sender_must_sign_with_its_own_key() {
        let account = address!("0x00000000000000000000000000000000000000ca");
        let target = address!("0x00000000000000000000000000000000000000cb");
        let signer = signing_key(0x99);

        let mut tx = base_tx();
        tx.sender = Some(account);
        tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed = named_signed(tx, &signer);

        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), account);

        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        let EVMError::Transaction(BaseTransactionError::TxBase(reason)) = err else {
            panic!("expected an Base validity rejection, got {err:?}");
        };
        assert!(reason.contains("does not recover to the named account"), "got {reason:?}");
    }

    /// An authenticator other than `K1_AUTHENTICATOR` is rejected as
    /// unsupported, in both execution and simulation.
    #[test]
    fn non_k1_authenticator_is_rejected() {
        let account = address!("0x00000000000000000000000000000000000000ce");
        let mut tx = base_tx();
        tx.sender = Some(account);
        let mut auth = Address::repeat_byte(0x05).to_vec();
        auth.extend_from_slice(&[0u8; 128]);
        let signed = TxBaseSigned::new(tx, Bytes::from(auth), Bytes::new());
        let reason = "unsupported authenticator";

        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), account);
        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        let EVMError::Transaction(BaseTransactionError::TxBase(got)) = err else {
            panic!("expected an Base validity rejection, got {err:?}");
        };
        assert!(got.contains(reason), "got {got:?}, expected {reason:?}");

        let mut sim = into_base_tx(&signed);
        sim.base.caller = account;
        if let Some(parts) = sim.base_tx.as_mut() {
            parts.mode = TxBaseExecutionMode::Simulate;
        }
        evm.ctx_mut().tx = sim;
        let err = TxBaseExecutor::simulate(&mut evm).unwrap_err();
        assert!(err.to_string().contains(reason), "got {err}, expected {reason:?}");
    }

    /// Base transactions exist only from Everest: a block before it cannot include or
    /// simulate one, whatever path delivered the transaction.
    #[test]
    fn base_tx_is_rejected_before_everest() {
        let key = signing_key(0x9c);
        let sender = eoa_address(&key);
        let signed = eoa_signed(base_tx(), &key);
        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        evm.ctx_mut().cfg.spec = BaseSpecId::new(BaseUpgrade::Denim);

        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        assert!(err.to_string().contains("not active before Everest"), "got {err}");

        let mut sim = into_base_tx(&signed);
        sim.base.caller = sender;
        if let Some(parts) = sim.base_tx.as_mut() {
            parts.mode = TxBaseExecutionMode::Simulate;
        }
        evm.ctx_mut().tx = sim;
        let err = TxBaseExecutor::simulate(&mut evm).unwrap_err();
        assert!(err.to_string().contains("not active before Everest"), "got {err}");
    }

    /// EIP-7825 bounds the gas a Base transaction can consume.
    #[test]
    fn gas_above_the_per_transaction_cap_is_rejected() {
        let key = signing_key(0x9d);
        let sender = eoa_address(&key);
        let mut evm = evm_with(U256::MAX >> 1, sender);
        let cap = evm.ctx().cfg.tx_gas_limit_cap();
        let signed = eoa_signed(TxBase { gas_limit: cap + 1, ..base_tx() }, &key);

        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        assert!(err.to_string().contains("EIP-7825"), "got {err}");
    }

    /// Simulation never runs with more gas than a real transaction could carry:
    /// `gas_limit` plus the payer authentication ceiling stays within the
    /// EIP-7825 cap, so a sponsored estimate is always includable.
    #[test]
    fn simulation_gas_is_bounded_by_the_per_transaction_cap() {
        let key = signing_key(0x9f);
        let sender = eoa_address(&key);
        let payer = address!("0x00000000000000000000000000000000000000b7");
        // `JUMPDEST PUSH1 0 JUMP`: loops until it runs out of gas, so the
        // simulation consumes its whole gas ceiling.
        let looper = address!("0x00000000000000000000000000000000000000b8");
        let mut evm = evm_with_accounts(U256::MAX >> 1, sender, &[(looper, bytes!("5b600056"))]);
        let cap = evm.ctx().cfg.tx_gas_limit_cap();
        let tx = TxBase {
            gas_limit: cap,
            payer: Some(payer),
            calls: vec![vec![Call { to: looper, value: U256::ZERO, data: Bytes::new() }]],
            ..base_tx()
        };
        let mut payer_auth = TxBaseConstants::K1_AUTHENTICATOR.to_vec();
        payer_auth.extend_from_slice(&[0xab; 65]);
        let signed = TxBaseSigned::new(tx, eoa_sig(&key, B256::ZERO), Bytes::from(payer_auth));
        let payer_auth_cost = IntrinsicGas::payer_auth_cost_of(&signed);
        assert!(payer_auth_cost > 0);

        let mut sim = into_base_tx(&signed);
        sim.base.caller = sender;
        if let Some(parts) = sim.base_tx.as_mut() {
            parts.mode = TxBaseExecutionMode::Simulate;
        }
        evm.ctx_mut().tx = sim;
        let result = TxBaseExecutor::simulate(&mut evm).expect("simulation runs");
        assert!(!result.is_success(), "the loop exhausts the simulated gas");
        // The reported gas includes the payer authentication metered on top of
        // the simulated `gas_limit`.
        assert!(
            result.tx_gas_used() <= cap,
            "simulated gas {} (with payer authentication {payer_auth_cost}) exceeds the cap {cap}",
            result.tx_gas_used()
        );
    }

    /// A nonce-free transaction must carry `nonce_sequence == 0` at inclusion,
    /// not only at pool admission.
    #[test]
    fn nonce_free_with_nonzero_sequence_is_rejected_at_inclusion() {
        let key = signing_key(0x9e);
        let sender = eoa_address(&key);
        let tx = TxBase {
            nonce_key: TxBaseConstants::NONCE_KEY_MAX,
            nonce_sequence: 1,
            valid_before: NOW * 1_000 + 20_000,
            ..base_tx()
        };
        let signed = eoa_signed(tx, &key);
        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);

        let err = evm.transact_raw(into_base_tx(&signed)).unwrap_err();
        assert!(err.to_string().contains("nonce-free transaction has nonce sequence"), "got {err}");
    }

    #[test]
    fn execution_window_normalizes_seconds_denominated_valid_before() {
        // The block timestamp is `NOW` seconds, so the consensus inclusion window
        // compares against `now_ms = NOW * 1000`. A `valid_before` supplied in
        // *seconds* must be normalized to milliseconds first: `NOW + 1` seconds
        // normalizes to `(NOW + 1) * 1000` ms, one second in the future, so the
        // transaction is includable. Without normalization the raw `NOW + 1`
        // would compare as far below `now_ms` and be wrongly rejected as expired.
        let key = signing_key(0x7a);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000d2");
        let initial = U256::from(10u64).pow(U256::from(18u64));

        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        tx.valid_before = NOW + 1;
        let signed = eoa_signed(tx, &key);
        let mut evm = evm_with_accounts(initial, sender, &[(target, bytes!("00"))]);
        let outcome = evm
            .transact_raw(into_base_tx(&signed))
            .expect("a seconds valid_before in the future must be admitted");
        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);

        // A seconds `valid_before` one second in the past normalizes to
        // `(NOW - 1) * 1000` ms and is strictly past `now_ms`, so the inclusion
        // window rejects it.
        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        tx.valid_before = NOW - 1;
        let signed = eoa_signed(tx, &key);
        let mut evm = evm_with_accounts(initial, sender, &[(target, bytes!("00"))]);
        let err = evm
            .transact_raw(into_base_tx(&signed))
            .expect_err("a seconds valid_before in the past must be rejected");
        let EVMError::Transaction(BaseTransactionError::TxBase(got)) = err else {
            panic!("expected an Base validity rejection, got {err:?}");
        };
        assert!(got.contains("validity window has expired"), "unexpected reason: {got}");
    }

    #[test]
    fn execution_window_and_replay_ring_use_the_base_time_millisecond_clock() {
        // The block is `BLOCK_SECONDS` plus the 200 ms `BaseTime` part, so both
        // bounds and the nonce-free replay ring compare against `now_ms`, not
        // the whole second.
        const BLOCK_SECONDS: u64 = 1_700_000_000;
        const MILLIS_PART: u64 = 200;
        let now_ms = BLOCK_SECONDS * 1_000 + MILLIS_PART;
        let key = signing_key(0x7b);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000d3");
        let initial = U256::from(10u64).pow(U256::from(18u64));

        let transact = |nonce_free: bool, valid_after: u64, valid_before: u64| {
            let mut tx = base_tx();
            tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
            if nonce_free {
                tx.nonce_key = TxBaseConstants::NONCE_KEY_MAX;
            }
            tx.valid_after = valid_after;
            tx.valid_before = valid_before;
            let signed = eoa_signed(tx, &key);
            let mut evm = evm_with_accounts_and_storage(
                initial,
                sender,
                &[(target, bytes!("00"))],
                &[(
                    Predeploys::BASE_TIME,
                    BaseTime::TIMESTAMP_MILLIS_PART_SLOT,
                    U256::from(MILLIS_PART),
                )],
            );
            evm.ctx_mut().block.timestamp = U256::from(BLOCK_SECONDS);
            evm.transact_raw(into_base_tx(&signed)).map(|outcome| outcome.result.is_success())
        };
        let rejection = |result: Result<bool, _>| match result {
            Err(EVMError::Transaction(BaseTransactionError::TxBase(reason))) => reason,
            other => panic!("expected an Base rejection, got {other:?}"),
        };

        for nonce_free in [false, true] {
            let valid_before = now_ms + 20_000;
            assert_eq!(transact(nonce_free, now_ms, valid_before), Ok(true));
            assert!(
                rejection(transact(nonce_free, now_ms + 1, valid_before)).contains("not yet valid")
            );
            assert!(
                rejection(transact(nonce_free, 0, now_ms - 1))
                    .contains("validity window has expired")
            );
        }
        assert_eq!(transact(false, 0, now_ms), Ok(true));
        assert_eq!(
            rejection(transact(true, 0, now_ms)),
            "transaction validity window has expired",
            "a nonce-free `valid_before` must be strictly after `now_ms`"
        );
    }

    #[test]
    fn capped_refund_uses_signed_transaction_level_accounting() {
        // Two calls touch the same slot: call A clears it (+4800 clear refund),
        // call B re-dirties it back to the original (−4800 for un-clearing,
        // +2900 for the reset-to-original = −1900 net). Transaction-level
        // accounting sums the per-call refunds *signed*: 4800 + (−1900) = 2900,
        // so the clear refund is cancelled down to the reset refund. A per-call
        // floor-at-zero would instead keep 4800 + max(0, −1900) = 4800 and
        // over-refund the payer.
        let signed_sum = 4800_i64 + (-1900_i64);
        assert_eq!(signed_sum, 2900);

        // Large `gross_used` so the EIP-3529 cap does not bind.
        assert_eq!(TxBaseExecutor::capped_refund(signed_sum, 1_000_000), 2900);
        assert_eq!(
            TxBaseExecutor::capped_refund(4800, 1_000_000),
            4800,
            "a per-call floor would have yielded this larger, incorrect refund",
        );

        // A net-negative counter grants no refund (never adds to gas owed).
        assert_eq!(TxBaseExecutor::capped_refund(-1900, 1_000_000), 0);

        // EIP-3529's `gross_used / 5` ceiling still binds the clamped refund.
        assert_eq!(TxBaseExecutor::capped_refund(10_000, 20_000), 4_000);
    }

    /// Runs a two-call Base transaction over a contract that stores
    /// `calldata[0..32]` into slot 0 (pre-seeded to `1`). Call 1 always clears
    /// the slot (`store 0`); call 2 stores `second_store`. Returns the
    /// transaction's reported `gas_used` plus the slot's final value. The two
    /// calls always carry 32-byte calldata so intrinsic gas and call gas are
    /// identical regardless of the stored value — only the SSTORE *refund*
    /// differs between a restore (`1`) and a no-op re-clear (`0`).
    fn run_cross_call_refund_tx(key_byte: u8, second_store: u8) -> (u64, Option<U256>) {
        // PUSH1 0x00  CALLDATALOAD  PUSH1 0x00  SSTORE  STOP
        let store_calldata = bytes!("60003560005500");
        let target = address!("0x00000000000000000000000000000000000000d1");
        let key = signing_key(key_byte);
        let sender = eoa_address(&key);

        let clear_data = vec![0u8; 32]; // store 0 -> clears slot 0
        let mut second_data = vec![0u8; 32];
        second_data[31] = second_store; // store `second_store`

        let mut tx = base_tx();
        tx.calls = vec![vec![
            Call { to: target, value: U256::ZERO, data: Bytes::from(clear_data) },
            Call { to: target, value: U256::ZERO, data: Bytes::from(second_data) },
        ]];
        let signed = eoa_signed(tx, &key);

        // Pre-seed slot 0 to a non-zero value so its transaction-start original
        // value is non-zero (a prerequisite for the clear/un-clear refund).
        let initial = U256::from(10u64).pow(U256::from(18u64));
        let mut db = InMemoryDB::default();
        db.insert_account_info(sender, AccountInfo { balance: initial, ..Default::default() });
        db.insert_account_info(
            target,
            AccountInfo {
                code_hash: keccak256(&store_calldata),
                code: Some(Bytecode::new_raw(store_calldata)),
                ..Default::default()
            },
        );
        db.insert_account_storage(target, U256::ZERO, U256::from(1u64)).expect("seed slot 0");
        let mut evm = Context::base()
            .with_db(db)
            .with_cfg(
                CfgEnv::new_with_spec(BaseSpecId::new(BaseUpgrade::Everest))
                    .with_chain_id(CHAIN_ID),
            )
            .with_block(BlockEnv {
                number: U256::from(1u64),
                timestamp: U256::from(NOW),
                basefee: BASE_FEE,
                beneficiary: BENEFICIARY,
                ..Default::default()
            })
            .build_with_inspector(NoOpInspector);

        let outcome =
            evm.transact_raw(into_base_tx(&signed)).expect("cross-call refund tx should execute");
        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
        let slot0 = outcome
            .state
            .get(&target)
            .and_then(|a| a.storage.get(&U256::ZERO))
            .map(|s| s.present_value);
        (outcome.result.gas().tx_gas_used(), slot0)
    }

    /// Under gas-limit billing refunds no longer lower the bill: two transactions
    /// that differ only in their net SSTORE refund settle the same declared limit,
    /// while their storage effects stay distinct. How per-call refund deltas sum
    /// at the transaction level is pinned by
    /// `capped_refund_uses_signed_transaction_level_accounting`.
    #[test]
    fn cross_call_refunds_do_not_change_the_bill() {
        // Both transactions: call 1 clears slot 0 (+4800 clear refund). Call 2
        // either restores the original value (cancelling the clear refund) or
        // re-clears it (keeping the refund).
        let (restore_gas, restore_slot) = run_cross_call_refund_tx(0x99, 1);
        let (reclear_gas, reclear_slot) = run_cross_call_refund_tx(0x9a, 0);

        assert_eq!(restore_slot, Some(U256::from(1u64)), "restore should leave the original value");
        assert_eq!(reclear_slot, Some(U256::ZERO), "re-clear should leave the slot cleared");

        assert_eq!(restore_gas, base_tx().gas_limit, "the bill must be the declared limit");
        assert_eq!(reclear_gas, restore_gas, "a larger refund must not lower the bill");
    }

    /// Contract that burns `WARMTH_PROBE_PAD_GAS` in `JUMPDEST`s and stops, so a
    /// transaction calling it bills above the EIP-7623 calldata floor and
    /// smaller execution-gas differences stay observable.
    const FLOOR_BURNER: Address = address!("0x00000000000000000000000000000000000000e5");

    fn floor_burner_code() -> Bytes {
        let mut code = vec![0x5bu8; WARMTH_PROBE_PAD_GAS as usize];
        code.push(0x00);
        Bytes::from(code)
    }

    /// Signs a single-phase transaction calling the floor burner and then each
    /// of `targets` with no value.
    fn signed_root_calls(key: &SigningKey, targets: &[Address]) -> TxBaseSigned {
        let mut tx = base_tx();
        tx.calls = vec![
            core::iter::once(FLOOR_BURNER)
                .chain(targets.iter().copied())
                .map(|to| Call { to, value: U256::ZERO, data: Bytes::new() })
                .collect(),
        ];
        eoa_signed(tx, key)
    }

    /// Runs `signed` on the `eth_call` path with `coinbase` as the block
    /// beneficiary (warm per EIP-3651) and returns its metered gas (see
    /// [`metered_call`]). Comparing one signed transaction
    /// under two coinbases isolates the access cost of a target from the
    /// signature bytes' share of the payload cost.
    fn metered_gas_with_coinbase(
        signed: &TxBaseSigned,
        sender: Address,
        accounts: &[(Address, Bytes)],
        coinbase: Address,
    ) -> u64 {
        let mut contracts = vec![(FLOOR_BURNER, floor_burner_code())];
        contracts.extend_from_slice(accounts);
        let mut evm =
            evm_with_accounts(U256::from(10u64).pow(U256::from(18u64)), sender, &contracts);
        evm.ctx_mut().block.beneficiary = coinbase;
        let result = metered_call(&mut evm, signed, sender);
        assert!(result.is_success(), "expected success, got {result:?}");
        result.tx_gas_used()
    }

    /// Call-pool gas the floor burner spends ahead of the targets: its
    /// `JUMPDEST` padding. As the first call, its access is intrinsic.
    const FLOOR_BURNER_CALL_GAS: u64 = WARMTH_PROBE_PAD_GAS;

    /// Gas `signed` draws from the call pool when executed with `coinbase` as
    /// the block beneficiary: its metered gas minus its sender intrinsic gas.
    fn call_pool_gas_with_coinbase(
        signed: &TxBaseSigned,
        sender: Address,
        accounts: &[(Address, Bytes)],
        coinbase: Address,
    ) -> u64 {
        let intrinsic = IntrinsicGas::compute(signed, sender);
        let metered = metered_gas_with_coinbase(signed, sender, accounts, coinbase);
        assert!(metered > intrinsic.sender_floor(), "metered gas must clear the calldata floor");
        metered - intrinsic.sender_intrinsic()
    }

    #[test]
    fn root_call_to_cold_target_charges_cold_account_access() {
        let key = signing_key(0xe1);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000cc");
        let signed = signed_root_calls(&key, &[target]);

        assert_eq!(
            call_pool_gas_with_coinbase(&signed, sender, &[], BENEFICIARY),
            FLOOR_BURNER_CALL_GAS + COLD_ACCOUNT_ACCESS_COST
        );
    }

    /// A root call to a warm target pays the warm access cost, as a `CALL` does.
    #[test]
    fn root_call_to_warm_target_charges_warm_account_access() {
        let key = signing_key(0xe5);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000cc");
        let signed = signed_root_calls(&key, &[target]);

        assert_eq!(
            call_pool_gas_with_coinbase(&signed, sender, &[], target),
            FLOOR_BURNER_CALL_GAS + WARM_STORAGE_READ_COST
        );
    }

    /// A repeated target pays the cold access once and the warm access after.
    #[test]
    fn repeated_root_call_target_pays_cold_then_warm_access() {
        let key = signing_key(0xe2);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000cc");
        let signed = signed_root_calls(&key, &[target, target]);

        assert_eq!(
            call_pool_gas_with_coinbase(&signed, sender, &[], BENEFICIARY),
            FLOOR_BURNER_CALL_GAS + COLD_ACCOUNT_ACCESS_COST + WARM_STORAGE_READ_COST
        );
    }

    /// A root call into an EIP-7702 delegated account also pays the access of
    /// the delegation target, cold or warm, as a `CALL` does.
    #[test]
    fn root_call_to_delegated_account_charges_delegate_access() {
        let key = signing_key(0xe3);
        let sender = eoa_address(&key);
        let delegated = address!("0x00000000000000000000000000000000000000cc");
        let delegate = address!("0x00000000000000000000000000000000000000cd");
        let accounts = [(delegated, Bytecode::new_eip7702(delegate).original_bytes())];
        let signed = signed_root_calls(&key, &[delegated]);

        let call_gas = |coinbase| call_pool_gas_with_coinbase(&signed, sender, &accounts, coinbase);
        let one_cold = FLOOR_BURNER_CALL_GAS + COLD_ACCOUNT_ACCESS_COST + WARM_STORAGE_READ_COST;
        assert_eq!(call_gas(BENEFICIARY), FLOOR_BURNER_CALL_GAS + 2 * COLD_ACCOUNT_ACCESS_COST);
        assert_eq!(call_gas(delegate), one_cold);
        assert_eq!(call_gas(delegated), one_cold);
    }

    /// Once a delegated account and its delegation target are both warm, a
    /// root call to it pays the warm access cost for each.
    #[test]
    fn root_call_to_warm_delegated_account_charges_two_warm_accesses() {
        let key = signing_key(0xe6);
        let sender = eoa_address(&key);
        let delegated = address!("0x00000000000000000000000000000000000000cc");
        let delegate = address!("0x00000000000000000000000000000000000000cd");
        let accounts = [(delegated, Bytecode::new_eip7702(delegate).original_bytes())];
        let signed = signed_root_calls(&key, &[delegated, delegated]);

        assert_eq!(
            call_pool_gas_with_coinbase(&signed, sender, &accounts, BENEFICIARY),
            FLOOR_BURNER_CALL_GAS + 2 * COLD_ACCOUNT_ACCESS_COST + 2 * WARM_STORAGE_READ_COST
        );
    }

    /// The estimate includes the root call access charge, so it equals the
    /// execution charge for a call to a cold or a warm target.
    #[test]
    fn simulate_estimate_includes_root_call_access() {
        let key = signing_key(0xe4);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000cc");
        let signed = signed_root_calls(&key, &[target]);

        let estimate = |coinbase: Address| {
            let mut evm = evm_with_accounts(
                U256::from(10u64).pow(U256::from(18u64)),
                sender,
                &[(FLOOR_BURNER, floor_burner_code())],
            );
            evm.ctx_mut().block.beneficiary = coinbase;
            evm.ctx_mut().tx = into_base_tx(&signed);
            evm.ctx_mut().tx.base.caller = sender;
            let result = TxBaseExecutor::simulate(&mut evm).expect("estimation succeeds");
            assert!(result.is_success(), "expected success, got {result:?}");
            result.tx_gas_used()
        };

        let cold_estimate = estimate(BENEFICIARY);
        let warm_estimate = estimate(target);
        assert_eq!(
            cold_estimate - warm_estimate,
            COLD_ACCOUNT_ACCESS_COST - WARM_STORAGE_READ_COST
        );
        assert_eq!(cold_estimate, metered_gas_with_coinbase(&signed, sender, &[], BENEFICIARY));
        assert_eq!(warm_estimate, metered_gas_with_coinbase(&signed, sender, &[], target));
    }

    /// Executes and estimates a single-call transaction into a contract running
    /// `code`, returning `(executed gas used, estimated gas, gas limit)`.
    fn single_call_gas(signer: u8, code: Bytes) -> (u64, u64, u64) {
        let key = signing_key(signer);
        let sender = eoa_address(&key);
        let target = address!("0x00000000000000000000000000000000000000f1");
        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: target, value: U256::ZERO, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);
        let fresh = || {
            evm_with_accounts(
                U256::from(10u64).pow(U256::from(18u64)),
                sender,
                &[(target, code.clone())],
            )
        };

        let outcome = fresh().transact_raw(into_base_tx(&signed)).expect("tx is included");
        assert!(!outcome.result.is_success(), "expected a failed phase");

        let mut evm = fresh();
        evm.ctx_mut().tx = into_base_tx(&signed);
        evm.ctx_mut().tx.base.caller = sender;
        let estimate = TxBaseExecutor::simulate(&mut evm).expect("estimation runs");
        assert!(!estimate.is_success(), "expected a failed estimate");

        (outcome.result.tx_gas_used(), estimate.tx_gas_used(), signed.tx().gas_limit)
    }

    /// A root call that halts on `INVALID` consumes the whole call pool it was
    /// given, in execution and in the estimate.
    #[test]
    fn halting_root_call_consumes_its_whole_gas_allotment() {
        let (gas_used, estimate, gas_limit) = single_call_gas(0xd1, bytes!("fe"));
        assert_eq!(gas_used, gas_limit);
        assert_eq!(estimate, gas_limit);
    }

    /// A root call that reverts keeps its unused gas in the estimate, while
    /// gas-limit billing settles the declared limit.
    #[test]
    fn reverting_root_call_keeps_its_unused_gas() {
        let (gas_used, estimate, gas_limit) = single_call_gas(0xd2, bytes!("60006000fd"));
        assert!(estimate < gas_limit, "revert must not burn the pool: {estimate}");
        assert_eq!(gas_used, gas_limit);
    }

    /// A halt in a later phase burns the rest of the pool and skips every
    /// later phase, while an earlier committed phase keeps its writes.
    #[test]
    fn halting_root_call_keeps_earlier_phases_and_skips_later_ones() {
        let key = signing_key(0xd3);
        let sender = eoa_address(&key);
        let first = address!("0x00000000000000000000000000000000000000f2");
        let halter = address!("0x00000000000000000000000000000000000000f3");
        let last = address!("0x00000000000000000000000000000000000000f4");
        let call = |to| vec![Call { to, value: U256::ZERO, data: Bytes::new() }];
        let mut tx = base_tx();
        tx.calls = vec![call(first), call(halter), call(last)];
        let signed = eoa_signed(tx, &key);

        // PUSH1 1, PUSH1 0, SSTORE, STOP
        let storer = bytes!("600160005500");
        let mut evm = evm_with_accounts(
            U256::from(10u64).pow(U256::from(18u64)),
            sender,
            &[(first, storer.clone()), (halter, bytes!("fe")), (last, storer)],
        );
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("tx is included");

        assert!(matches!(outcome.result, ExecutionResult::Revert { .. }));
        assert_eq!(outcome.result.tx_gas_used(), signed.tx().gas_limit);
        assert_eq!(TxBaseCommittedPhases::take(), 1);
        let slot0 = |address: Address| {
            outcome
                .state
                .get(&address)
                .and_then(|account| account.storage.get(&U256::ZERO))
                .map(|slot| slot.present_value)
        };
        assert_eq!(slot0(first), Some(U256::from(1u64)), "committed phase keeps its write");
        assert!(slot0(last).is_none_or(|value| value.is_zero()), "later phase is skipped");
    }

    /// A root call starts with empty memory even after an earlier root call in
    /// the same phase expanded it, and pays memory expansion from zero.
    #[test]
    fn root_call_starts_with_empty_memory() {
        let key = signing_key(0xd4);
        let sender = eoa_address(&key);
        let writer = address!("0x00000000000000000000000000000000000000f5");
        let reader = address!("0x00000000000000000000000000000000000000f6");
        // MSTORE 0xff..ff at 0x00 and 0x60 (memory size 0x80), then RETURN(0, 0).
        let writer_code = bytes!(
            "7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff5f527fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff60605260005ff3"
        );
        // slot 0 = MSIZE; slot 1 = MLOAD(0); slot 2 = gas spent across
        // `PUSH0 MLOAD GAS`, read with two `GAS` opcodes.
        // MSIZE PUSH0 SSTORE GAS PUSH0 MLOAD GAS SWAP1 PUSH1 1 SSTORE SWAP1 SUB PUSH1 2 SSTORE STOP
        let reader_code = bytes!("595f555a5f515a90600155900360025500");
        // PUSH0 (2) + MLOAD (3) + one word of memory expansion (3) + GAS (2).
        const PUSH0_MLOAD_GAS_FROM_EMPTY_MEMORY: u64 = 2 + 3 + 3 + 2;

        let mut tx = base_tx();
        tx.calls = vec![vec![
            Call { to: writer, value: U256::ZERO, data: Bytes::new() },
            Call { to: reader, value: U256::ZERO, data: Bytes::new() },
        ]];
        let signed = eoa_signed(tx, &key);
        let mut evm = evm_with_accounts(
            U256::from(10u64).pow(U256::from(18u64)),
            sender,
            &[(writer, writer_code), (reader, reader_code)],
        );
        let outcome = evm.transact_raw(into_base_tx(&signed)).expect("tx is included");
        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);

        let slot = |index: u64| {
            outcome.state[&reader].storage.get(&U256::from(index)).map(|slot| slot.present_value)
        };
        assert_eq!(slot(0), Some(U256::ZERO), "MSIZE at entry");
        assert_eq!(slot(1), Some(U256::ZERO), "MLOAD(0) at entry");
        assert_eq!(slot(2), Some(U256::from(PUSH0_MLOAD_GAS_FROM_EMPTY_MEMORY)));
    }

    /// Estimation rejects a gas limit below intrinsic gas before it installs
    /// the delegation: a second delegation entry is never reached.
    #[test]
    fn simulate_checks_intrinsic_gas_before_installing_the_delegation() {
        let key = signing_key(0xc9);
        let sender = eoa_address(&key);
        let delegation = AccountChange::Delegation(Delegation {
            target: address!("0x00000000000000000000000000000000000000dd"),
        });
        let mut tx = base_tx();
        tx.sender = Some(sender);
        tx.account_changes = vec![delegation.clone(), delegation];
        tx.gas_limit = 1;
        let signed = named_signed(tx, &key);

        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        let mut sim = into_base_tx(&signed);
        sim.base.caller = sender;
        if let Some(parts) = sim.base_tx.as_mut() {
            parts.mode = TxBaseExecutionMode::Simulate;
        }
        evm.ctx_mut().tx = sim;
        let err = TxBaseExecutor::simulate(&mut evm).unwrap_err();
        assert!(err.to_string().contains("below the EIP-7623 calldata floor"), "got {err}");
    }

    /// Installs a precompile at `address` that succeeds without output and
    /// counts how many times it is invoked.
    fn install_counting_precompile(
        evm: &mut BaseEvm<InMemoryDB, NoOpInspector, PrecompilesMap>,
        address: Address,
    ) -> Arc<AtomicUsize> {
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&runs);
        evm.precompiles_mut().apply_precompile(&address, move |_| {
            Some(DynPrecompile::from(move |_: PrecompileInput<'_>| {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(PrecompileOutput::new(0, Bytes::new(), 0))
            }))
        });
        runs
    }

    /// An `eth_call` simulation runs the phased calls exactly once instead of
    /// repeating them for the gas-limit search.
    #[test]
    fn simulate_call_mode_executes_the_calls_once() {
        let key = signing_key(0xe8);
        let sender = eoa_address(&key);
        let counted = address!("0x00000000000000000000000000000000000000e8");
        let mut tx = base_tx();
        tx.calls = vec![vec![Call { to: counted, value: U256::ZERO, data: Bytes::new() }]];
        let signed = eoa_signed(tx, &key);

        let mut evm = evm_with(U256::from(10u64).pow(U256::from(18u64)), sender);
        let runs = install_counting_precompile(&mut evm, counted);
        let mut call = into_base_tx(&signed);
        call.base.caller = sender;
        if let Some(parts) = call.base_tx.as_mut() {
            parts.mode = TxBaseExecutionMode::Call;
        }

        let outcome = evm.transact_raw(call).expect("call simulation runs");
        assert!(outcome.result.is_success(), "expected success, got {:?}", outcome.result);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "eth_call must execute the calls once");
    }
}
