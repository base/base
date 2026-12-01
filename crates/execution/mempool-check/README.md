# `base-mempool-check`

The check of the Base mempool: transaction validation that turns a submitted transaction into
the facts the pool admits (`Checked`), or refuses it for good (`Invalid`), by reading state at
one head.

## Overview

`Check::check` takes a `Submission` (the EIP-2718 bytes, the validity predicates sent with it,
and the sender when a trusted node forwards it), a `Head` and the `State` at that head. It is a
pure function of these inputs, holds no pool state and takes no lock, so any number of checks
run in parallel. It does not depend on reth: a node provides the three reads of `State`
(account, code, storage).

The work is ordered from cheap to expensive: the encoded size is bounded before decoding, the
predicate count before converting them, every stateless rule runs before a signature is
recovered, and state is read last. The result carries the head it read at and every value it
read, so the pool decides readiness, funding, base fee and expiry on its own current values;
the check refuses only what no later block can include.

Each transaction type reduces to the pool's five properties:

| | Legacy, EIP-2930, EIP-1559, EIP-7702 | Base transaction (`0x79`) |
| --- | --- | --- |
| Slot | account nonce | 2D nonce `(key, sequence)`, or the one-time id of a nonce-free transaction |
| Charges | sender: fees and value; EIP-7702 authorities named | payer: fees on gas plus payer authentication; sender: coinbase tip and call values |
| Window | none | `valid_after` to `valid_before`, inclusive, exclusive when nonce-free |
| Conditions | validity predicates | validity predicates |

Fees are the gas limit times the fee cap, plus the L1 data fee and the operator fee. `Head`
reads their parameters from the L1 block predeploy the way execution does, and exposes them as
the pool's `Prices` and each transaction's L1 size units, so the pool prices every pooled
transaction on the current parameters.

Validity predicates (balance, nonce, masked storage, block number) become pool conditions. A
storage mask must be one run of bits. The sender's EIP-712 signature over the predicates is
enforced per `SignatureMode`.

## Testing

`cargo test -p base-mempool-check --features test-utils` runs the unit tests and
`tests/check.rs`, which covers every transaction type and every refusal against a
`test_utils::MemoryState`, and checks that the pool's cost of each transaction equals what
execution charges.
