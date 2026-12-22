# `base-proof-tee-nitro-host`

Host-side TEE proving backend for AWS Nitro Enclaves.

## Overview

Provides the host-side (parent instance) components of the TEE proving pipeline.
Depends on `base-proof-tee-nitro-enclave` for enclave types and the Enclave link
client (`EnclaveClient`).

In production the host reaches each enclave over vsock. In local development
mode the enclave server runs in-process behind the same Enclave link, without
vsock or NSM hardware.

## Modules

| Module | Description |
|---|---|
| `host` | `NitroHost` — wires shared worker discovery/submit onto the Nitro enclave pool |
| `server` | `NitroProverServer` — JSON-RPC server (`enclave_*`) |
| `pool` | `NitroEnclavePool` — reusable enclave selection, concurrency, and registration guard |
| `proof_generator` | Claimed-job handler that proves via the enclave pool and submits through `base-proof-worker` |
| `backend` | `NitroBackend` — `ProverBackend` impl dispatching to the enclave through `EnclaveClient` |
| `stats` | `EnclaveStatsReporter`, `EnclaveStatsTarget`, `AfterProveReport` — periodic and post-prove enclave memory/job telemetry |
| `metrics` | `NitroHostMetrics` — Prometheus gauges and error counters for enclave stats |

## Usage

```toml
[dependencies]
base-proof-tee-nitro-host = { workspace = true }
```

## Enclave telemetry

`NitroHost` polls every configured enclave concurrently on startup and every 30s (`DEFAULT_ENCLAVE_STATS_INTERVAL`) via `EnclaveClient::stats`, and `NitroBackend` dispatches a bounded post-prove poll after each enclave proof attempt. Snapshots are emitted as structured `enclave stats` logs (with `enclave_index` and vsock `cid`) and exported as `base_proof_tee_nitro_host` Prometheus gauges when the `metrics` feature is enabled.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
