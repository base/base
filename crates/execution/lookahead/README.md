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
