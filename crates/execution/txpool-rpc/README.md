# `base-txpool-rpc`

Transaction pool RPC APIs for Base.

Provides RPC endpoints for submitting transactions, querying transaction status, and managing the
transaction pool.

## Overview

Exposes JSON-RPC APIs for transaction pool administration and transaction lifecycle tracking.
`AdminTxPoolApiImpl` provides admin-level pool management, while `TransactionStatusApiImpl`
allows clients to query the current status of individual transactions by hash. The separate
`SendRawTransactionValidityExtension` registers local ingress through
`base_sendRawTransactionValidity` on forwarding ingress nodes and builders. Typed
validity predicates and their optional `validity_signature` are preserved in the pool and
while forwarding to builders. The endpoint is registered at startup. Use one shared
`--validity-signature-mode off|verify-if-present|required` option on ingress and builders.
It defaults to `off`, accepting unsigned or signed submissions without signature verification
and preserving supplied signatures for forwarding. Deploy `verify-if-present` fleet-wide
to accept unsigned submissions while checking all supplied signatures at raw ingress, migrate clients,
then enable `required` to reject unsigned predicates. Neither `off` nor optional verification
protects against signature stripping and unsigned resubmission.
The trusted `base_insertValidatedTransaction` endpoint checks signature presence only;
it does not re-verify signatures. Protection requires every forwarding ingress node
and each builder's raw ingress to run `required`, builders to require signatures on
insert, and the insert endpoint to be restricted to trusted forwarders. A `required`
builder receiving from an `off` forwarder still accepts invalid supplied signatures.
Predicates are enforced during block construction; an unsatisfied transaction is deferred
and an expired one is evicted. Regular RPC nodes with a configured sequencer URL proxy
the complete sidecar and upstream error response instead of admitting it locally.
See the [wallet signing contract](../txpool/README.md#signed-validity-predicates) for
EIP-712 types, signature encoding, rollout requirements, and security limitations.

On a node that runs the new mempool `on` (`TxPoolRpcConfig::mempool`), the node's own pool is
closed, so `MempoolReads` serves the reads that need a pool from the mempool instead, replacing
reth's methods. `eth_getTransactionCount` at `pending` is the account's nonce at the latest
block plus its pooled transactions that follow it without a gap; a nonce-free Base transaction
takes no nonce and does not count. `eth_getTransactionByHash` reads a mined transaction from its
block, and otherwise a pooled one, pending. `base_transactionStatus` is `Known` while the
mempool holds the transaction. Other block tags are answered as reth does.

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
