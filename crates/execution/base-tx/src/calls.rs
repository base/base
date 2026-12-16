//! Engine-neutral Base transaction phased call dispatch and gas-limit estimation search.
//!
//! `calls` is a two-level structure (`Vec<Vec<Call>>`): an ordered list of **phases**, each an
//! ordered list of calls. Phases draw from a single gas pool and commit independently in sequence;
//! the calls within a phase are atomic (all-or-nothing). If any call in a phase reverts, that
//! phase's state changes are discarded and every later phase is skipped, but the gas already
//! consumed is still charged and the transaction is still included.
//!
//! The engine supplies the state primitives through [`TxBaseCallHost`]; the phase semantics live
//! here once so every engine dispatches calls identically.

use alloy_primitives::{Address, Bytes, U256};
use base_common_consensus::{Call, TxBaseSigned};

use crate::{TxBaseGasSchedule, TxBaseOutcome};

/// Maximum number of bisection steps the gas-limit search runs before returning the tightest
/// verified-feasible pool it has found. The [`POOL_SEARCH_TOLERANCE_PER_MILLE`] early exit
/// normally terminates the search in far fewer steps; this is a hard backstop against
/// pathological ranges.
const POOL_SEARCH_MAX_ITERS: u32 = 16;

/// Early-exit tolerance (in parts-per-thousand) for the gas-limit search: once the
/// `(highest - lowest)` window is within this fraction of `highest`, the search stops and returns
/// `highest` (a verified-feasible pool). Mirrors the standard reth/geth estimator's 1.5%
/// `ESTIMATE_GAS_ERROR_RATIO`.
const POOL_SEARCH_TOLERANCE_PER_MILLE: u64 = 15;

/// Account facts observed while warming a root call target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxBaseCallAccount {
    /// Whether the account was cold before this load.
    pub is_cold: bool,
    /// Whether the account is empty under EIP-161.
    pub is_empty: bool,
    /// The immediate EIP-7702 target, without following it.
    pub delegate: Option<Address>,
}

impl TxBaseCallAccount {
    /// EIP-2929 cost of this access.
    pub const fn access_cost(&self) -> u64 {
        if self.is_cold {
            TxBaseGasSchedule::COLD_ACCOUNT_ACCESS
        } else {
            TxBaseGasSchedule::WARM_SLOAD
        }
    }
}

/// How a root frame terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxBaseCallStatus {
    /// Keep the frame's changes and refund.
    Success,
    /// Roll back the phase, retaining unused gas.
    Revert,
    /// Roll back the phase and consume the entire frame budget.
    Halt,
}

/// The outcome of one top-level Base transaction call frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxBaseCallFrame {
    /// The frame's termination status.
    pub status: TxBaseCallStatus,
    /// Gas the frame consumed. Ignored on exceptional halt.
    pub gas_spent: u64,
    /// The frame's signed SSTORE refund counter (only counted for successful frames).
    pub refund: i64,
    /// The frame's return or revert data.
    pub output: Bytes,
}

/// The state primitives an engine provides to dispatch Base transaction calls.
/// A host error must leave the phase checkpoint revertible. After dispatch returns an error
/// the engine must discard the whole transaction, including any previously committed phases.
pub trait TxBaseCallHost {
    /// A journal position phases revert to.
    type Checkpoint;
    /// An engine error that aborts the transaction (database or fatal failure).
    type Error;

    /// Opens a journal checkpoint for a phase.
    fn checkpoint(&mut self) -> Self::Checkpoint;

    /// Reverts every state change (and log) made since `checkpoint`.
    fn revert(&mut self, checkpoint: Self::Checkpoint);

    /// Keeps the state changes made since `checkpoint`. They stay revertible as part of the
    /// transaction until it is committed.
    fn commit(&mut self, checkpoint: Self::Checkpoint);

    /// Load and warm one account and its code without charging gas or following delegations.
    fn load_call_account(&mut self, address: Address) -> Result<TxBaseCallAccount, Self::Error>;

    /// Read the sender's current balance, including earlier calls in the phase.
    fn balance(&mut self, sender: Address) -> Result<U256, Self::Error>;

