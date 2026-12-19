# base-execution-lookahead

Core types, policy interfaces, consumer hooks, and configuration for the pipelined lookahead execution stage in the Base payload builder.

Lookahead execution pre-executes pool candidates in block order on a worker thread (the scout) against its own copy of the in-progress block state, then feeds the accepted transactions to the build thread (the follower). Keeping these core types independent of the payload builder allows other consumers to inspect per-transaction execution results without depending on builder internals.

## Modules

- `result`: `LookaheadResult`, `LookaheadTxStatus`, `LookaheadAccessStats`, `LookaheadDisposition`, and `LookaheadDropReason`.
- `policy`: `LookaheadPolicy`, `LookaheadVerdict`, `LookaheadLimits`, and `AcceptAllPolicy`.
- `consumer`: `LookaheadConsumer` for observing every executed candidate result.
- `config`: `LookaheadConfig`, `LookaheadMode`, `LookaheadModeParseError`, and default constants.
