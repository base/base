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

If a worker cannot read chain state, the submission fails with `Failed(StateUnavailable)`.
On a recheck, a worker can open state a second time at the same head to retry failed reads.
If state remains unavailable, the actor drops the affected transactions and requests a replica
reload. Recovery then depends on another replica retaining a copy. A build on a parent the node no
longer holds in memory (reth starts one on any canonical ancestor a forkchoice update names)
gets no pool transactions, and the pool stays where it is. A canonical head a reorg replaced before the pool read it is skipped: the pool follows
the change that replaced it.

- **Actor.** The only writer of pool state. Its mailbox has one queue per message and it takes
  one message at a time, by priority: Stop, Report, Build, Chain, Discard, Rechecked, Admit,
  Audit. A build's report comes before the next build or block queued with it. A build waits behind
  the message in progress: one batch of admissions or rechecks (at most 100 transactions), or
  the blocks to apply. It never waits on I/O: blocks come from the node's
  memory, state is read by the workers.
- **Check workers.** `Mempool::submit` first answers `Held` at once for a transaction the read
  table holds with the same predicates in the same order. It queues the rest for the workers.
  For a matching hash, the pool compares the conditions derived from the predicates, ignoring
  order but keeping duplicates. Different conditions yield `PoolRefusal::OtherPredicates`. Each new
  submission drops the queued jobs of callers that stopped waiting, and a worker skips such a
  job, so the callers' timeouts bound the queued submissions. Workers take
  submissions and rechecks in turn, so neither starves the other, and a worker posting
  rechecks waits until the actor filed them, so the actor's queue holds at most one rechecked
  batch per worker. A worker checks a batch at the pool's head, sends the checked
  transactions to the actor, and rechecks (at most twice) those the actor answers `Stale`
  because its head moved meanwhile. Each worker has one batch in flight, so the admission queue
  is bounded by the number of workers. The workers also recheck pool transactions for the
  actor, and send each result back to it whatever it is.
- **Chain.** Blocks are pulled, not pushed. On `Mempool::build(parent)` or a
  `Mempool::chain_changed` wake-up, which carries nothing, the actor walks parent links from the
  target to a block it applied, rewinds the blocks the target abandons and applies the missing
  ones. It keeps its own last 64 blocks, since the node drops abandoned ones, and rechecks
  the pooled transactions an abandoned block included. It keeps at most the pool's two
  byte budgets of included transactions (384 mebibytes by default, `Actor::retain_cap`):
  past that, the oldest blocks drop theirs and keep only the block, so a reorg that deep still
  rewinds them but does not recheck what they included.
- **Recheck.** A transaction is rechecked, on the workers, when code lands on its sender's
  account, when a fork activation changes the rules, or when a reorg or a resync takes it out
  of the pool. The pool drops it meanwhile, and it returns as a new arrival unless its check
  refuses it. A walk longer than 64 blocks, or through a block the node no longer holds,
  resyncs: the pool drops everything, starts again at the new head, and rechecks every
  transaction it held or that a kept block included. A batch checked
  at a head the pool has left is rechecked at once, whatever its results: a refusal counts only
  at the pool's head. Unlike a submission, it is rechecked as often as it takes: nobody waits
  on it, and the pool bounds the work. Builds meanwhile read the pool as it is, at
  their parent, so transactions from abandoned blocks can return only after a successful recheck.