    /// Dispatches `call` from `caller` as a top-level call frame with `gas_limit` and runs it to
    /// completion with `tx.origin == caller` and `msg.value == call.value`. The frame starts with
    /// empty memory; a `value` the caller cannot afford reverts the frame like any other `CALL`.
    /// Run the code at `code_address` in `call.to`'s context, without further delegation.
    /// Select precompiles by `call.to`, never by `code_address`: a delegation pointing to a
    /// precompile executes empty bytecode rather than invoking that precompile.
    fn run_call(
        &mut self,
        caller: Address,
        call: &Call,
        code_address: Address,
        gas_limit: u64,
    ) -> Result<TxBaseCallFrame, Self::Error>;

    /// Report an engine invariant violation, never a deterministic transaction rejection.
    fn fatal(reason: &'static str) -> Self::Error;
}

/// The result of dispatching a Base transaction's `calls`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxBaseCallsResult {
    /// Total regular gas consumed by dispatched calls (across all phases, including the gas spent
    /// by a reverting phase up to its revert).
    pub call_gas_spent: u64,
    /// Net gas refund accumulated across all committed phases, pre-cap. This is the standard
    /// transaction-level refund counter: every call's refund (which may be negative) is summed
    /// signed across the whole transaction, so offsetting SSTORE refunds cancel exactly as they
    /// would under a single continuous EVM execution. Clamped and EIP-3529-capped once, by
    /// [`TxBaseOutcome::billable_gas`].
    pub refund: i64,
    /// `true` if any phase reverted; later phases are then skipped.
    pub reverted: bool,
    /// The return data of the call that reverted the transaction, or on success the return data
    /// of the last call (empty when `calls` was empty), which is what a Base transaction `eth_call`
    /// returns.
    pub output: Bytes,
    /// Number of leading phases that committed. Phases run in order and stop at the first revert,
    /// so every phase at or after this index reverted or was skipped. This is the Base transaction
    /// receipt's `committedPhases`.
    pub committed_phases: u64,
}

impl TxBaseCallsResult {
    /// The net gas the transaction is billed for these calls.
    #[must_use]
    pub fn billable_gas(&self, outcome: &TxBaseOutcome, gas_limit_billing: bool) -> u64 {
        outcome.billable_gas(self.call_gas_spent, self.refund, gas_limit_billing)
    }

    /// The gross metered gas of these calls (refunds excluded), as reported by simulation.
    #[must_use]
    pub const fn gross_gas(&self, outcome: &TxBaseOutcome) -> u64 {
        outcome.metered_gas(outcome.sender_intrinsic.saturating_add(self.call_gas_spent))
    }
}

/// Engine-neutral Base transaction call dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TxBaseCalls;

impl TxBaseCalls {
    /// Dispatches the transaction's `calls` phase by phase from a single gas `pool`.
    ///
    /// Each phase runs under a checkpoint: a successful phase commits and its gas refund counts; a
    /// reverting phase rolls back, is charged for the gas already consumed without refund, and
    /// skips every later phase.
    ///
    /// Each dispatched call first draws
    /// its root account-access gas and, when it creates its target, the new-account charge from
    /// the pool; a charge that does not fit fails the phase without consuming the unspent balance.
    ///
    /// `pool` is the gas available to the calls (`gas_limit - sender_intrinsic` for execution; the
    /// gas-limit search probes candidate pools).
    ///
    /// On `Err` the active phase has been reverted. The caller must discard the entire
    /// transaction, including pre-call writes and earlier phases. Only `Ok` can be included.
    pub fn execute<H: TxBaseCallHost>(
        host: &mut H,
        signed: &TxBaseSigned,
        outcome: &TxBaseOutcome,
        pool: u64,
    ) -> Result<TxBaseCallsResult, H::Error> {
        let mut remaining = pool;
        let mut refund: i64 = 0;
        let mut committed_phases: u64 = 0;
        let mut last_output = Bytes::new();
        let mut first_call = true;

        for phase in &signed.tx().calls {
            let checkpoint = host.checkpoint();
            let mut phase_refund: i64 = 0;
            let mut run_phase = || -> Result<Option<Bytes>, H::Error> {
                for call in phase {
                    // Intrinsic gas prepays only the first target, never its delegate.
                    let target = host.load_call_account(call.to)?;
                    let mut access_gas = if first_call { 0 } else { target.access_cost() };
                    first_call = false;
                    if let Some(delegate) = target.delegate {
                        access_gas += host.load_call_account(delegate)?.access_cost();
                    }
                    let Some(left) = remaining.checked_sub(access_gas) else {
                        return Ok(Some(Bytes::new()));
                    };
                    remaining = left;
                    // An unaffordable transfer fails in the frame before it creates an account.
                    if !call.value.is_zero()
                        && call.to != outcome.sender
                        && target.is_empty
                        && host.balance(outcome.sender)? >= call.value
                    {
                        let Some(left) = remaining.checked_sub(TxBaseGasSchedule::NEW_ACCOUNT_COST)
                        else {
                            return Ok(Some(Bytes::new()));
                        };
                        remaining = left;
                    }

                    let frame = host.run_call(
                        outcome.sender,
                        call,
                        target.delegate.unwrap_or(call.to),
                        remaining,
                    )?;
                    if frame.status == TxBaseCallStatus::Halt {
                        remaining = 0;
                        return Ok(Some(frame.output));
                    }
                    // The frame is capped at `remaining`, so overspending violates an EVM
                    // invariant: a hard error rather than a silent clamp.
                    remaining = remaining.checked_sub(frame.gas_spent).ok_or_else(|| {
                        H::fatal(
                            "Base transaction call consumed more gas than the phase pool contained",
                        )
                    })?;
                    if frame.status == TxBaseCallStatus::Success {
                        phase_refund = phase_refund.saturating_add(frame.refund);
                        last_output = frame.output;
                    } else {
                        return Ok(Some(frame.output));
                    }
                }
                Ok(None)
            };
            match run_phase() {
                Err(error) => {
                    host.revert(checkpoint);
                    return Err(error);
                }
                Ok(Some(output)) => {
                    host.revert(checkpoint);
                    return Ok(TxBaseCallsResult {
                        call_gas_spent: pool.saturating_sub(remaining),
                        refund,
                        reverted: true,
                        output,
                        committed_phases,
                    });
                }
                Ok(None) => host.commit(checkpoint),
            }
            committed_phases += 1;
            refund = refund.saturating_add(phase_refund);
        }

        Ok(TxBaseCallsResult {
            call_gas_spent: pool.saturating_sub(remaining),
            refund,
            reverted: false,
            output: last_output,
            committed_phases,
        })
    }

