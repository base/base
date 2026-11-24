pr

`eth_createAccessList` now includes persistent slots loaded at native precompile addresses during its first simulation, including loads in reverted frames. The RPC merges those keys with Reth’s opcode-derived entries and installs the sorted, deduplicated list before gas replay. A first-pass execution error still skips replay; a transaction validation error still returns no result.

The requested block’s installed precompile map selects storage owners, including dynamic B20 tokens. No block execution, fork routing, precompile metering, storage layout, or ABI changes. The returned list can change replay gas or outcome.

Twelve wire tests cover Azul through local Everest, cross-owner reads, routed transfers, rollback, unused overrides and prewarming, cold-load admission, caller entries, and gas/error reporting against independent executions. On dependency updates, recheck the copied Reth flow and revm journal retention and warming semantics.
