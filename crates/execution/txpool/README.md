# `base-execution-txpool`

Transaction pool for Base.

## Overview

Extends Reth's transaction pool with Base-specific validation and ordering for the Base node.
`BaseTransactionValidator` enforces L1 data fee checks and Base-specific validity rules.
`BaseOrdering` and `TimestampOrdering` provide customizable transaction prioritization strategies.
The validity predicates pooled transactions carry, and their signing contract, are defined in
`base-mempool-rpc`.

When the node builds from the new mempool (`--mempool.mode on`), this pool is closed: `BaseTransactionValidator::with_closed` refuses every transaction
with `BaseTxPoolError::Closed`, "this node's transaction pool is closed; it builds from base-mempool", so a
transaction sent straight to the node is never left in a pool that does not build.

With the new mempool off, this pool also serves the v1 builder insert: `BuilderApiImpl`
answers `base_insertValidatedTransaction` and `base_insertValidatedTransactions`, whose payload
is `ValidatedTransaction<E>`, for the RPC nodes that forward their pool with
`base-tx-forwarding`. The raw validity ingress of those nodes bounds each validity
transaction's lifetime with `ValidityExpiry`. Off mode stays the rollback path until the mainnet
cutover, after which the v1 insert, forwarding and this pool go together.

### Validity pool

`BaseTransactionPool` keeps three stores behind one `TransactionPool` surface:
the reth `Pool` for standard transactions, the Base transaction sidecar for finite
2D-nonce channels and nonce-free transactions, and a validity pool for every
transaction that carries validity predicates (conditional transactions), whatever
its envelope type. Validity transactions rest in the pool until a predicate on hot
state flips or their block deadline passes, so the validity pool has
its own count, size and per-sender caps and evicts only among validity
transactions. A burst of conditional transactions therefore cannot push standard
user transactions out of reth's pending subpool, and reth's own eviction cannot
drop resting validity transactions.

Delegation and validity predicates do not mix. The validator rejects a
transaction with validity predicates that is an EIP-7702 transaction, carries a
Base transaction delegation entry, or comes from a delegated sender, and a state diff that
changes an account's code drops that account's validity transactions. The
validity pool therefore never needs reth's in-flight limits for delegated
accounts and pending authorizations, which apply only inside reth. A Base transaction
delegation always uses the protocol nonce, so it lands in reth, which counts its
sender as a pending authority, as for an EIP-7702 authorization.

`PoolStore::of` picks the store. A nonce slot `(sender, nonce key, nonce)`, or a
nonce-free replay id, is held by at most one store at a time: a newcomer bound for
another store replaces the incumbent under the usual price-bump rule and the
incumbent's listeners see `Replaced`. Account semantics span the stores: a
validity transaction right behind reth's or the sidecar's pending run is pending
(`LaneCursor::next_nonce` follows that run), while a standard transaction behind a
resting validity transaction stays queued in reth until the nonce gap closes.
`best_transactions` merges the three stores by priority but never yields a
sender's nonce `n + 1` before `n`: a validity head continuing a standard run waits
until the merge has yielded the transaction before it, and standard transactions
queued right behind a validity run are released by the merge once that run has
been yielded, so a predicate-delayed transaction does not keep its descendants out
of the same block. The lanes that straddle stores are indexed incrementally
(`TwoDNoncePool::lanes_ahead_of_state`, `shared_lanes_pending_end`), so building
the iterator costs those lanes plus each store's own snapshot, not the pool sizes;
`benches/best_transactions.rs` measures it on a large pool.

Capacity defaults to reth's pending subpool limit (`--txpool.pending-max-count`,
`--txpool.pending-max-size`, `--txpool.max-account-slots`) and is overridable with
`--rollup.validity-pool-max-count`, `--rollup.validity-pool-max-size` (megabytes)
and `--rollup.validity-pool-max-account-slots`; see `ValidityPoolLimits`.
Occupancy is published as `txpool.validity.pool_transactions` and
`txpool.validity.pool_bytes`, evictions as `txpool.validity.evicted`, and
replacements that crossed a store boundary as
`txpool.validity.cross_store_replaced{direction}`.