    /// Searches for the minimum call pool at which the `calls` still succeed, given that they
    /// already succeeded at `ceiling_pool` consuming `ceiling_spent`. Returns a verified-feasible
    /// pool in `[ceiling_spent, ceiling_pool]`.
    ///
    /// `reverts_at(pool)` probes the calls at `pool` (reverting their writes) and reports whether
    /// they reverted. Fast path: the measured spend is usually itself feasible (no gas lost to
    /// EIP-150 forwarding), so a single probe at `ceiling_spent` resolves it. Only when that probe
    /// fails does it bisect upward, seeded with the standard `64/63` optimistic guess and bounded
    /// by [`POOL_SEARCH_MAX_ITERS`] and the [`POOL_SEARCH_TOLERANCE_PER_MILLE`] early exit. Every
    /// bound assigned to `highest` is a probe-verified success, so the returned value always
    /// succeeds.
    pub fn search_estimate_pool<E>(
        ceiling_spent: u64,
        ceiling_pool: u64,
        mut reverts_at: impl FnMut(u64) -> Result<bool, E>,
    ) -> Result<u64, E> {
        let spent = ceiling_spent.min(ceiling_pool);
        if spent >= ceiling_pool || !reverts_at(spent)? {
            return Ok(spent);
        }

        let mut lowest = spent;
        let mut highest = ceiling_pool;

        let seed = spent.saturating_mul(64) / 63;
        if seed > lowest && seed < highest {
            if reverts_at(seed)? {
                lowest = seed;
            } else {
                highest = seed;
            }
        }

        let mut iters = 0;
        while lowest + 1 < highest && iters < POOL_SEARCH_MAX_ITERS {
            if (highest - lowest).saturating_mul(1000)
                <= highest.saturating_mul(POOL_SEARCH_TOLERANCE_PER_MILLE)
            {
                break;
            }
            let mid = lowest + (highest - lowest) / 2;
            if reverts_at(mid)? {
                lowest = mid;
            } else {
                highest = mid;
            }
            iters += 1;
        }

        Ok(highest)
    }
}

#[cfg(test)]
mod tests {
    //! The scripted host shares account warmth across loads and records the resulting
    //! frame inputs, so tests can check dispatch order and budgets across host methods.

    use core::convert::Infallible;
    use std::collections::HashMap;

    use base_common_consensus::TxBase;

    use super::*;

    const THRESHOLD: u64 = 100_000;

