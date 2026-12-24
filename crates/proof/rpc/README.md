# `base-proof-rpc`

<a href="https://github.com/base/base/actions/workflows/ci.yml"><img src="https://github.com/base/base/actions/workflows/ci.yml/badge.svg?label=ci" alt="CI"></a>
<a href="https://github.com/base/base/blob/main/LICENSE"><img src="https://img.shields.io/badge/License-MIT-d1d1f6.svg?label=license&labelColor=2a2f35" alt="MIT License"></a>

Shared RPC client abstractions for Base L1, L2, and rollup node interactions.

## Overview

Provides async client traits and concrete Alloy-backed implementations for:

- **`L1Client`**: Querying Ethereum L1 headers and balances.
- **`L2Client`**: Querying Base L2 headers and account proofs.
- **`RollupClient`**: Querying output roots and sync status from op-node.

Also provides a `MeteredCache` with hit/miss tracking, `RedactingTransport` for origin-only URL
redaction in errors and tracing spans, `RetryingTransport` for read-only HTTP and JSON-RPC retries,
tag-aware latest/finalized block access, and an `RpcError` type for error handling. Rollup response
types such as `L1BlockRef`, `L2BlockRef`, and `SyncStatus` are provided by `base-optimism-rpc`.

`RpcClientConfig::build_retrying_client()` attaches `RetryingTransport` for read-only clients
(`L1Client`, `L2Client`, and `RollupClient`, including `L1Client::provider()` and
`L2Client::provider()`). `RpcClientConfig::build_client()` and `L1Client::build_provider()` stay
non-retrying for transaction submission providers such as `SimpleTxManager`.

These abstractions are used by both [`base-proposer`](../proposer/) and the challenger.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-proof-rpc = { workspace = true }
```

Instantiate the Alloy-backed clients to query L1, L2, and rollup nodes:

```rust,ignore
use alloy_eips::BlockNumberOrTag;
use base_proof_rpc::{L1Client, L1Provider, L2Client, RollupClient, RpcClientConfig};

let l1 = L1Client::new(RpcClientConfig::new(l1_url))?;
let l2 = L2Client::new(RpcClientConfig::new(l2_url))?;
let rollup = RollupClient::new(RpcClientConfig::new(rollup_url))?;

let finalized_header = l1.header_by_number(BlockNumberOrTag::Finalized).await?;
```

## License

[MIT License](https://github.com/base/base/blob/main/LICENSE)
