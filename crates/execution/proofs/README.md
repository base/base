# `base-proofs-extension`

Proofs history extension for Base node. Enables on-disk storage and retrieval of historical Merkle proofs for state verification.

## Overview

This extension provides the infrastructure for maintaining a historical record of Merkle proofs, allowing clients to verify the state of the blockchain at any point within the configured retention window. It extends the node with an Execution Extension (`ExEx`) and additional RPC methods for proof retrieval.

## Features

- **On-disk proofs storage**: Uses `RocksDB` for efficient storage of historical proofs
- **Configurable retention window**: Set how far back proofs are retained
- **Automatic pruning**: Periodically removes old proofs beyond the retention window
- **Proof verification**: Optionally verify stored proofs at configurable intervals
- **Metrics reporting**: Tracks storage size and performance metrics
- **Extended RPC API**: Adds `eth_getProof` and debug endpoints for proof retrieval

## Configuration

The extension is configured through `RollupArgs`:

- `proofs_history`: Enable/disable proofs history
- `proofs_history_storage_path`: Path to a `RocksDB` proofs directory
- `proofs_history_db`: Storage backend; `rocksdb` is the only supported value
- `proofs_history_window`: Number of blocks to retain proofs for
- `proofs_history_prune_interval`: How often to prune old proofs
- `proofs_history_verification_interval`: How often to verify stored proofs

## Upgrading a proofs node

`RocksDB` is the only supported proofs-history backend. Existing `RocksDB` directories can keep
using the same path. The backend flag is optional; `--proofs-history.db rocksdb` and the
`v2` alias still work. Remove explicit `mdbx` selections and MDBX proofs tuning flags.
The main execution MDBX database is unchanged.

If your proofs directory contains MDBX data, leave it intact. Choose a separate empty
proofs directory, run `base-reth-node proofs init --proofs-history.storage-path <new-path>`
with the node's usual chain and execution datadir flags, then use that same proofs path for
the node and `proofs prune` and `proofs unwind`. Set `RETH_HISTORICAL_PROOFS_STORAGE_PATH`
to the new path if you use the container entrypoint. The new store initializes from the
execution chain state; it does not import the old history. Proofs older than the new
store's initial block are not available from it.

## Usage

The extension is installed as part of the node builder and automatically:

1. Captures proofs during block execution
2. Stores them in the configured `RocksDB` database
3. Serves proof requests via extended RPC methods
4. Prunes old proofs based on the retention window
5. Reports metrics for monitoring storage and performance

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
