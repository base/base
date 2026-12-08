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

The node serves state at every block it holds; a failed read is a node fault, logged once per
batch, and the transactions whose check needed it are refused. A build on a parent the node no
longer holds in memory (reth starts one on any canonical ancestor a forkchoice update names)
gets no pool transactions, and the pool stays where it is. A canonical head a reorg replaced before the pool read it is skipped: the pool follows
the change that replaced it.

- **Actor.** The only writer of pool state. Its mailbox has one queue per message and it takes
  one message at a time, by priority: Build, Chain, Report, Rechecked, Admit, Audit. A build
  waits behind the message in progress: one batch of admissions or rechecks (at most 100
  transactions), or the blocks to apply. It never waits on I/O: blocks come from the node's
  memory, state is read by the workers.
- **Check workers.** `Mempool::submit` first answers `Held` at once for a transaction the
  read table holds, so a resubmission, a reload from a peer or a replay costs a hash lookup.
  It queues the rest in batches for the workers (a full queue answers
  `NotNow(Busy)`; `Mempool::submit_waiting` waits for room instead, up to `Mempool::MAX_WAIT`
  (2 s), for a trusted caller whose requests in flight are bounded, so the wait is its
  back-pressure). A worker checks a batch at the pool's head, sends the checked transactions to
  the actor, and checks again (at most twice) those the actor answers `Stale` because its head
  moved meanwhile. Each worker has one batch in flight, so the admission queue is bounded by
  the number of workers. The workers also check pool transactions again for the actor, and send
  each result back to it whatever it is.
- **Chain.** Blocks are pulled, not pushed. On `Mempool::build(parent)` or a
  `Mempool::chain_changed` wake-up, which carries nothing, the actor walks parent links from the
  target to a block it applied, rewinds the blocks the target abandons and applies the missing
  ones. It keeps its own last 64 blocks, since the node drops abandoned ones, and checks again
  the pooled transactions an abandoned block included or whose slot it consumed.
- **Check again.** A transaction is checked again, on the workers, when code lands on its
  sender's account, when a fork activation changes the rules, or when a reorg or a resync takes
  it out of the pool. A pooled one stays pooled and Parked until its result is back, keeping
  its place; a refusal removes it. A walk longer than 64 blocks, or through a block the node no
  longer holds, resyncs: the pool drops everything, restarts at the new head, and checks again
  every transaction it held or that an applied block consumed. A batch checked at a head the
  pool has left is checked again at once, whatever its results: a refusal counts only at the
  pool's head. Builds meanwhile read the pool as it is, at their parent, so the first block
  after a reorg lacks the transactions the abandoned blocks included, and the next one has
  them. Checking them on the actor before that build would put state reads on the thread
  every pool input waits on, for a one-block delay in a rare event.
- **Build.** `Mempool::build(parent, attributes)` blocks until the pool is at `parent`, then
  returns a `BuildView`: the Ready transactions there, best first, with their standing, their
  lane, and their conditions on state, which a write earlier in the block can falsify. A view
  cut at `max_build_txs` carries the standing of its last transaction as a floor, below which
  the builder wakes nothing: a woken transaction there may follow one the view left out. A lane
  one of whose transactions is left out of a block cannot follow in that block. The block's
  environment is the builder's `BuildAttributes` (timestamp, per-transaction gas limit) over
  the parent's (number, base fee, rollup fee prices, rules). While the block executes, the
  builder takes `Mempool::waiters(key)` on its first write to `key`: the Parked transactions
  that wait only on user conditions on state and whose first unmet one is on `key`, by
  threshold. `Waiters::wake(old, new)` removes and
  returns those the write makes true, so a build wakes each at most once, and its waking work
  is bounded by the number of wakeable transactions whatever its writes do. A woken
  transaction whose other conditions do not hold yet when it comes up waits for the next
  block. The actor keeps that index in the read table,
  from the pool's `Effects::wake`.
  `Mempool::report` parks a transaction that failed in a build, Ready or woken; the builder
  reports every failure, and the pool alerts if the next block does not explain it.
  `Mempool::refuse` removes one no block can include whatever the state, such as one the
  builder's resource limits exclude for good, so it does not stay Ready for ever.