    #[test]
    fn search_returns_the_measured_spend_when_it_suffices() {
        let pool = TxBaseCalls::search_estimate_pool::<Infallible>(50_000, 1_000_000, |pool| {
            Ok(pool < 50_000)
        });
        assert_eq!(pool, Ok(50_000));
    }

    #[test]
    fn search_finds_a_feasible_pool_within_tolerance() {
        let pool = TxBaseCalls::search_estimate_pool::<Infallible>(60_000, 1_000_000, |pool| {
            Ok(pool < THRESHOLD)
        })
        .unwrap();
        assert!(pool >= THRESHOLD, "returned pool {pool} must succeed");
        assert!(pool <= THRESHOLD + THRESHOLD * POOL_SEARCH_TOLERANCE_PER_MILLE / 500);
    }

    /// Records the host interactions and scripts frame outcomes by call target.
    #[derive(Default)]
    struct ScriptedHost {
        accounts: HashMap<Address, TxBaseCallAccount>,
        unavailable: Option<Address>,
        sender_balance: Option<U256>,
        failure: Option<(Address, TxBaseCallStatus)>,
        frames: Vec<(Address, Address, u64)>,
        reverted_phases: u32,
        committed_phases: u32,
    }

    impl TxBaseCallHost for ScriptedHost {
        type Checkpoint = ();
        type Error = &'static str;

        fn checkpoint(&mut self) {}

        fn revert(&mut self, (): ()) {
            self.reverted_phases += 1;
        }

        fn commit(&mut self, (): ()) {
            self.committed_phases += 1;
        }

        fn load_call_account(
            &mut self,
            address: Address,
        ) -> Result<TxBaseCallAccount, Self::Error> {
            if self.unavailable == Some(address) {
                return Err("account unavailable");
            }
            let account = self.accounts.entry(address).or_insert(TxBaseCallAccount {
                is_cold: false,
                is_empty: false,
                delegate: None,
            });
            let prior = *account;
            account.is_cold = false;
            Ok(prior)
        }

        fn balance(&mut self, sender: Address) -> Result<U256, Self::Error> {
            assert_eq!(sender, Address::ZERO);
            Ok(self.sender_balance.expect("unexpected balance read"))
        }

        fn run_call(
            &mut self,
            _caller: Address,
            call: &Call,
            code_address: Address,
            gas_limit: u64,
        ) -> Result<TxBaseCallFrame, Self::Error> {
            self.frames.push((call.to, code_address, gas_limit));
            let status = match self.failure {
                Some((target, status)) if target == call.to => status,
                _ => TxBaseCallStatus::Success,
            };
            Ok(TxBaseCallFrame { status, gas_spent: 1_000, refund: 10, output: call.data.clone() })
        }

        fn fatal(reason: &'static str) -> Self::Error {
            reason
        }
    }

    fn signed(calls: Vec<Vec<Call>>) -> TxBaseSigned {
        TxBaseSigned::new(TxBase { calls, ..Default::default() }, Bytes::new(), Bytes::new())
    }

    fn call(to: u8) -> Call {
        Call { to: Address::repeat_byte(to), value: U256::ZERO, data: Bytes::from(vec![to]) }
    }

    fn outcome() -> TxBaseOutcome {
        TxBaseOutcome {
            sender: Address::ZERO,
            payer: Address::ZERO,
            gas_limit: 0,
            sender_intrinsic: 0,
            sender_floor: 0,
            payer_auth_cost: 0,
            execution_gas_available: 0,
            effective: 0,
            base_fee: 0,
            bump_protocol_nonce: false,
        }
    }

    #[test]
    fn first_target_is_prepaid_but_its_immediate_delegate_is_charged_and_warmed() {
        let mut host = ScriptedHost::default();
        let target = call(1).to;
        let delegate = call(2).to;
        let other = call(3).to;
        for (address, next) in [(target, Some(delegate)), (delegate, Some(other)), (other, None)] {
            host.accounts.insert(
                address,
                TxBaseCallAccount { is_cold: true, is_empty: false, delegate: next },
            );
        }
        let tx = signed(vec![vec![call(1), call(1), call(3)]]);
        let result = TxBaseCalls::execute(&mut host, &tx, &outcome(), 10_000).unwrap();
        // Cold delegate (2600), two warm accesses (200), then a still-cold target (2600).
        // Each frame spends another 1000. Following a second hop would warm `other` early.
        assert_eq!(
            host.frames,
            [(target, delegate, 7_400), (target, delegate, 6_200), (other, other, 2_600)]
        );
        assert_eq!(result.call_gas_spent, 8_400);
    }

