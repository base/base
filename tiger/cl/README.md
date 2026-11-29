# base-tiger-cl

The tiger consensus layer (CL): a Base consensus node embedded in the `tiger` binary, so one
process is a complete Base node. It derives the safe chain from L1 (calldata and blobs), follows
unsafe blocks over the Base mainnet libp2p gossip network, serves the node RPC methods
(`optimism_syncStatus`, `optimism_outputAtBlock`, `optimism_rollupConfig`, ...), and drives
tiger's execution layer in-process through the `Engine` trait, with no HTTP or JWT on that path.
Its behavior is base-consensus's (base/base `crates/consensus/*`, `bin/consensus`).

The node package (`base-tiger`) depends on this crate and implements `Engine` for its `Node`;
this crate never depends on the node package.

## Driver and engine

- `src/node.rs` (`run`) starts the CL: it resolves the unsafe block signer from L1, starts gossip,
  the node RPC, the L1 watcher (`src/l1_watcher.rs`: head every 4 s, safe and finalized at the
  finality poll interval, verifier confirmations, signer updates from system config logs) and the
  driver thread. A fatal driver error stops the process, as it stops base-consensus.
- `src/driver.rs` runs base-consensus's engine processor (validator mode) and derivation actor
  on one thread. Where base-consensus passes messages between the two over channels, the driver
  keeps the derivation actor's inbox as a queue and applies both sides in channel order, so a run
  is deterministic and the CL fuzz adapter can drive it op by op.
- `src/engine_driver.rs` ports the engine tasks: insert, consolidate (with
  `src/attributes_match.rs`), build and seal with the Holocene deposits-only retry, finalize, the
  forkchoice synchronize, the reset walk-back (`find_starting_forkchoice`), and the task error
  severities. An unsafe payload that does not decode into a block is logged and dropped.
- `src/derivation_actor.rs`: the derivation state machine and the L2 finalizer. As in
  base-consensus, a validator starts deriving only after a forkchoice update returns `VALID`,
  which in practice is the first gossip block.
- `src/safedb.rs`: the safe-head database (`--safedb.path`), an append-only, fsynced log that
  drops a torn tail on open. A reset cuts at the first entry from the reset head's L1 origin
  whose L2 block is at or above the head and records the head at its origin; a restart resets on
  both the pipeline reset and EL sync completion with the same head, and the repeat is skipped.
- `src/upgrade_signal.rs`: `--upgrade-signal.mode startup-apply` (see Known gaps).

## Gossip

`src/gossip/` validates unsafe blocks with base-consensus's `BlockHandler` rules and gossipsub
message ids, over two transports bridged by a hub: libp2p (the default, `--p2p.*`) and tp2p
(`--p2p.tp2p off|both|only`). `src/libp2p/` is an in-tree subset of what Base's network uses:
TCP, multistream-select 1.0, noise XX, yamux, identify, ping, a sans-IO port of rust-libp2p's
gossipsub v1.2 with base-consensus's mesh parameters and peer scoring, discv5 from
`base-tiger-net` with the `opstack` ENR and chain filter, and base-consensus's connection limits
and key loading. It runs on std threads. With `--p2p.no-discovery` tiger does not start discv5.

## Performance

Measured on Base mainnet unless noted.

| | tiger | base-consensus |
| --- | --- | --- |
| Derivation pipeline, same 2,000 blocks and caching proxies | 76 µs/block (prefetch, in-process L2, seeding) | 1,794 µs/block |
| Same, configured like base-consensus (no prefetch, L2 over HTTP) | 1,827 µs/block | 1,794 µs/block |
| Driver replay, 5,000 blocks, end to end | 3,132 blocks/s | (no comparable harness) |
| Reset to first attributes | 4.6 s | 9.7 s |
| Batcher L1 block, header to validated blobs (publicnode) | median ~800 ms | ~1,420 ms (serial reads) |
| Gossip arrival to import, steady state (eagle, 999 blocks) | median −0.05 s, p99 0.77 s (eagle's clock ~50 ms behind block time) | follow mode on that host: median 0.46 s |
| Import, same devnet gossip mesh | median 0.6 ms earlier | base-consensus over HTTP and JWT |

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
is checked against a live base-consensus byte for byte. Not served: `base_upgradeReadiness`
(see Known gaps). `tiger cl dump` prints the safe-head DB for the CL fuzzer.

## Known gaps

- L1 upgrade signal (`crates/utilities/upgrade-signal`): `--upgrade-signal.mode metrics-only`
  (the default) runs the built-in upgrade schedule, and its flags are accepted and do nothing.
  `startup-apply` reads the L1 ProtocolVersions schedule (`src/upgrade_signal.rs`) once before
  the CL and EL start, with the fail-closed startup checks, and applies it to the EL's genesis
  chain spec and then to the rollup config, logging every change. `runtime-admin`, which
  re-applies the schedule live and serves `admin_refreshUpgradeSignal`, is not implemented and
  refuses to start; neither is `base_upgradeReadiness`.
