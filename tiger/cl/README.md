# base-tiger-cl

The tiger consensus layer (CL): a Base consensus node embedded in the `tiger` binary, so one
process is a complete Base node. It derives the safe chain from L1 (calldata and blobs), follows
unsafe blocks over the Base mainnet libp2p gossip network, serves the node RPC methods
(`optimism_syncStatus`, `optimism_outputAtBlock`, `optimism_rollupConfig`, ...), and drives
tiger's execution layer in-process through the `Engine` trait, with no HTTP or JWT on that path.
Its behavior is base-consensus's (base/base `crates/consensus/*`, `bin/consensus`).

The node package (`base-tiger`) depends on this crate and implements `Engine` for its `Node`;
this crate never depends on the node package.

## L1 access and derivation

- `src/http.rs`: a minimal HTTP/1.1 client (plain or rustls, keep-alive pool, per-request
  deadline), copied from the node package's upstream client and simplified.
- `src/l1/`: `L1Client` for the L1 execution JSON-RPC (blocks by number, label or hash,
  receipts, logs, batches) and the beacon API (`Beacon`: genesis, spec, and blobs from
  `/eth/v1/beacon/blobs/{slot}`, the endpoint base-consensus uses after PeerDAS, each blob
  checked against its versioned hash with c-kzg). `Prefetcher` reads finalized L1 blocks,
  receipts and batch inbox blobs ahead of the pipeline on background threads, in batched calls,
  within a bounded window; providers serve from it only what the RPC would answer the same way.
  At the chain tip the L1 head extends the window past finalized: those blocks are served by hash
  only, so a new block's receipts, transactions and blobs arrive in one batch and one beacon call
  while the pipeline reads its header. Blob commitments are computed on one thread per blob.
- `src/derive/`: the providers with base-consensus's semantics (caches, confirmation depth,
  error-to-reset mapping) and `Derivation`, the `base-consensus-derive` pipeline built as
  base-consensus's `OnlinePipeline`, polled to completion by `block_on`. `mainnet_replay`
  (ignored, needs the network) derives real Base mainnet blocks and compares them with the chain;
  `mainnet_driver_replay` runs them through the driver on an EL holding the real chain, and
  `tip_blob_latency` times the tip path on the latest L1 blocks.

## Node RPC

The node RPC (`src/rpc`, `serve`) answers as base-consensus's RPC actor does for a validator:
`healthz`, the `optimism_*` methods, the `opp2p_*` methods (from the libp2p transport's status
snapshot and gate, or as base-consensus answers them over tp2p when libp2p is off), and with
`--rpc.enable-admin` the `admin_*` methods. Methods it does not serve answer -32601, or go to
`--rpc.execution-forwarding-endpoint` (`http://` or `https://`, verified against the Mozilla
roots) when set. Envelopes, error codes and messages, and HTTP statuses match jsonrpsee 0.26 as
base-consensus configures it: the request types are copied from `jsonrpsee-types`, and the server
is checked against a live base-consensus byte for byte. Not served yet: `base_upgradeReadiness`,
which needs the L1 upgrade signal. `tiger cl dump` prints the safe-head DB for the CL fuzzer.

## Known gaps

- L1 upgrade signal (`crates/utilities/upgrade-signal`): `--upgrade-signal.mode metrics-only`
  (the default) runs the built-in upgrade schedule, and its flags are accepted and do nothing.
  `startup-apply` reads the L1 ProtocolVersions schedule (`src/upgrade_signal.rs`) once before
  the CL and EL start, with the fail-closed startup checks, and applies it to the EL's genesis
  chain spec and then to the rollup config, logging every change. `runtime-admin`, which
  re-applies the schedule live and serves `admin_refreshUpgradeSignal`, is not implemented and
  refuses to start; neither is `base_upgradeReadiness`.