A transaction the full pool discards on insert is rejected with reth's bare capacity error. A
submitter that wants to know why marks the transaction with
`BasePooledTransaction::with_pool_full_diagnosis`, as raw validity ingress does: the pool then
works out the fee that would have admitted the transaction or the blocker no fee of its own can
lift, and returns it as a `ValidityPoolFullReason` inside the pool error
(`ValidityPoolFullReason::from_pool_error`). The diagnosis re-derives the eviction order without
mutating the pool, walking only the transactions the newcomer would have to displace. It runs
after the insert has notified its listeners and released the node-wide admission lock, under a read
guard downgraded from the insert's write guard: the pool state it explains cannot change underneath
it, readers such as the builder's best-transactions snapshot are not blocked, and other admissions
and pool maintenance wait only if they need to write the validity pool. Those writers still wait for
it, which is why raw ingress enables it only on nodes that do not build blocks. Builder inserts never opt in and pay nothing
for it. `benches/validity_pool_full.rs` measures a rejection with and without it, and what a
concurrent reader pays while rejections are diagnosed.

### Dormant validity transactions

The native block builder parks a validity transaction whose predicate fails. Rather than offer
it to every later build, the validity pool keeps it dormant: out of the builder's
best-transactions snapshot until a write or a block height can satisfy it, so a build costs the
ready transactions, not the waiting ones. The build loop still evaluates every predicate before
inclusion; dormancy only decides what the build sees.

This applies under `--rollup.validity-dormancy pool`. The default, `resting`, keeps the native
builder's own resting set, which carries parked transactions between the blocks it builds, and the
pool never hands out its index. A `pool` build that does not get the index, because another build
owns it, carries the resting set as under `resting`. The resting set is removed once `pool` is
rolled out.

- **One tip-scoped index.** The validity pool keeps one predicate index of dormant transactions,
  keyed by the state location that blocks each, and a tip: the last block this node sealed.
  Every dormant transaction fails its predicate on top of the tip. Only a nonce-free transaction
  or the root of a lane anchored at canonical state can be dormant.
- **Only the owning build skips them.** `begin_dormancy_build` hands at most one build at a time a
  `DormancyBuild`. That build's snapshot leaves out dormant nonce-free transactions and every lane
  whose root is dormant, with the rest of the lane, without walking them. It still walks the
  lanes that share a nonce space with a standard store, dormant ones included, to collect the
  standard transactions bridged behind them; that cost for mixed lanes is a known gap. Every other
  snapshot offers them: a build started while another owns the index, a build before the Denim
  network upgrade, and RPC readers. Pending and queued counts and lane events do
  not change.
- **Park.** A transaction still parked on a failed predicate when the owning build stops
  selecting becomes dormant when the build seals, under that predicate, and the sealed block
  becomes the tip.
- **Wake by state.** A commit in the owning build wakes the dormant transactions whose blocking
  location it wrote; each rejoins the running build at its priority, followed by the rest of its
  lane as the pool holds it then, including successors admitted or replaced after the build's
  snapshot. The writes made before selection (system calls, deposits) wake at build start.
- **Wake by block number.** A block-number blocker wakes at the first block that satisfies it.
- **Discard.** Every dormant transaction becomes ready again when a build starts on a parent other
  than the tip, when the owning build ends without sealing, and on a reorg or a canonical block at
  or past the tip's height that is not the tip. A reorg onto the tip keeps the index. A discard
  while a build owns the index only forgets the tip: that build still wakes what it left out, and
  its seal makes its own parks dormant, not what it carried from before the discard.
- **Removal.** Removing, replacing, evicting or mining a dormant transaction, or anything else
  that changes its lane's root, drops it from the index.

`txpool.validity.dormant_transactions` gauges the index after each seal or discard, and
`txpool.validity.dormancy_discards` counts discards of a non-empty index.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-execution-txpool = { workspace = true }
```

```rust,ignore
use base_execution_txpool::{BaseOrdering, BaseTransactionPool, BaseTransactionValidator};

let pool = Pool::new(
    BaseTransactionValidator::new(client, evm),
    BaseOrdering::default(),
    config,
);
```

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
