# `base-common-consensus`

Base chain consensus interface.

## Overview

Contains constants, types, and functions for implementing Base EL consensus and communication.
Includes an extended `BaseTxEnvelope` type with deposit transactions, and receipts containing
chain-specific fields (`deposit_nonce` + `deposit_receipt_version`). Types in this crate
correspond to `alloy-consensus` types that were modified from the base Ethereum protocol for
the Base protocol.

For consensus types that are not modified by Base, the `alloy-consensus` types should be used
instead.

## Frame transactions

The Hegotá devnet-0 format uses EIP-2718 type `0x06` with RLP, an explicit sender,
and proofs inside frames rather than an outer signature. Decoding does not authorize
the sender. Zenith gates execution and pool admission; blob frames are unsupported.
The transaction ID commits to the signing digest and witness, while the transaction
trie commits to the encoded bytes. Read `TxReceipt::logs()` for flattened logs or
`as_eip8141()` for the payer and per-frame outcomes.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-common-consensus = { workspace = true }
```

```rust,ignore
use base_common_consensus::{BaseReceiptEnvelope, BaseTxEnvelope};
```

## Provenance

Much of this code was ported from [reth-primitives] as part of ongoing alloy migrations, and originally from [op-alloy].

[reth-primitives]: https://github.com/paradigmxyz/reth/tree/main/crates/primitives
[op-alloy]: https://github.com/alloy-rs/op-alloy

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
