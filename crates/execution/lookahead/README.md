# base-execution-lookahead

Core types, policies, consumers, configuration, and EVM inspector primitives for the pipelined lookahead execution stage in the Base payload builder.

In lookahead execution, a worker thread selects and executes candidate transactions in block order on its own copy of the in-progress block, emitting a `LookaheadResult` for each candidate. Policies evaluate each candidate before and after execution, consumers observe results without coupling to execution internals, and the build thread follows the accepted sequence.

## Modules

- `result`: per-candidate execution results, transaction status, state-access counts, dispositions, and drop reasons.
- `policy`: `LookaheadPolicy`, `LookaheadLimits`, `LookaheadVerdict`, and the default `AcceptAllPolicy`.
- `consumer`: `LookaheadConsumer` observer interface.
- `config`: `LookaheadMode`, `LookaheadConfig`, and named default constants.
- `deadline`: `DeadlinePolicy` enforcing a per-transaction wall-clock execution deadline.
- `inspector`: `DeadlineInspector` halting worker-side EVM execution when a deadline or stop signal fires, and `SharedDeadlineInspector`, the handle that arms it while the EVM owns it. It steps only `JUMPDEST`, state accesses and instructions whose work grows with their operands. It checks every `check_interval_steps` of those (default 64) and at call/create boundaries; a single long opcode or precompile call is not interrupted mid-operation, so there is no fixed upper time bound on overshoot.
