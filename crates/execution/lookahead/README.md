# base-execution-lookahead

Core types, policies, deadline enforcement, block builder adapter, session tracking, feed primitives, worker executor, circuit breaker, and metrics for lookahead execution (pipelined pre-execution during payload building).

## Contents

- `result`: per-candidate execution status, drop reasons, disposition, state-access stats, and `LookaheadResult`.
- `policy`: `LookaheadPolicy` trait, `LookaheadLimits`, `LookaheadVerdict`, and the default `AcceptAllPolicy`.
- `consumer`: `LookaheadConsumer` trait invoked on the scout thread for every executed candidate.
- `config`: `LookaheadMode`, `LookaheadConfig`, and default constants matching the lookahead execution design.
- `deadline`: `DeadlinePolicy` implementing per-transaction wall-clock deadlines and overrun/interruption verdicts.
- `inspector`: `DeadlineInspector` halting worker-side EVM execution when a deadline or stop signal fires, and `SharedDeadlineInspector`, the handle that arms it while the EVM owns it. It steps only `JUMPDEST`, state accesses and instructions whose work grows with their operands. It checks every `check_interval_steps` of those (default 64) and at call/create boundaries; a single long opcode or precompile call is not interrupted mid-operation, so there is no fixed upper time bound on overshoot.
- `session`: `LookaheadProgress`, `LookaheadStopHandle`, `LookaheadStopToken`, `LookaheadDrop`, `LookaheadBuildSummary`, and `LookaheadSession`.
- `feed`: `AcceptedTx`, `FeedSendError`, `LookaheadFeed`, `LookaheadReceiver`, and `LookaheadChannel`.
- `block_builder`: `LookaheadTxMeta`, `LookaheadExecOutcome`, and `LookaheadBlockBuilder`.
- `breaker`: `LookaheadFailureKind`, `LookaheadBreakerDecision`, and `LookaheadBreaker`.
- `executor`: `LookaheadBuildPath`, `LookaheadWorkerFailure`, `LookaheadWorkerHandle`, and `LookaheadExecutor`.
- `metrics`: `LookaheadTruncationCause`, `LookaheadDivergenceCause`, and `LookaheadMetrics`.

## Modes

Lookahead is off unless `--builder.lookahead` is set, and `--builder.lookahead-dry-run` then picks between the other two modes.

- Off (default): direct single-threaded payload building; no worker threads or lookahead objects are created.
- Dry run (`--builder.lookahead --builder.lookahead-dry-run`): runs candidate selection and policy evaluation on a scout thread while the build thread follows accepted transactions in order. Over-deadline candidates are recorded as would-drops and are never dropped or evicted.
- Enforcing (`--builder.lookahead`): interrupts and drops pool candidate transactions that exceed the configured per-transaction deadline, stops selection at `max_drops_per_build`, evicts and rejection-caches dropped or stuck transactions that ran on state the follower confirmed, and builds no-pool payloads (sequencer transactions and deposits only) when all scout slots are stuck. Sequencer transactions and deposits are not bounded by lookahead deadlines.

## CLI Flags

All settings are configured at startup via CLI flags (no runtime RPC):