- **Build.** `Mempool::build(parent, attributes)` moves the pool to `parent` and returns its
  Ready transactions, best first, each with its standing and lane, and the successors of the
  lanes' wakeable transactions (`BuildView::successors`): each transaction that can follow one,
  or another successor, by its lane and nonce, standing as Ready at the block's base
  fee with its own conditions that do not hold at the pool's head. The view copies them once,
  when the actor takes it, so admissions add nothing to a build in progress. While the block
  executes, the builder takes `Mempool::wakeables(key, parent, seq)` on its first write to
  `key`: the lanes' first Parked transactions that a write to `key` can make Ready, each with the
  conditions that do not hold at the pool's head (`Unmet`), served only to a build on that head
  and only if set by the time of its view. The read table bumps a sequence on each write, and
  `BuildView` carries the sequence the actor read when it took the view. A transaction
  admitted after the view may be the one ahead of a newer wake record in its lane, so that
  record waits for the next block. The builder
  derives each transaction's conditions on state from its predicates.
  `KeyWakeables::wake` returns each at most once per build. A transaction whose conditions do
  not hold when it comes up waits, for the rest of that build only, on its first failing
  condition, so a later write of the same block can bring it back; the pool keeps nothing of
  it. A build that completes sends one `Mempool::report`, filed at its parent if the pool is
  still there, before any build or block queued when it arrives (one already in progress does
  not wait for it): the pool removes the transactions it rejected. A cancelled build sends
  none.
- **Discard.** `Mempool::discard` drops, as an operator asks through the admin RPC, one
  transaction, a sender's, or all of them, in one message, and answers the hashes it removed.
  It drops only what the pool holds: a transaction in its check, or out of the pool for a
  recheck, is not dropped and may come back. A discard is local to this replica. A reload
  can bring a transaction back from a peer that still holds it.
- **Read table.** The node's synchronous reads (`Mempool::get`, `by_sender`, `len`) go to a
  table only the actor writes, from the pool's effects, before it answers an admission.
  `Mempool::page` reads it for a replica that reloads this pool: transactions by hash, until a
  page holds a byte budget of encodings.

A restart starts empty and not reloaded. The node reloads a replica's pool, then calls
`Mempool::mark_reloaded`; only a reloaded pool serves pages to replicas (`Mempool::is_reloaded`).
`Mempool::ask_reload` asks the node to reload the other replicas' pools, when the pool may lack
transactions they hold; the node waits for it with `Mempool::reload_asked`.
A panic in the check of one transaction fails only that submission (`Failure::CheckPanicked`),
since every replica checks it and could otherwise stop at once. It is no refusal: another
replica, at another head or state, may decide. Any other panic in a mempool
thread stops all of them, and `Threads::join` returns it so the node stops.

## Verdicts

`Mempool::submit` answers each transaction with a `Verdict`: `Held` (the pool holds it, the same
bytes with matching predicate conditions included), `Refused` with the rule it broke (`Refusal`: the check's
`CheckRefusal` or the pool's `PoolRefusal`, each with the values that decided it), or `Failed` when
no decision was taken (`Failure`: the pool is stopping, the state read failed, the head moved
under every check, or the check panicked). A failure is about this submission, not the
transaction: it is no refusal, it does not say whether the pool holds the transaction (another
submission of the same bytes may have added it), and sending the same bytes again is safe. The pool's `Stale` answer never leaves the workers: they
check the transaction again at the new head. `Verdict::label` gives each kind a low-cardinality
label for metrics.

## Metrics

Under the `mempool` scope, with the `metrics` feature (on by default): `alerts` by kind
(`diverged`, `code_diverged`), `resyncs`, `rewinds` (blocks),
`check_panics`, `build_parent_unknown`, `txs` by status (`ready`, `parked`), `reloaded` (1 once the pool is
reloaded), `reload_requests`, and `ready_latency`: the
seconds from a submission to its admission as Ready, the delay the pool adds before a build
can take the transaction. Parked admissions and duplicates are left out: the first wait on the
chain, the second were offered when they first came. `build_seconds` is the round trip of
each `Mempool::build`.

## Transaction events

`PoolJournal` writes the pool's transitions to the process's transaction journal, when it has
one: `TXPOOL_PENDING` or `TXPOOL_QUEUED` for a new transaction as it is filed,
`TXPOOL_QUEUED_TO_PENDING` and `TXPOOL_PENDING_TO_QUEUED` when its status changes,
`TXPOOL_REPLACED`, and `TXPOOL_DROPPED` with a reason when it leaves for any cause but
inclusion, which the builder journals. A sequencer's journal is open only while it leads, so
of the replicas only the leader's pool writes them; the journal's bounded queue drops what it
cannot take, and counts it, so the pool never waits.
