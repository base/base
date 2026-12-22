# `base-reth-cli`

Reth-specific CLI utilities for Base execution layer binaries.

## Overview

- **`init_reth!`**: Initializes Reth's global version metadata for P2P identification and logging.
- **`init_engine!`**: Sets Reth engine persistence defaults sized for 200ms blocks.
- **`init_rpc!`**: Makes the HTTP RPC server decode zstd-compressed request bodies by default
  (`--http.decompression zstd`), so transaction forwarders can send them.
- **`init_keccak_cache!`**: Sizes `alloy-primitives`'s global Keccak-256 cache to 524,288 entries (~64 `MiB`) by default, overridable via `BASE_KECCAK_CACHE_ENTRIES` (must be a power of two >= 4).
- **Snapshot manifests**: Provides the Base-owned archive generator shared by the execution node's
  `snapshot-manifest` command and the snapshotter sidecar. Existing archives can be reused without
  recompression after verifying their uncompressed BLAKE3 hashes.

## Usage

```toml
[dependencies]
base-reth-cli = { git = "https://github.com/base/base" }

[build-dependencies]
reth-node-version-build = { git = "https://github.com/paradigmxyz/reth" }
```

Binaries calling `init_reth!()` must include a `build.rs` that invokes
`reth_node_version_build::emit_version_metadata()` so the compile-time version environment
variables are populated.

```rust,ignore
// build.rs
fn main() -> Result<(), Box<dyn std::error::Error>> {
    reth_node_version_build::emit_version_metadata()
}
```

```rust,ignore
fn main() {
    base_reth_cli::init_keccak_cache!();
    base_reth_cli::init_reth!();
    base_reth_cli::init_snapshots!();
    base_reth_cli::init_engine!();
    base_reth_cli::init_rpc!();
}
```

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
