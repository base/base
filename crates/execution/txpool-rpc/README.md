# `base-txpool-rpc`

Transaction pool RPC APIs for Base.

Provides RPC endpoints for submitting transactions, querying transaction status, and managing the
transaction pool.

## Overview

Exposes JSON-RPC APIs for transaction pool administration and transaction lifecycle tracking.
`AdminTxPoolApiImpl` provides admin-level pool management, while `TransactionStatusApiImpl`
allows clients to query the current status of individual transactions by hash. The separate
`SendRawTransactionValidityExtension` registers local ingress through
`base_sendRawTransactionValidity` on builders. Typed validity predicates and their optional
`validity_signature` are preserved in the pool. The endpoint is registered at startup. Use one
shared `--validity-signature-mode off|verify-if-present|required` option on the ingress and
builders. On builders it defaults to `off`, accepting unsigned or signed submissions without
signature verification and preserving supplied signatures. Deploy `verify-if-present` fleet-wide
to accept unsigned submissions while checking all supplied signatures at raw ingress, migrate clients,
then enable `required` to reject unsigned predicates. Neither `off` nor optional verification
protects against signature stripping and unsigned resubmission.
The trusted `base_insertValidatedTransactionsV2` endpoint checks signature presence only;
it does not re-verify signatures. Protection requires every ingress and each builder's raw
ingress to run `required`, builders to require signatures on insert, and the insert endpoint
to be restricted to the ingress. A `required` builder receiving from an `off` ingress still
accepts invalid supplied signatures.
Predicates are enforced during block construction; an unsatisfied transaction is deferred
and an expired one is evicted. Regular RPC nodes with a configured sequencer URL proxy
the complete sidecar and upstream error response instead of admitting it locally.
See the [wallet signing contract](../mempool-rpc/README.md#signed-validity-predicates) for
EIP-712 types, signature encoding, rollout requirements, and security limitations.

On a node that runs the new mempool `on` (`TxPoolRpcConfig::mempool`), the node's own pool is
closed, so `MempoolReads` serves the reads that need a pool from the mempool instead, replacing
reth's methods. `eth_getTransactionCount` at `pending` is the account's nonce at the latest
block plus its pooled transactions that follow it without a gap; a Base transaction on a nonzero
nonce key takes no account nonce and does not count. With a nonzero third argument, `nonce_key`,
it is the nonce of that Base transaction nonce channel in the state at the requested block, as
on an RPC node, with no pooled transaction counted. `eth_getTransactionByHash` reads a mined transaction from its
block, and otherwise a pooled one, pending. `base_transactionStatus` is `Known` while the
mempool holds the transaction. Other block tags are answered as reth does. `MempoolAdmin` serves
the admin pool operations from the mempool, on the transports that serve the admin module only:
`admin_dropTransaction`, `admin_dropSenderTransactions` and `admin_clearTxpool`, which replaces
reth's. They drop what the mempool holds; a transaction still in its check, or out of the pool
for a recheck, is not dropped. Removal is local. A peer that still holds a copy can return it
on reload. With the mempool off these operations act on the node's own pool.

### Pool-full rejections

When the validity pool is at capacity, `base_sendRawTransactionValidity` rejects a submission
with code `-32003` and a message starting with `txpool is full`. On nodes that enable
`SendRawTransactionValidityConfig::pool_full_diagnosis`, the rest of the message and the
structured `error.data` (`ValidityPoolFullData`) say why: either the fee that would have admitted
the submission, or a blocker that no fee on that transaction can lift.

The diagnosis is off by default because, while it runs, anything that must write the validity pool
waits for it, and block-building nodes cannot spend that time. No binary enables it: the builder
and sequencer binaries keep the bare `txpool is full` error, and RPC nodes proxy the method to their
sequencer.

```json
{
  "code": -32003,
  "message": "txpool is full: minimum priority fee per gas to admit is 1000000001 wei",
  "data": { "reason": "priorityFeeTooLow", "minPriorityFeePerGas": "0x3b9aca01" }
}
```

The `reason` tag and field names are camelCase, and every number is a `0x`-prefixed hex
quantity. Fees are in wei.

| `reason` | Fields | Meaning |
| --- | --- | --- |
| `priorityFeeTooLow` | `minPriorityFeePerGas` | Resubmit with at least this `maxPriorityFeePerGas` and a `maxFeePerGas` that covers it above the base fee. |
| `feeCapTooLow` | `minMaxFeePerGas`, `baseFeePerGas`, `requiredPriorityFeePerGas` | The priority fee is enough, but `maxFeePerGas` (or a legacy `gasPrice`) must reach `minMaxFeePerGas` to pay it at the pending base fee. |
| `coinbaseTipTooLow` | `minCoinbaseTip`, `gasLimit`, `minMaxFeePerGas`, `requiredPriorityFeePerGas` | A Base transaction's coinbase payment is too small for its gas limit. Raise it to `minCoinbaseTip` with a `maxFeePerGas` of at least `minMaxFeePerGas`. |
| `ancestorUnderpriced` | `ancestorPriorityFeePerGas`, `requiredPriorityFeePerGas` | An earlier pooled transaction from the same sender holds the whole lane below the floor. Replace that one. |
| `ancestorFeeCapBelowBaseFee` | `ancestorMaxFeePerGas`, `baseFeePerGas` | An earlier pooled transaction from the same sender cannot pay the pending base fee. Replace that one. |
| `nonceGap` | `expectedNonce`, `txNonce` | The transaction sits behind a missing nonce. Submit `expectedNonce` first. |
| `senderSlotLimitReached` | `maxAccountSlots` | The sender already holds its per-account maximum in the validity pool. |
| `insufficientCapacity` | none | The transaction cannot fit even after every lower-ranked transaction is evicted. |

A fee floor describes the pool at the moment of the rejection. It is not a quote: higher bids can
arrive before the resubmission does. Under the pool's byte cap it is also the floor for a
transaction of the rejected one's size. A resubmission that encodes longer, for instance because
the higher fee needs one more byte, can have to displace one more transaction and meet a higher
floor. A node that proxies to a sequencer returns the sequencer's error unchanged, including
`data`. Builder inserts (`base_insertValidatedTransaction`) do not request the diagnosis and keep
their existing rejection.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-txpool-rpc = { workspace = true }
```

```rust,ignore
use base_txpool_rpc::{
    SendRawTransactionValidityConfig, SendRawTransactionValidityExtension, TxPoolRpcConfig,
    TxPoolRpcExtension,
};

runner.install_ext::<TxPoolRpcExtension>(TxPoolRpcConfig::default());
runner.install_ext::<SendRawTransactionValidityExtension>(
    SendRawTransactionValidityConfig::default(),
);
```

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
