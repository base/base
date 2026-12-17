# Base EVM2

This crate configures EVM2 for Base block execution. `BaseEvmTypes` selects the Base fork
schedule, transaction registry, fee hooks and precompiles. `BaseBlockExecutor` applies system
calls and irregular state transitions, commits transactions, and builds receipts.

For standard transactions, supply the signed EIP-2718 bytes for L1 fee pricing. When executing
against chain state, call `L1BlockInfo::refresh` after the L1 attributes deposit commits and
before executing the first standard transaction. Simulations can supply fee parameters in the
block environment directly. The `reth` feature enables Reth transaction conversion traits.

Zenith enables native EIP-8141 frame transactions without blobs. Protocol proof verifiers
run inside PROOF frames, not as ordinary callable precompiles. Block admission checks the
execution and state reservations separately. Everest billing charges their sum, while block
capacity and per-frame receipts retain actual usage.

The approved payer funds the native gas escrow at APPROVE. The signed `max_fee` must cover
that escrow (including the capped priority fee) plus L1 data and operator fees. Those Base
fees are debited from the payer after frame rollback handling and before vault credits. Prefix
validation alone cannot establish the final balance; insufficient funds at settlement invalidate
the entire transaction.
