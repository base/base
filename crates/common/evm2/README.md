# Base EVM2

This crate configures EVM2 for Base block execution. `BaseEvmTypes` selects the Base fork
schedule, transaction registry, fee hooks and precompiles. `BaseBlockExecutor` applies system
calls and irregular state transitions, commits transactions, and builds receipts.

For standard transactions, supply the signed EIP-2718 bytes for L1 fee pricing. When executing
against chain state, call `L1BlockInfo::refresh` after the L1 attributes deposit commits and
before executing the first standard transaction. Simulations can supply fee parameters in the
block environment directly. The `reth` feature enables Reth transaction conversion traits.
