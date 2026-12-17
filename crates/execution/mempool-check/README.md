# `base-mempool-check`

The check of the Base mempool: transaction validation that turns a submitted transaction into
the facts the pool admits (`Checked`), or refuses it, by reading state at one head. A refusal
(`CheckRefusal`) names the rule broken and the values that broke it: the encoding, the chain id,
a nonce below its sequence's next one, gas above a cap or the head's block gas limit, a fork not
active yet, a predicate expiry that has passed or ends too far after the head, an account that
cannot pay, and so on. It states what is true of the bytes at that head, not whether a later head
accepts them. A failed state read (`CheckError::State`) is not a refusal: it says nothing about
the transaction. Each refusal's message is the phrase wallets and the Ethereum JSON-RPC API use
for its rule, where there is one (`nonce too low`, `insufficient funds for gas * price + value`,
`intrinsic gas too low`, ...).

## Overview

`Check::check` takes a `Submission` (the EIP-2718 bytes, the validity predicates sent with it,
and the sender when a trusted node forwards it), a `Head` and the `State` at that head. It is a
pure function of these inputs, holds no pool state and takes no lock, so any number of checks
run in parallel. It does not depend on reth: a node provides the three reads of `State`
(account, code, storage).

The work is ordered from cheap to expensive. `Check::shape` is the part that needs neither a
head nor state: the encoded size is bounded before decoding, the predicates are converted, then
the chain id and the other stateless rules of the type, and last the
signatures of the sender, the payer and the predicates. `check` runs it first, then the rules
of the head (the predicates' expiry, forks, gas, DA footprint), then reads state. A node in front of the pool calls
`shape` alone to refuse what every pool would refuse, without a head. A nonce below the
sender's account nonce is refused (`CheckRefusal::NonceTooLow`) as soon as the sender is
read, as the pool would, so a flood of used nonces costs the check workers, not the pool's
single writer. An account the
transaction charges that cannot pay for it alone at the head is refused
(`CheckRefusal::InsufficientFunds`), before the transaction reaches the pool and before the
subjects of its predicates are read, so one nobody pays for costs its accounts' reads only. An
expired predicate is refused before that, with the other rules of the head. The
result carries
the head it read at and every value it read, so the pool decides readiness, funding, base fee
and expiry on its own current values; the check refuses only what no later block can include.

Each transaction type reduces to what the pool reads of it: its facts, and through
`Conditional` its window and predicates:

| | Legacy, EIP-2930, EIP-1559, EIP-7702 | Base transaction (`0x79`) |
| --- | --- | --- |
| Replay slot | account nonce | account nonce (key zero), a nonce channel for keys between zero and the maximum (exclusive), or the one-time id of a nonceless transaction (maximum key) |
| Charges | sender: fees and value | payer: fees on gas plus payer authentication; sender: coinbase tip |
| Window | none | `valid_after` to `valid_before`, inclusive, exclusive when nonceless |
| Predicates | validity predicates | validity predicates |

Each account is charged what execution takes from it before running the transaction. An
Ethereum transaction's value is part of that (the protocol checks it up front); the calls of a
Base transaction are not, since a call the sender cannot fund reverts and the transaction is
still included. An EIP-7702 authority is not named: the transaction only touches it, and the
block that lands the transaction updates the authority's own transactions.

Fees are the gas limit times the max fee, plus the L1 data fee and the operator fee. `Head`
takes their parameters from the block's L1 info transaction, which is what the L1 block
predeploy holds once the block executed (`Head::from_l1_info`); tests read them from the
predeploy the way execution does (`Head::read`, with `test-utils`) to check that both agree. It exposes them as the pool's `Prices` and each
transaction's L1 size units, so the pool prices every pooled transaction on the current
parameters.

A checked transaction is a `PooledTx`: the transaction, its raw bytes, its predicates as the
pool reads them and the signature over them, with what the builder needs computed once here:
its sender, the account that pays its gas (its payer, or else its sender), and its estimated
compressed size. It holds its predicates once: the pool derives its conditions from them
(`Conditional`), and the submitted form is derived back from them (`PooledTx::validity`).

The check converts each `SubmittedPredicate` to the pool's `Predicate` after validating its
storage mask and value, if present. The pool derives conditions from these predicates. A
storage mask must be one run of whole bytes, as compilers lay out storage. Predicates must expire (`Validity::check_expiry`): one
bounds the block number from above, and the tightest bound is neither before the next block
nor more than `Validity::MAX_EXPIRY_SECS` (60 s) of blocks after it. Each refusal of a
predicate (`ValidityError`) names its position and, for an expiry, the last block it can hold at.
How many predicates a transaction carries is the replica RPC's bound. The sender's EIP-712 signature over the predicates is
enforced per `ValiditySignatureMode`.