| Flag | Default | Description |
| --- | --- | --- |
| `--builder.lookahead` | off | Turns lookahead execution on and enforces the deadline. |
| `--builder.lookahead-dry-run` | off | Only counts transactions over the deadline and still includes them. An error without `--builder.lookahead`. |
| `--builder.lookahead-deadline-ms` | `50` | Per-transaction execution deadline in milliseconds (`0` disables deadline checks and the stuck-scout timeout, so a build follows the scout until it finishes or the payload is sealed). |
| `--builder.lookahead-deadline-check-interval-steps` | `64` | Instrumented interpreter steps between deadline clock checks (must be `>= 1`). Only jump targets and instructions that touch state or have a variable cost are instrumented. A single instruction or precompile cannot be stopped partway. |
| `--builder.lookahead-deadline-min-gas-limit` | `0` | Minimum gas limit for interrupting execution at the deadline (`0` covers all candidates). No effect in a dry run. |
| `--builder.lookahead-stuck-grace-ms` | `10` | Grace period past the deadline before treating a scout as stuck. No effect when the deadline is `0`. |
| `--builder.lookahead-max-stuck-workers` | `2` | Number of stuck workers at which builds stop starting scouts and omit pool transactions (must be `>= 1`). The pool has one more slot than this, and a scout already running when the threshold is reached can also get stuck, so up to `max_stuck_workers + 1` workers can be stuck at once. A stuck worker has no time limit and keeps its slot until it returns. |
| `--builder.lookahead-max-drops-per-build` | `2` | Maximum deadline drops per build before the scout stops selecting. No effect in a dry run; otherwise must be `>= 1`. |
| `--builder.lookahead-queue-capacity` | `32` | Bounded channel capacity between scout and follower (must be `>= 1`). |
| `--builder.lookahead-breaker-failures` | `3` | Breaker-eligible failures (`panic`, `setup`, `execution`, `disconnected`, `divergence`) within the rolling window (`100` builds) that open the circuit breaker (must be `>= 1`). |
| `--builder.lookahead-breaker-cooloff-builds` | `1500` | Direct-mode builds to wait before allowing a half-open probe build. |

## Failure and Fallback Policy

- Only worker `panic`, `setup`, `execution`, `disconnected`, and follower `divergence` failures count toward the circuit breaker (tracked in a rolling window of `DEFAULT_BREAKER_WINDOW_BUILDS`, default 100). When open, builds fall back to direct mode until the cooloff window expires.
- Sealing never waits for the scout. The build and its scout share one record of the run, and whichever finishes last accounts for what the other could not see. A late failure therefore reaches the circuit breaker, and a late deadline drop is evicted or counted, without waiting for another build.
- A build counts as a success for the circuit breaker only if the follower consumed everything the scout accepted. A build sealed earlier, or one that found no free worker, is inconclusive.
- A failure that arrives after its build finished counts against the breaker's state at that moment: it is counted when the breaker is closed and reopens it for a full cooloff when half-open. When the breaker is already open, a running cooloff is left alone, and one that has run out starts again. A success from an earlier state changes nothing. Each build has one place in the window, so a late failure replaces what its own build recorded. If that place has aged out or the window was reset, the failure is added as a new one.
- A deadline drop is evicted only if the follower committed everything the scout had accepted before it. Other over-deadline drops stay in the pool and are counted in `unconfirmed_drops_total`.
- Ending a build interrupts the transaction its scout is executing. If that transaction had not reached the deadline, it is counted in `stopped_executions_total` and not as a drop or would-drop.
- Stopping a scout is cooperative, so an earlier scout can still hold the pool's dormancy index when the next build needs it. That build runs without the index and is counted in `dormancy_held_builds_total`.
- Stalls, stuck workers, and deadline drops do **not** open the circuit breaker and do **not** fall back to direct mode. When no worker slot is free, builds record `no_worker` / `stuck_cap` and build a no-pool payload (sequencer transactions and deposits only; neither is bounded by lookahead deadlines).

## Metrics (`base_builder_lookahead_*`)

- Counters: `deadline_would_drop_total`, `deadline_drops_total{reason}`, `builds_total{path}`, `truncated_builds_total{cause}`, `stalls_total`, `divergences_total{cause}`, `worker_failures_total{kind}`, `dormancy_discards_total`, `dormancy_held_builds_total`, `unconfirmed_drops_total`, `stopped_executions_total`.
- `truncated_builds_total{cause="drop_cap"}` counts builds whose scout ended selection at the drop cap. This includes a cap reached on the last available candidate, because the scout does not look for another one. It excludes scouts that the build had already stopped.
- Histograms: `tx_duration_seconds{disposition}`, `tx_gas_per_second`, `deadline_overshoot_seconds`, `fill_ratio`, `scout_duration_seconds`, `follower_wait_seconds`, `lag_seconds`.
- Gauges: `stuck_workers`, `breaker_open`.

## Rollback

To disable lookahead execution, remove `--builder.lookahead` and `--builder.lookahead-dry-run` (via CLI flag / Config Service) and restart the active sequencer. Builds immediately return to the direct single-threaded path with no lookahead objects constructed.
