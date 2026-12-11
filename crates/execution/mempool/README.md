# `base-mempool`

Core state machine of the Base mempool: one pool for every transaction type, where each
transaction is either Ready for the next block or Parked with its reasons.

## Overview

Seven methods change the pool: `admit` a checked transaction; `extend` or `rewind` across a
block; `set_env` for the next block; `reject` a transaction the builder rejected; `false_wake`
for a woken transaction whose conditions did not hold in a build; and `resync` at a block that
does not follow the pool's blocks. Each returns exactly what it produced. None does I/O, reads a
clock or takes a lock, so the pool is a deterministic function of the inputs it applied. The
actor that owns it, the check that builds `Checked` transactions, and the reth adapter live
elsewhere. A build reads the Ready transactions best first with their standing (`Pool::ready`). Each lane's first Parked transaction,
when predicate conditions on state keys are all that hold it, is `Wakeable`: the block's own writes
can make it Ready. It is filed under its first unmet condition, so a write to that key wakes it,
and its record carries whether each of its conditions holds at the head. A false wake, one a
build woke and whose conditions failed, is not wakeable again until it has been Ready.
The pool derives that set when it settles a lane and reports every change to it in
`Effects::wake`, which is the only source of the wake index the actor keeps. A Ready or
`Wakeable` transaction carries its lane's key, so a builder that skips one can skip the rest of
its lane.

A transaction reaches the pool reduced to `Facts`: its replay slot, what inclusion consumes
(`ReplaySlot`), the accounts it names and what each pays (`Accounts`), its protocol window
(`Window`), the predicates the sender signed (`Predicate`), each reduced to conditions that must
hold at inclusion, its fees, and the budget it uses. The pool rules read nothing else.

- **Lanes.** The transactions of an account's nonce sequence form a lane, whose next nonce is
  the account's. A nonce channel (`ReplaySlot::Channel`) is a lane whose next nonce is the word at a
  storage slot, saturated to `u64`, which the pool follows from each block's storage changes
  like an account nonce. A one-time id is a lane of its own. Ready is a prefix of a lane.
  One account's lanes share its balance and its cap: a channel stuck on a gap holds its share
  of the balance, in arrival order, until it is filled, replaced or evicted.
- **Funding.** A transaction an account it charges cannot pay for alone is refused for now
  (`NotNow::InsufficientFunds`), as execution would refuse it at the head. Past that, for each
  account, the charges of every pooled transaction (Ready or Parked, in any role) are summed in
  arrival order, nonce order within a lane; those the balance does not cover wait.
- **Account cap.** At most `max_account_txs` pooled transactions charge one account, as sender
  or payer: every admission and funding change walks all of an account's charges.
- **Order.** One fee order per budget, read from the top by the builder and from the bottom by
  eviction, Parked first. Evicting a transaction takes the rest of its lane, in any budget and
  at an account cap too, so eviction never opens a nonce gap; every entry an eviction looks
  at, lane suffixes included, counts toward its scan limit. A refusal for a full budget
  (`NotNow::PoolFull`) carries one above the rank that stopped the scan, when a tip can help: a
  lower bound on the tip that admits it, not a quote. At the account cap, the victim is
  a Parked transaction charging the account, outside the newcomer's lane when possible. A base-fee move re-files only the
  transactions whose rank formula changes.
- **Conditions.** Every condition is indexed by the value it reads and the threshold where its
  truth flips, so a block visits only the conditions its changes flip.
- **Rechecks.** When a block changes the code of a transaction's sender, or the rules
  (`Env::rules`) change, the transaction's check may answer differently. The pool removes it
  with `Removal::Recheck`; the caller rechecks it at the head and admits it, as a new
  arrival, unless the check refuses it.
- **Chain.** A block is a list of values with their value before and after; extending applies
  `after`, rewinding restores `before`. `resync` drops every transaction with
  `Removal::Resync` and starts empty at a block the pool cannot reach by extending or
  rewinding; the caller rechecks each dropped transaction, and each returns as a new
  arrival.

## Testing

`Pool::audit` recomputes every derived value (lane prefixes, terms, funding sums, waits, order
positions, condition truths, budget usage) from the stored transactions and reports the first
mismatch. `tests/model.rs` drives the pool and a naive model through random admissions, blocks,
rewinds, environment changes, rejections, false wakes and rechecks, and compares every answer and
the full state after each step. Raise the number of cases with `PROPTEST_CASES`.

`cargo bench -p base-mempool --features test-utils` measures admission, block application and
reading the Ready list on a pool of 11,000 transactions.
