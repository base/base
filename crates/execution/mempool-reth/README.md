# `base-mempool-reth`

Runs the Base mempool (transaction pool) on a reth node. It gives the pool the node's
canonical chain and the state at its blocks, starts the pool's threads, and wakes the pool on
every change of the chain. It is the only mempool crate that depends on reth: the core, the
check and the actor know nothing of it.

## The chain

`RethChain` implements the actor's `ChainSource`:

- `tip` is reth's canonical head.
- `block` converts a block reth holds in memory, on each call, with `RethBlock::convert`.
  Neither reads the disk; a block reth no longer holds is `None`, and the pool resyncs.
  So reth must keep the head in memory (`--engine.memory-block-buffer-target` above 0, as
  by default): otherwise a build on the head gets no pool transactions.
- `state` opens reth's state provider at a block, as a `RethState`, on the check workers.

After a restart reth holds no block in memory, so the head the pool starts at is read once
from the database, without its changes: the pool starts there and never applies them.

`RethProvider` is what the adapter reads from the node. It exists because reth exposes its
in-memory chain only on its `BlockchainProvider`, the node's provider.

## Converting a block

`RethBlock::convert` takes a block reth executed and the bundle of state changes of that block
alone, and reads nothing else:

- Changes are the accounts and slots whose value moved: a bundle also lists what the block
  loaded without changing.
- The next nonce of each lane with a nonzero key a Base transaction used is read from its
  nonce manager slot, and each nonce-free Base transaction gives the one-time id it consumed.
  Both come from the transactions, since a slot is a hash the lane cannot be read back from.
- The head's rollup fees come from the block's L1 info transaction (`Head::from_l1_info`),
  which is what the block's state holds once it executed. Genesis has none and prices them
  at zero. With subsecond blocks the head's millisecond timestamp comes from the block's
  time update.
- Until a build gives the next block's timestamp, the pool takes it at its parent's time: the
  earliest it can be, so no window closes early. The next block's base fee and rules are
  read at that time too. At a fork the first block's transactions are thus checked by the
  rules before it: what only the new rules refuse fails in the build, and what only they
  allow waits one block.

## Starting

`RethMempool::start` starts the pool at the canonical head, joins its threads on a node
task, and calls `chain_changed` on every canonical state notification, a lagged one too:
the call carries nothing, so a missed notification loses nothing. On graceful shutdown it
stops the pool.

When `critical`, a panic in the pool stops the node. Otherwise it is logged and the pool
stays stopped while the node runs: builds get no pool transactions and submissions are
answered busy.

## Testing

`cargo test -p base-mempool-reth --all-features` checks that the head built from a block's L1
info equals the head read from its state for every fee formula, that hand-made bundles give
the expected changes, and that a parent's state plus the changes of a block executed on it
gives the child's state. `cargo bench -p base-mempool-reth --features test-utils` times the
conversion of a block of 1,000 transactions.