- **Read table.** The node's synchronous reads (`Mempool::get`, `by_sender`, `len`) go to a
  table only the actor writes, from the pool's effects, before it answers an admission.
  `Mempool::page` reads it for a peer that loads this pool: whole senders in address order,
  each sender's transactions in admission order, so the peer admits each lane as this pool did,
  until a page holds a count or a byte budget of transactions.

A restart starts empty and not loaded. The node loads a peer's pool, then calls
`Mempool::mark_loaded`; only a loaded pool serves pages to peers (`Mempool::is_loaded`).
`Mempool::ask_reload` asks the node to load its peers' pools again, when the pool may lack
transactions they hold; the node waits for it with `Mempool::reload_asked`.
A panic in any mempool thread stops all of them, and `Threads::join`
returns it so the node stops.

## Metrics

Under the `mempool` scope, with the `metrics` feature (on by default): `alerts` by kind
(`unexplained`, `diverged`, `code_diverged`), `resyncs`, `rewinds` (blocks),
`build_parent_unknown`, `txs` by status (`ready`, `parked`), `busy` (submitted
transactions answered busy because the check queue was full), `loaded` (1 once the pool is
loaded), `reload_requests` by cause (`gap`, `shed`), and `ready_latency`: the
seconds from a submission to its admission as Ready, the delay the pool adds before a build
can take the transaction. Parked admissions and duplicates are left out: the first wait on the
chain, the second were offered when they first came. `build_seconds` is the round trip of
each `Mempool::build`. The node's shadow mode records its own metrics, next to its code.

## Transaction events

`PoolEvents` writes the pool's transitions to the process's transaction journal, when it has
one: `TXPOOL_PENDING` or `TXPOOL_QUEUED` for a new transaction as it is filed,
`TXPOOL_QUEUED_TO_PENDING` and `TXPOOL_PENDING_TO_QUEUED` when its status changes,
`TXPOOL_REPLACED`, and `TXPOOL_DROPPED` with a reason when it leaves for any cause but
inclusion, which the builder journals. A sequencer's journal is open only while it leads, so
of the copies only the leader's pool writes them; the journal's bounded queue drops what it
cannot take, and counts it, so the pool never waits. A shadow pool journals nothing
(`MempoolConfig::journal`): its node's own pool does.

## API

The node uses `Mempool` (`start`, `submit`, `build`, `report`, `chain_changed`, the reads,
`stop`) with `MempoolConfig`, `Threads` and `StartError`; it implements `ChainSource` and
builds `ChainBlock`s; it gets `Verdict`s, `TxRecord`s, and `BuildView`s of `Candidate`s for
its `BuildAttributes`. The node keeps the pool in a `MempoolMode` (`Off`, `Shadow` next to
its own pool, or `On`, building the blocks), set once in a `SharedMempool` after the pool
started. The other public types are the actor's parts.

## Testing

`tests/actor.rs` runs the mempool on `test_utils::MemoryChain` with signed transactions:
admission and the read table, new blocks, missed notifications, reorgs of every shape with
re-admission, the walk bound, deep gaps, forgotten blocks, fork activation (also during a
reorg), blocks during checks, failed state reads, builds (also on a parent the node dropped),
reports and the wake index. A stress test races them all and audits the read table against the
pool after every chain move. `tests/journal.rs`, its own binary since the journal is
process-global, checks the events while the journal is open and their absence while it is closed or the pool
is a shadow.

`cargo bench -p base-mempool-actor --features test-utils` measures admission throughput through
the workers and the actor, the latency of a build on a full pool with and without 40k
transactions waiting on state, the latency of a build that first applies a full block (the
sequencer's usual case, since a build outranks the chain notification), and a round of checks
again on 100k transactions after a rules change or a resync.
