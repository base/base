# `base-mempool-check`

The check of the Base mempool: transaction validation that turns a submitted transaction into
the facts the pool admits (`Checked`), or refuses it, by reading state at one head. A refusal
is final (`Invalid`) when no later head accepts the same bytes, and retryable (`Retryable`)
when only this head refuses them: a fork not active yet, gas or a DA footprint above the head's
block gas limit, a nonce-free window that ends too far after the head, or an account that
cannot pay.

## Overview

`Check::check` takes a `Submission` (the EIP-2718 bytes, the validity predicates sent with it,
and the sender when a trusted node forwards it), a `Head` and the `State` at that head. It is a
pure function of these inputs, holds no pool state and takes no lock, so any number of checks
run in parallel. It does not depend on reth: a node provides the three reads of `State`
(account, code, storage).

The work is ordered from cheap to expensive. `Check::shape` is the part that needs neither a
head nor state: the encoded size is bounded before decoding, the predicate count before
converting them, then the fee cap against the protocol's minimum base fee, the chain id and
the other stateless rules of the type, and last the
signatures of the sender, the payer and the predicates. `check` runs it first, then the rules
of the head (the predicates' expiry, forks, gas, DA footprint), then reads state. A node in front of the pool calls
`shape` alone to refuse what every pool would refuse, without a head. A nonce below the
sender's account nonce is refused for good (`Invalid::NonceTooLow`) as soon as the sender is
read, as the pool would, so a flood of used nonces costs the check workers, not the pool's
single writer. An account the
transaction charges that cannot pay for it alone at the head is refused for now
(`Retryable::InsufficientFunds`), before the transaction reaches the pool, before the
subjects of its predicates are read and before the authorities of an EIP-7702 transaction are
recovered, so one nobody pays for costs its accounts' reads only. An
unfunded transaction with an expired predicate is therefore refused for now, not for good. The
result carries
the head it read at and every value it read, so the pool decides readiness, funding, base fee
and expiry on its own current values; the check refuses only what no later block can include.

Each transaction type reduces to the pool's five properties:

| | Legacy, EIP-2930, EIP-1559, EIP-7702 | Base transaction (`0x79`) |
| --- | --- | --- |
| Slot | account nonce | account nonce (key zero), or the one-time id of a nonce-free transaction (maximum key); any other key is refused |
| Charges | sender: fees and value; EIP-7702 authorities named | payer: fees on gas plus payer authentication; sender: coinbase tip |
| Window | none | `valid_after` to `valid_before`, inclusive, exclusive when nonce-free |
| Conditions | validity predicates | validity predicates |

Each account is charged what execution takes from it before running the transaction. A
classic transaction's value is part of that (the protocol checks it up front); the calls of a
Base transaction are not, since a call the sender cannot fund reverts and the transaction is
still included. An EIP-7702 authority is named only when execution would apply its
authorization at the head: on its current nonce, over no code but a delegation.

Fees are the gas limit times the fee cap, plus the L1 data fee and the operator fee. `Head`
reads their parameters from the L1 block predeploy the way execution does (`Head::read`), or
takes them from the block's L1 info transaction, which is what that predeploy holds once the
block executed (`Head::from_l1_info`). It exposes them as the pool's `Prices` and each
transaction's L1 size units, so the pool prices every pooled transaction on the current
parameters.

A checked transaction is a `PooledTx`: the transaction, its raw bytes and validity data, with
what the builder needs computed once here: its sender, the account that pays its gas (its
sponsor, or else its sender), and its estimated compressed size.

Validity predicates (balance, nonce, masked storage, block number) become pool conditions. A
storage mask must be one run of whole bytes, as compilers lay out storage. Predicates must expire (`Validity::check_expiry`): one
bounds the block number from above, and the tightest bound is neither before the next block
nor more than `Validity::MAX_EXPIRY_SECS` (60 s) of blocks after it; any other bound is final.
How many predicates a transaction carries is the builder RPC's bound. The sender's EIP-712 signature over the predicates is
enforced per `ValiditySignatureMode`.

## Testing

`cargo test -p base-mempool-check --features test-utils` runs the unit tests and
`tests/check.rs`, which covers every transaction type and every refusal against a
`test_utils::MemoryState`, and checks that the pool's cost of each transaction equals what
execution charges.
