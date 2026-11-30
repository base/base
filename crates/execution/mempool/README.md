# `base-mempool`

Core state machine of the Base mempool: one pool for every transaction type, where each
transaction is either Ready for the next block or Parked with its reasons.

## Overview

`Pool::apply(Input) -> Effects` is the only way to change the pool. It does no I/O, reads no
clock and takes no lock, so the pool is a deterministic function of the inputs it applied. The
actor that owns it, the check that builds `Checked` transactions, and the reth adapter live
elsewhere.

A transaction reaches the pool reduced to `Facts`: what inclusion consumes (`Slot`), what it
charges each account (`Charge`), the conditions that must hold at inclusion (`Cond`), its fees,
and the budget it uses. The pool rules read nothing else.

- **Lanes.** Transactions sharing a nonce sequence form a lane; Ready is a prefix of it.
- **Funding.** For each account, the charges of every pooled transaction (Ready or Parked, in
  any role) are summed in arrival order, nonce order within a lane; those the balance does not
  cover wait.
- **Order.** One fee order per budget, read from the top by the builder and from the bottom by
  eviction, Parked first. A base-fee move re-files only the transactions whose rank formula
  changes.
- **Conditions.** Every condition is indexed by the value it reads and the threshold where its
  truth flips, so a block visits only the conditions its changes flip.
- **Chain.** A block is a list of values with their value before and after; extending applies
  `after`, rewinding restores `before`.

## Testing

`Pool::audit` recomputes every derived value (lane prefixes, terms, funding sums, waits, order
positions, condition truths, budget usage) from the stored transactions and reports the first
mismatch. `tests/model.rs` drives the pool and a naive model through random admissions, blocks,
rewinds, environment changes and reports, and compares every answer and the full state after
each step. Raise the number of cases with `PROPTEST_CASES`.

`cargo bench -p base-mempool --features test-utils` measures admission, block application and
reading the Ready list on a pool of 11,000 transactions.
