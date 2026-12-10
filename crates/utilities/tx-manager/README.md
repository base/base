# `base-tx-manager`

<a href="https://github.com/base/base/actions/workflows/ci.yml"><img src="https://github.com/base/base/actions/workflows/ci.yml/badge.svg?label=ci" alt="CI"></a>
<a href="https://github.com/base/base/blob/main/LICENSE"><img src="https://img.shields.io/badge/License-MIT-d1d1f6.svg?label=license&labelColor=2a2f35" alt="MIT License"></a>

Transaction lifecycle management for Base onchain components.

## Overview

Manages the full lifecycle of EIP-1559 and EIP-4844 blob transactions: fee
estimation, construction, signing, submission, fee bumping, and receipt
confirmation.

### Core types

- **`TxManager`** — trait defining the public API (`send`, `send_async`, `sender_address`).
- **`SimpleTxManager`** — default `TxManager` implementation. Handles gas estimation,
  nonce management, signing, submission with fee bumps, and receipt polling.
- **`NonceMode`** — how a manager's sends pick a nonce: `Latest` (default), `Pending`, or
  `ReplacePending`, which replaces a transaction a timed-out send left pending at the nonce,
  within the fee ceiling of `FeeCalculator::check_hard_limit`. Set it with
  `SimpleTxManager::with_nonce_mode` before cloning the manager; clones copy it.
- **`TxCandidate`** — input to the send pipeline (calldata, recipient, gas limit, value,
  optional blobs).
- **`PreparedTx`** — signed transaction bytes, canonical hash, and the fees, gas limit,
  nonce, and sidecar that were applied.
- **`ConfirmedTx`** — receipt confirmed to the required depth, with the timestamp of the
  block that includes it.

### Fee calculation

- **`FeeCalculator`** — pure arithmetic for EIP-1559/EIP-4844 fee caps, replacement
  thresholds, fee bumps, and fee limit enforcement.
- **`GasPriceCaps`** — intermediate fee estimates of a regular transaction, passed between
  estimation and construction.
