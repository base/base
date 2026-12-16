# `base-challenger`

<a href="https://github.com/base/base/actions/workflows/ci.yml"><img src="https://github.com/base/base/actions/workflows/ci.yml/badge.svg?label=ci" alt="CI"></a>
<a href="https://github.com/base/base/blob/main/LICENSE"><img src="https://img.shields.io/badge/License-MIT-d1d1f6.svg?label=license&labelColor=2a2f35" alt="MIT License"></a>

ZK-proof dispute game challenger.

See the [challenger glossary](GLOSSARY.md) for proof and dispute lifecycle terms.

## Overview

- **Driver**: Main polling loop that ties together scanning, validation, proof requests, and dispute submission.
- **Scanner**: Scans the `DisputeGameFactory` for `IN_PROGRESS` dispute games and classifies each into a `GameCategory` (`InvalidTeeProposal`, `FraudulentZkChallenge`, `InvalidZkProposal`, or `InvalidDualProposal`) based on prover state.
- **Validator**: Verifies final and intermediate output roots for each `CandidateGame` by fetching L2 block headers and `L2ToL1MessagePasser` storage proofs, recomputing expected roots via `OutputRoot`, and comparing them against onchain claims.
- **Dispute attempt**: Models one game's proof and dispute lifecycle across TEE and ZK proof sources, including ZK fallback, without I/O. Driven by the dispute proof manager.
- **Submitter**: Submits dispute transactions onchain (`nullify()` / `challenge()`) and serializes maintenance sends over the shared EOA with a FIFO `TxManager::send` lock.
- **Anchor**: Background loop that advances the `AnchorStateRegistry` once the successor game finalizes, independent of `Driver::step()`.
- **Bond**: Background loop that resolves dispute games, unlocks bond credits, and withdraws them once the withdrawal delay has elapsed, independent of `Driver::step()`. Shares the challenger EOA via `ChallengeSubmitter`'s serialized `TxManager::send` lock with a finite default `tx_send_timeout` (`10m`) so a stuck maintenance transaction cannot stall dispute submission indefinitely; a dedicated bond signer can eliminate shared-EOA contention altogether.
- **Error**: Challenge submission error types.
- **Service**: Full challenger service lifecycle (init, wiring, driver/anchor/bond loops, bounded shutdown).
- **Config**: Configuration types and validation.
- **CLI**: CLI argument definitions (`BASE_CHALLENGER_` env-var prefix).
- **Metrics**: Prometheus metric definitions.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-challenger = { workspace = true }
```

## License

[MIT License](https://github.com/base/base/blob/main/LICENSE)
