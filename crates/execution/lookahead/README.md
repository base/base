# base-execution-lookahead

Core types, policies, deadline enforcement, block builder adapter, session tracking, feed primitives, worker executor, circuit breaker, and metrics for lookahead execution (pipelined pre-execution during payload building).

## Contents

- `result`: per-candidate execution status, drop reasons, disposition, state-access stats, and `LookaheadResult`.
- `policy`: `LookaheadPolicy` trait, `LookaheadLimits`, `LookaheadVerdict`, and the default `AcceptAllPolicy`.
- `consumer`: `LookaheadConsumer` trait invoked on the scout thread for every executed candidate.
- `config`: `LookaheadMode`, `LookaheadConfig`, and default constants matching the lookahead execution design.
- `deadline`: `DeadlinePolicy` implementing per-transaction wall-clock deadlines and overrun/interruption verdicts.
- `inspector`: `DeadlineInspector` interrupting worker EVM execution on deadline expiration or cooperative stop signal.
- `session`: `LookaheadProgress`, `LookaheadStopHandle`, `LookaheadStopToken`, `LookaheadDrop`, `LookaheadBuildSummary`, and `LookaheadSession`.
- `feed`: `AcceptedTx`, `FeedSendError`, `LookaheadFeed`, `LookaheadReceiver`, and `LookaheadChannel`.
- `block_builder`: `LookaheadInspectorControl`, `LookaheadTxMeta`, `LookaheadExecOutcome`, and `LookaheadBlockBuilder`.
- `breaker`: `LookaheadFailureKind`, `LookaheadBreakerDecision`, and `LookaheadBreaker`.
- `executor`: `LookaheadBuildPath`, `LookaheadWorkerFailure`, `LookaheadWorkerHandle`, and `LookaheadExecutor`.
- `metrics`: `LookaheadTruncationCause`, `LookaheadDivergenceCause`, and `LookaheadMetrics`.

## Modes

- `off` (default): direct single-threaded payload building; no worker threads or lookahead objects are created.
- `observe`: runs candidate selection and policy evaluation on a scout thread while the build thread follows accepted transactions in order. Over-deadline candidates are recorded as would-drops and are never dropped or evicted.
- `enforce`: interrupts and drops candidates that exceed the configured per-transaction deadline, stops selection at `max_drops_per_build`, evicts and rejection-caches dropped or stuck transactions, and builds sequencer-only payloads when all scout slots are stuck.

## CLI Flags

All settings are configured at startup via CLI flags (no runtime RPC):

| Flag | Default | Description |
| --- | --- | --- |
| `--builder.lookahead-mode` | `off` | Operating mode (`off`, `observe`, `enforce`). |
| `--builder.lookahead-deadline-ms` | `50` | Per-transaction execution deadline in milliseconds (`0` disables deadline checks). |
| `--builder.lookahead-deadline-check-interval-steps` | `64` | Interpreter steps between deadline clock checks (must be `>= 1`). |
| `--builder.lookahead-deadline-min-gas-limit` | `0` | Minimum gas limit for arming the interrupting inspector (`0` arms all candidates). |
| `--builder.lookahead-stuck-grace-ms` | `10` | Grace period past the deadline before treating a scout as stuck. |
| `--builder.lookahead-max-stuck-workers` | `2` | Cap on abandoned workers before builds omit pool transactions (must be `>= 1`). |
| `--builder.lookahead-max-drops-per-build` | `2` | Maximum deadline drops per build before the scout stops selecting. |
| `--builder.lookahead-queue-capacity` | `32` | Bounded channel capacity between scout and follower (must be `>= 1`). |
| `--builder.lookahead-breaker-failures` | `3` | Breaker-eligible failures (`panic`, `setup`, `disconnected`, `divergence`) that open the circuit breaker (must be `>= 1`). |
| `--builder.lookahead-breaker-cooloff-builds` | `1500` | Direct-mode builds to wait before allowing a half-open probe build. |

## Failure and Fallback Policy

- Only worker `panic`, `setup`, `disconnected`, and follower `divergence` failures count toward the circuit breaker. When open, builds fall back to direct mode until the cooloff window expires.
- Stalls, stuck workers, and deadline drops do **not** open the circuit breaker and do **not** fall back to direct mode in `enforce` mode. When no worker slot is free, `enforce` mode records `no_worker` / `stuck_cap` and builds a sequencer-only payload (no pool transactions).

## Metrics (`base_builder_lookahead_*`)

- Counters: `deadline_would_drop_total`, `deadline_drops_total{reason}`, `builds_total{path}`, `truncated_builds_total{cause}`, `stalls_total`, `divergences_total{cause}`, `worker_failures_total{kind}`, `dormancy_discards_total`.
- Histograms: `tx_duration_seconds{disposition}`, `tx_gas_per_second`, `deadline_overshoot_seconds`, `fill_ratio`, `scout_duration_seconds`, `follower_wait_seconds`, `lag_seconds`.
- Gauges: `stuck_workers`, `breaker_open`.

## Rollback

To disable lookahead execution, set the mode configuration to `off` (via CLI flag / Config Service) and restart the active sequencer. Builds immediately return to the direct single-threaded path with no lookahead objects constructed.
