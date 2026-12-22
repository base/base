# `base-execution-rpc`

RPC extensions for the Base execution node.

## Overview

Provides JSON-RPC API implementations for Base chains, including the full Ethereum API
(`BaseEthApi`), the Engine API (`BaseEngineApi`), debug, miner, sequencer, and witness endpoints.
`BasePublicPoolApi` serves the `eth` and `txpool` methods that list the transaction pool, leaving
out private validity transactions. Also includes `SequencerClient` for forwarding transactions to the sequencer and error types for
Base-specific RPC failures.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-execution-rpc = { workspace = true }
```

```rust,ignore
use base_execution_rpc::{BaseEthApiBuilder, SequencerClient};

let eth_api = BaseEthApiBuilder::new()
    .with_sequencer(SequencerClient::new(sequencer_url))
    .build(ctx)?;
```

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