    #[test]
    fn only_an_affordable_transfer_to_a_distinct_empty_target_pays_for_creation() {
        // No balance read is needed for zero value, self transfers or existing accounts.
        for (to, empty, value, balance, budget) in [
            (1, true, 0, None, 30_000),
            (0, true, 5, None, 30_000),
            (1, false, 5, None, 30_000),
            (1, true, 5, Some(4), 30_000),
            (1, true, 5, Some(5), 5_000),
        ] {
            let transfer = Call { value: U256::from(value), ..call(to) };
            let target = transfer.to;
            let mut host =
                ScriptedHost { sender_balance: balance.map(U256::from), ..Default::default() };
            host.accounts.insert(
                target,
                TxBaseCallAccount { is_cold: true, is_empty: empty, delegate: None },
            );
            let insufficient_funds = balance.is_some_and(|funds| funds < value);
            if insufficient_funds {
                host.failure = Some((target, TxBaseCallStatus::Revert));
            }
            let tx = signed(vec![vec![transfer]]);
            let result = TxBaseCalls::execute(&mut host, &tx, &outcome(), 30_000).unwrap();
            assert_eq!(host.frames, [(target, target, budget)]);
            assert_eq!(result.reverted, insufficient_funds);
        }
    }

    #[test]
    fn halt_burns_the_pool_even_if_the_host_reports_less_gas_spent() {
        let mut host = ScriptedHost {
            failure: Some((call(2).to, TxBaseCallStatus::Halt)),
            ..Default::default()
        };
        let tx = signed(vec![vec![call(1)], vec![call(2)], vec![call(3)]]);
        let result = TxBaseCalls::execute(&mut host, &tx, &outcome(), 10_000).unwrap();
        assert!(result.reverted);
        assert_eq!(result.call_gas_spent, 10_000);
        assert_eq!((result.committed_phases, result.refund), (1, 10));
        assert_eq!(host.frames.len(), 2);
    }

    #[test]
    fn host_error_reverts_the_active_phase_and_aborts_dispatch() {
        let mut host = ScriptedHost { unavailable: Some(call(3).to), ..Default::default() };
        let tx = signed(vec![vec![call(1)], vec![call(2), call(3)], vec![call(4)]]);
        assert_eq!(
            TxBaseCalls::execute(&mut host, &tx, &outcome(), 10_000),
            Err("account unavailable")
        );
        assert_eq!((host.committed_phases, host.reverted_phases), (1, 1));
        assert_eq!(host.frames.len(), 2);
    }

    #[test]
    fn overspending_the_frame_budget_is_fatal_but_exact_spend_commits() {
        let mut host = ScriptedHost::default();
        let tx = signed(vec![vec![call(1)]]);
        TxBaseCalls::execute(&mut host, &tx, &outcome(), 999).unwrap_err();
        assert_eq!((host.committed_phases, host.reverted_phases), (0, 1));
        let result = TxBaseCalls::execute(&mut host, &tx, &outcome(), 1_000).unwrap();
        assert_eq!(result.committed_phases, 1);
    }

    #[test]
    fn a_reverting_phase_skips_later_phases_and_keeps_its_gas() {
        let mut host = ScriptedHost {
            failure: Some((call(2).to, TxBaseCallStatus::Revert)),
            ..Default::default()
        };
        let tx = signed(vec![vec![call(1)], vec![call(2), call(3)], vec![call(4)]]);
        let result = TxBaseCalls::execute(&mut host, &tx, &outcome(), 1_000_000).unwrap();
        assert!(result.reverted);
        assert_eq!(result.committed_phases, 1);
        // Phase 1 (1 call) and the reverting call of phase 2 were charged; phase 3 never ran.
        assert_eq!(result.call_gas_spent, 2_100);
        assert_eq!(result.refund, 10, "only the committed phase's refund counts");
        assert_eq!(result.output, Bytes::from(vec![2]));
        assert_eq!((host.committed_phases, host.reverted_phases), (1, 1));
    }

    #[test]
    fn an_unaffordable_access_charge_fails_the_phase_without_burning_the_pool() {
        let mut host = ScriptedHost::default();
        let tx = signed(vec![vec![call(1), call(2)]]);
        let result = TxBaseCalls::execute(&mut host, &tx, &outcome(), 1_099).unwrap();
        assert!(result.reverted);
        assert_eq!(result.call_gas_spent, 1_000);
    }
}
