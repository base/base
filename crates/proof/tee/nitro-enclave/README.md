# `base-proof-tee-nitro-enclave`

Nitro Enclave runtime, types, and proving logic.

This crate contains everything that runs **inside** the Nitro Enclave: the
vsock listener, proof-client pipeline, ECDSA signing, NSM access, and
attestation verification. Core proof types (`Proposal`, `ProofJournal`,
`ProofResult`) are re-exported from `base-proof-primitives`.

It also owns both ends of the Enclave link, the request/response hop between
the host and an enclave: the wire messages (`EnclaveRequest`, `EnclaveResponse`),
length-prefixed framing (`Frame`), the host-side `EnclaveClient`, and the
enclave-side `EnclaveHandler`. `EnclaveClient` reaches an enclave over vsock or
an in-process `Server` over an in-memory stream, so both modes share framing,
request limits, timeouts, and error mapping. `EnclaveLinkError` distinguishes
link failures from Enclave rejections (`EnclaveFailure`). See
[`../GLOSSARY.md`](../GLOSSARY.md).

`EnclaveRequest::Stats` queries point-in-time `/proc/meminfo` and `/proc/self/status`
memory counters, active connection counts, and post-decode prove-job counters from the
enclave (`EnclaveStats`).

## Precompile backends

The Nitro host and the enclave both re-execute the blocks they prove, and each
binary chooses its own precompile backends in its own manifest. This crate
enables none, so linking it does not change what a binary runs.

- The host (`bin/prover/nitro-host`) enables the node's native backends
  (libsecp256k1, blst and c-kzg).
- The enclave (`bin/prover/nitro-enclave`) holds the signing key and keeps the
  pure-Rust precompiles. It still links blst through c-kzg to check blob
  commitments.

Both binaries build blst in portable mode, so it selects CPU instructions at run
time instead of probing the build machine. The enclave binary does so through
this crate's `portable` feature, which keeps the enclave image reproducible.

`just check::nitro-precompile-features` fails if the host stops resolving a
backend the node resolves, if the enclave resolves any `revm-precompile`
feature other than `std`, or if either binary stops building blst `portable`.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
