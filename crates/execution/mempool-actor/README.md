# `base-mempool-actor`

The pool actor of the Base mempool: the one thread that writes the pool, the check workers
in front of it, the read table behind it, and the chain following that keeps the pool at the
node's head across new blocks, missed notifications, reorgs, deep gaps and fork activations.

## Overview

`Mempool::start` takes a `ChainSource`, the smallest view of a node the pool needs: the
canonical head, blocks by hash with each changed value before and after (`ChainBlock`), and
the state a check reads. reth implements it over its in-memory chain; a node without reth over
its own. It starts an empty pool at the canonical head, one actor thread and the check
workers.

- **Actor.** The only writer of pool state. Its mailbox has one queue per message and it takes
  one message at a time, by priority: Build, Chain, Report, Admit. An admission message is one
  batch of at most 100 transactions, so a build waits behind at most one batch. It never waits
  on I/O: blocks come from the node's memory, state is read by the workers.
- **Check workers.** `Mempool::submit` queues batches for the workers (a full queue answers
  `NotNow(Busy)`). A worker checks a batch at the pool's head, sends the checked transactions to
  the actor, and checks again (at most twice) those the actor answers `Stale` because its head
  moved meanwhile. Each worker has one batch in flight, so the admission queue is bounded by
  the number of workers.
- **Chain.** Blocks are pulled, not pushed. On `Mempool::build(parent)` or a
  `Mempool::chain_changed` wake-up, which carries nothing, the actor walks parent links from the
  target to a block it applied, rewinds the blocks the target abandons and applies the missing
  ones. It keeps its own last 64 blocks, since the node drops abandoned ones, and checks again
  the pooled transactions an abandoned block included.
- **Rebuild.** A walk longer than 64 blocks, or through a block the node no longer holds,
  resyncs: the pool starts empty at the new head and every transaction is checked again there
  on the workers, which re-reads every value the pool tracks. A fork activation does the same
  at the same head, under the new rules. Until every check is back the pool stays at that head
  and builds get the last Ready list (`Build::Fallback`), whose failures are not reported.
- **Build.** `Build::AtParent` holds the Ready transactions at the parent, best first, with
  their standing. While it executes, the builder asks `Mempool::waiting_on(key)` for the Parked
  transactions a write to `key` can make Ready; the actor keeps that index in the read table,
  from the pool's `Effects::wake`. `Mempool::report` parks a transaction as unexplained.
- **Read table.** The node's synchronous reads (`Mempool::get`, `by_sender`, `len`) go to a
  table only the actor writes, from the pool's effects, before it answers an admission.

A restart starts empty: mempool nodes resend their Ready transactions. A panic in any mempool
thread stops all of them, and `Threads::join` returns it so the node stops.

## Testing

`tests/actor.rs` runs the mempool on `test_utils::MemoryChain` with signed transactions:
admission and the read table, new blocks, missed notifications, reorgs with re-admission,
deep gaps, forgotten blocks, fork activation, builds, reports and the wake index.

`cargo bench -p base-mempool-actor --features test-utils` measures admission throughput through
the workers and the actor, and the latency of a build on a full pool.
