# `base-mempool`

Core state machine of the Base mempool: one pool for every transaction type, where each
transaction is either Ready for the next block or Parked with its reasons.

## Overview

Nine methods change the pool: `admit` a checked transaction; `extend` or `rewind` across a
block; `set_env` for the next block; `reject` a transaction the builder rejected; `discard`,
`discard_sender` or `discard_all` what an operator dropped; and `resync`
at a block that does not follow the pool's blocks. Each returns exactly what it produced. None
does I/O, reads a
clock or takes a lock, so the pool is a deterministic function of the inputs it applied. The
actor that owns it, the check that builds `Checked` transactions, and the reth adapter live
elsewhere. A build reads the Ready transactions best first with their standing (`Pool::ready`),
and the Parked ones its own writes can make Ready (`Wakeable`, reported in `Effects::wake`).
Behind such a wakeable transaction, the build also gets the transactions of its lane that a
block including it could include next (`Pool::successors`): those that follow it with no nonce
gap and wait on nothing, or only on conditions on state, each funded behind the ones before it.
The pool keeps the set of lanes that have them up to date as it derives readiness, so a build
reads only those lanes.

A transaction reaches the pool reduced to `Facts`: its replay slot, what inclusion consumes
(`ReplaySlot`), the accounts it names and what each pays (`Accounts`), its fees, and the budget
it uses.

A **predicate** (`Predicate`) is a comparison submitted with a transaction, such as `balance ≥ 2 ETH`.
A **condition** (`Condition`) is a normalized test the pool derives from the max fee, the protocol
window (`Window`) or a predicate. For example, the predicate `block number = 100` yields two
conditions: `block number ≥ 100` and `block number < 101`. The pool derives these tests on demand
through `Conditional`.

- **Lanes.** The transactions of an account's nonce sequence form a lane, whose next nonce is
  the account's. A nonce channel (`ReplaySlot::Channel`) is a lane whose next nonce is the word
  at a storage slot, saturated to `u64`, which the pool follows from each block's storage
  changes like an account nonce. A one-time id is a lane of its own. Ready is a prefix of a
  lane. One account's lanes share its balance and its cap. A transaction behind a nonce gap
  takes a place under the cap but none of the balance until the gap is filled.
- **Funding.** A transaction an account it charges cannot pay for alone is refused
  (`PoolRefusal::InsufficientFunds`, with the account, its balance and the cost), as execution
  would refuse it at the head, gap or not. Past
  that, for each account, the charges of every pooled transaction with no nonce gap ahead of it
  in its lane (Ready or Parked, in any role) are summed in arrival order, nonce order within a
  lane; those the balance does not cover wait. A transaction behind a gap cannot execute, so it
  does not count: one signed gapped transaction cannot hold a payer's balance ahead of
  transactions that can run.
- **Account cap.** At most `max_account_txs` pooled transactions charge one account, as sender
  or payer: every admission and funding change walks all of an account's charges.
- **Order.** One fee order per budget, read from the top by the builder and from the bottom by
  eviction, Parked first. Evicting a transaction takes the rest of its lane, in any budget and
  at an account cap too, so eviction never opens a nonce gap. Every entry an eviction looks at,
  lane suffixes included, counts toward its scan limit, and a victim whose suffix does not fit
  what is left is passed over. A refusal for a full budget (`PoolRefusal::PoolFull`) carries one
  above the rank that stopped the scan, when a higher payment can help: the minimum coinbase
  payment per gas, a lower bound below which no payment makes room, not a quote, since room can
  take more than one eviction. At the account cap, the victim is a Parked transaction charging the
  account, outside the newcomer's lane when possible. A base-fee move re-files only the
  transactions whose rank formula changes.
- **Conditions.** Every condition is indexed by the value it reads and the threshold where its
  truth flips, so a block visits only the conditions its changes flip. A transaction numbers its
  conditions in one fixed order (max fee, window bounds, predicate conditions), and the pool
  keeps one bit of truth per number (`Unmet`): a flip toggles a bit, and the condition itself is
  derived again from the transaction only where the pool needs it (removal, expiry on a block
  number or timestamp flip, the wake index). The index stores each threshold once however many
  conditions share it, and a value only one condition reads holds it without allocating. Funding is not indexed
  that way: a change of the L1 fee prices re-prices every charge and funds every account again,
  about 5 ms per L1 block with a full pool.
- **Rechecks.** When a block changes the code of a transaction's sender, or the rules
  (`Env::rules`) change, the transaction's check may answer differently. The pool removes it
  with `Removal::Recheck`; the caller rechecks it at the head and admits it, as a new
  arrival, unless the check refuses it.
- **Chain.** A block is a list of values with their value before and after; extending applies
  `after`, rewinding restores `before`. `resync` drops every transaction with
  `Removal::Resync` and starts empty at a block the pool cannot reach by extending or
  rewinding; the caller rechecks each dropped transaction, and each returns as a new
  arrival.

## Answers

`admit` answers `Held` (in the pool, including the same bytes with matching predicate conditions),
`Refused` with the fact that decided it (`PoolRefusal`: a consumed nonce with the sequence's next
one, the condition that can no longer hold and where it comes from, the account that cannot pay,
the max fee and max priority fee a replacement needs, the account at its limit, or a full budget),
or `Stale` when the
transaction was checked at another head, which is not an answer about it: the caller checks it
again. A refusal says what is true at the pool's head; it does not predict whether a later head
admits the same bytes.

## Testing

`Pool::audit` recomputes every derived value (lane prefixes, terms, funding sums, waits, order
positions, condition truths, budget usage) from the stored transactions and reports the first
mismatch. `tests/lean_model.rs` drives the pool and the Lean model in `lean/mempool` through
random admissions, blocks, rewinds, environment changes, rejections and rechecks, and
compares every answer and the full state after each step, then runs `Pool::audit`. It needs the
model built, so it is ignored by default: `lean/mempool/check.sh` builds the model and runs it,
and the `lean-mempool` CI job runs that script on changes to the pool, the model, the
dependencies or the toolchain. Raise the number of cases with `PROPTEST_CASES`.
