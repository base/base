# `base-mempool`

Core state machine of the Base mempool: one pool for every transaction type, where each
transaction is either Ready for the next block or Parked with its reasons.

## Overview

Nine methods change the pool: `admit` a checked transaction; `rechecked` and `refused` to answer a
check again; `extend` or `rewind` across a block; `set_env` for the next block; `report` a
transaction that failed in a build; `refuse` one no block can include whatever the state; and
`restart` at a block that does not follow the pool's blocks. Each returns exactly what it produced. None does I/O, reads a clock or takes a lock, so the
pool is a deterministic function of the inputs it applied. The actor that owns it, the check that
builds `Checked` transactions, and the reth adapter live elsewhere. A build reads the Ready
transactions best first with their standing (`Pool::ready`). Each lane's first Parked transaction,
when user conditions on state keys are all that hold it, is `Wakeable`: the block's own writes
can make it Ready. It is filed under its first unmet condition, so a write to that key wakes it.
The pool derives that set when it settles a lane and reports every change to it in
`Effects::wake`, which is the only source of the wake index the actor keeps. A Ready or
`Wakeable` transaction carries its lane's key, so a builder that leaves one out can leave out
the rest of its lane.

A transaction reaches the pool reduced to `Facts`: what inclusion consumes (`Slot`), the
accounts it names and what each pays (`Accounts`), its protocol time window (`Window`), the
conditions that must hold at inclusion (`Cond`), its fees, and the budget it uses. The pool
rules read nothing else.

- **Lanes.** The transactions of an account's nonce sequence form a lane, whose next nonce is
  the account's; a one-time id is a lane of its own. Ready is a prefix of a lane.
- **Funding.** A transaction an account it charges cannot pay for alone is refused for now
  (`NotNow::InsufficientFunds`), as execution would refuse it at the head. Past that, for each
  account, the charges of every pooled transaction (Ready or Parked, in any role) are summed in
  arrival order, nonce order within a lane; those the balance does not cover wait.
- **Order.** One fee order per budget, read from the top by the builder and from the bottom by
  eviction, Parked first. Evicting a transaction takes the rest of its lane, in any budget and
  at the account cap too, so eviction never opens a nonce gap; every entry an eviction looks
  at, lane suffixes included, counts toward its scan limit. At the account cap, the victim is
  taken outside the newcomer's lane when possible. A base-fee move re-files only the
  transactions whose rank formula changes. A transaction being checked again is Parked, so a
  full pool evicts it among the first; eviction is a removal, so it ends its identity.
- **Conditions.** Every condition is indexed by the value it reads and the threshold where its
  truth flips, so a block visits only the conditions its changes flip. The ordered conditions
  a transaction puts on one field merge into one interval (the highest lower bound, the lowest
  upper bound), and an empty interval is refused, so a value change visits at most two ordered
  conditions per field. Each key change that flips a user condition counts once toward the
  flip cap. A transaction the builder reported, Ready or woken by the block's writes, waits,
  Unexplained, until the state of an account it charges, its sender's nonce included, or a key
  one of its conditions reads changes; the base fee, the gas limit, its window and the prices have
  their own waits and do not release it. The builder reports every failure, and the next block
  decides: if it leaves the transaction Unexplained, the pool raises `Alert::Unexplained`. A
  rewind of the block the failure was reported on raises nothing.
- **Checks again.** When a block changes the code of an account a transaction names, or the
  rules (`Env::rules`) change, the transaction's check may answer differently. The pool marks
  it (`Wait::Recheck`: Parked, in its place) and lists it in `Effects::rechecks`; the caller
  checks it again at the head. `rechecked` files it again as it now checks and `refused`
  removes it with `Removal::Refused`. A transaction's identity (arrival order, flip count,
  lifetime) is fixed at its first entry and ends only at a removal: a check again keeps it.
- **Chain.** A block is a list of values with their value before and after; extending applies
  `after`, rewinding restores `before`. `restart` drops every transaction with
  `Removal::Resync` and starts empty at a block the pool cannot reach by extending or
  rewinding; the caller checks each dropped transaction again, and each returns as a new
  arrival.

## Testing

`Pool::audit` recomputes every derived value (lane prefixes, terms, funding sums, waits, order
positions, condition truths, budget usage) from the stored transactions and reports the first
mismatch. `tests/model.rs` drives the pool and a naive model through random admissions, blocks,
rewinds, environment changes, reports and checks again, and compares every answer and the full state
after each step. Raise the number of cases with `PROPTEST_CASES`.

`cargo bench -p base-mempool --features test-utils` measures admission, block application and
reading the Ready list on a pool of 11,000 transactions.