- **`FeeOverride`** — optional per-field fee and gas-limit overrides applied as a floor.
- **`BlobFeePolicy`** — prices blob transactions (see [Blob fee policy](#blob-fee-policy)).
- **`BumpedFees`** — result of a fee bump calculation.

### Error handling

- **`TxManagerError`** — error variants categorized as critical (non-retryable),
  fee/replacement (retryable via fee bumps), or infrastructure (transient/retryable).
  `NonceTooHigh` is transient because concurrent publications can reach RPC
  backends out of order; the same signed transaction is retried.
  `NoAnswer` means a publish timed out or failed in transport after the request may
  have reached the node.
- **`RpcErrorClassifier`** — classifies alloy `TransportError`s into `TxManagerError` variants,
  and tells with `is_unanswered` whether a failed request may have reached the node.
- **`RevertDisplay`** — display wrapper for decoded revert reasons.
- **`TxManagerResult<T>`** — result type alias.

### Nonce management

- **`NonceManager`** — lazy-initialized nonce cache with mutex-guarded allocation.
- **`NonceGuard`** — RAII guard holding a reserved nonce; drop consumes it, or
  call `rollback()` on failure to return it for reuse.
- **`NonceRollbackGuard`** — RAII wrapper via `NonceGuard::rollback_on_drop()` that rolls back
  the reserved nonce on drop unless explicitly committed with `commit()`.
- **`UnpublishedNonceGuard`** — synchronous drop guard used by `send_tx` to queue an unpublished
  nonce for reuse if a send future is dropped mid-flight.
- **`NonceState`** — snapshot of the current nonce state.


### Send state

- **`SendState`** — state machine tracking mined hashes, nonce errors, fee bumps,
  mempool deadlines, and monotonic nonce occupancy to decide whether to retry, bump,
  abort, or return a reserved nonce. A publish that got no answer counts as published:
  the send follows that transaction like an accepted one, polls its receipt, replaces it
  in its fee bumps, and never hands its nonce to another send. Nonce occupancy is tracked
  separately from `has_published` and fails closed: `can_return_nonce()` returns `false`
  while any publish attempt is in flight or after any publish, dropped `PublishGuard`, or
  nonce-occupying error (`NonceTooLow`, `AlreadyKnown`, `ReplacementUnderpriced`,
  `NoAnswer`).
- **`PublishGuard`** — RAII guard created by `SendState::begin_publish` for an in-flight
  broadcast. Keeps `can_return_nonce()` returning `false` while held (or leaked), and
  atomically marks the nonce as permanently occupied on drop unless `disarm()` is called
  after a definitive non-occupying rejection.
- **`SendHandle`** — future returned by `send_async` that resolves to a `SendResponse`.
- **`SendResponse`** — type alias for `TxManagerResult<TransactionReceipt>`.

### Blob support

- **`BlobTxBuilder`** — builds EIP-7594 cell-proof sidecars from raw blobs.
- **`MAX_BLOBS_PER_TX`** — maximum blobs per transaction (Fusaka limit).

### Config types

- **`TxManagerConfig`** — validated runtime configuration with public fields.
- **`ConfigError`** — validation error for out-of-range or invalid config values.
- **`GweiParser`** — converts decimal gwei strings to `u128` wei.
- **`define_tx_manager_cli!`** — macro that generates a `TxManagerCli` clap struct with
  env var fallbacks and `TryFrom<TxManagerCli> for TxManagerConfig`.
- **`define_signer_cli!`** — macro that generates a signer CLI struct.
- **`SignerConfig`** — describes wallet construction (local `PrivateKeySigner` or remote
  signer endpoint).

### Metrics

- **`TxMetrics`** — trait for transaction metrics collection.
- **`BaseTxMetrics`** — production implementation backed by the `metrics` crate.
- **`NoopTxMetrics`** — no-op implementation for tests.
- **`TxManagerMetrics`** — raw metrics struct generated by `define_metrics!`.

## Blob fee policy

Blob (EIP-4844) transactions are not priced from the priority fee the L1 node suggests,
and the fee limit (`fee_limit_multiplier`, `fee_limit_threshold`), `min_tip_cap` and
`min_basefee` do not apply to them. `BlobFeePolicy` carries `p`, the
`max_priority_fee_per_gas` per blob of the next blob transaction, from one blob
transaction to the next. `p` starts at `max_priority_fee_per_gas_per_blob_lower_bound`.

```text
Sending a tx with n blobs:
  max_priority_fee_per_gas = p × n
  max_fee_per_gas          = max_priority_fee_per_gas + 2 × base_fee
  max_fee_per_blob_gas     = 2 × blob_base_fee

Replacing it:
  max_priority_fee_per_gas = max(2 × previous value, p × n)
  max_fee_per_gas          = max(2 × previous value, max_priority_fee_per_gas + 2 × base_fee)
  max_fee_per_blob_gas     = max(2 × previous value, 2 × blob_base_fee)
  once published: p        = max(p, max_priority_fee_per_gas / n)

When it lands:
  p = max(lower_bound, decay_percent / 100 × max_priority_fee_per_gas / n)
```

`decay_percent` is `max_priority_fee_per_gas_per_blob_decay_percent`, 90 by default and at
most 100. A lower value brings `p` back down faster after a fee spike.

A blob transaction is replaced when it is not included after `resubmission_timeout`, or
right away when the node refuses it for its fees. After an RPC error or no answer, such
as a network error, the same signed transaction is sent again every `publish_retry_delay`,
up to `publish_max_retries` times, without raising any fee. Once a publish got no answer,
that transaction is followed as published even if no resend is accepted, and a fee refusal
no longer replaces it right away. Doubling every fee is the minimum L1
nodes accept to replace a blob transaction, so a transaction whose doubled
`max_priority_fee_per_gas` would pass `max_priority_fee_per_gas_per_blob_upper_bound × n`
is not replaced any more: it stays at its last fees, and is sent again as it is at each
`resubmission_timeout`, in case it never reached a mempool or was dropped from it. A fee override above that bound
is refused with `FeeLimitExceeded`. The bounds apply to
`max_priority_fee_per_gas` only: `max_fee_per_gas` and `max_fee_per_blob_gas` follow the
doubling and L1 prices without a limit. `p` lives in memory, is shared by clones of the
manager, and starts again from the lower bound after a restart.

## Error Classification

`TxManagerError` variants are classified to let the send loop decide whether to retry,
bump fees, or abort. Use `is_retryable()` and `is_already_known()` to branch:

```rust,ignore
use base_tx_manager::{RpcErrorClassifier, TxManagerError};

fn handle_rpc_error(transport_err: &alloy_transport::TransportError) {
    let err = RpcErrorClassifier::classify_rpc_error(transport_err);
    if err.is_already_known() {
        // Transaction is already in the mempool — treat as published.
    } else if err.is_retryable() {
        // Fee/replacement errors and transient infrastructure errors — retry with backoff.
    } else {
        // Critical errors (nonce conflicts, insufficient funds, reverts) — abort.
    }
}
```

## Configuration

`TxManagerConfig` can be constructed directly and validated via `validate()`, or
converted from a macro-generated `TxManagerCli` via `TryFrom`.

### CLI parsing

```rust,ignore
use base_tx_manager::TxManagerConfig;

base_tx_manager::define_tx_manager_cli!("BASE_TX_MANAGER");

let cli = TxManagerCli::try_parse().unwrap();
let config = TxManagerConfig::try_from(cli)?;
```

### Custom env var prefix

```rust,ignore
base_tx_manager::define_tx_manager_cli!("BASE_CHALLENGER_TX_MANAGER");

#[derive(clap::Parser)]
struct Cli {
    #[command(flatten)]
    tx: TxManagerCli,
}

let config = TxManagerConfig::try_from(cli.tx)?;
```

> **Note:** Consumer crates must add `clap` (with `derive` + `env` features) and
> `humantime` to their own `Cargo.toml`.

## Usage

```toml
[dependencies]
base-tx-manager = { git = "https://github.com/base/base" }
```

```rust,ignore
use std::sync::Arc;

use alloy_primitives::{bytes, Address, U256};
use alloy_provider::RootProvider;
use alloy_signer_local::PrivateKeySigner;
use base_tx_manager::{
    BaseTxMetrics, SignerConfig, SimpleTxManager, TxCandidate, TxManagerConfig,
};

let provider = RootProvider::new_http("http://localhost:8545".parse()?);
let signer_config = SignerConfig::local("0x0101010101010101010101010101010101010101010101010101010101010101".parse::<PrivateKeySigner>()?);
let config = TxManagerConfig::default();
let metrics = Arc::new(BaseTxMetrics::new("my_service"));
let manager = SimpleTxManager::new(provider, signer_config, config, 1, metrics).await?;

// Build a regular (type-2) transaction candidate.
let candidate = TxCandidate {
    tx_data: bytes!("deadbeef"),
    to: Some(Address::ZERO),
    gas_limit: 21_000,
    value: U256::from(1_000),
    ..Default::default()
};

// Construct and sign with automatic retry on transient errors.
let prepared = manager.prepare(&candidate, None).await?;
let raw_tx = prepared.raw_tx;

// Or use craft_tx() for a single attempt without retry.
let prepared = manager.craft_tx(&candidate, None).await?;
```

## License

[MIT License](https://github.com/base/base/blob/main/LICENSE)
