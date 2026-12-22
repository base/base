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
- **Submitter**: Submits dispute transactions onchain (`nullify()` / `challenge()`) for invalid games.
- **Bond**: Resolves dispute games, unlocks bond credits, and withdraws them once the withdrawal delay has elapsed.
- **Error**: Challenge submission error types.
- **Service**: Full challenger service lifecycle (init, wiring, driver loop, shutdown).
- **Config**: Configuration types and validation.
- **CLI**: CLI argument definitions (`BASE_CHALLENGER_` env-var prefix).
- **Metrics**: Prometheus metric definitions.

## Game Type Migrations

`--game-type` (alias `--game-types`, env `BASE_CHALLENGER_GAME_TYPE`) accepts comma-separated IDs or repeated flags. `GameScanner` and `AnchorUpdater` only process configured game types; resolved unconfigured games are ignored, while newly observed non-resolved post-anchor factory games of unconfigured types are skipped by `GameScanner`, logged at `debug`, and counted via `base_challenger_unconfigured_games_skipped_total{game_type}`. `BondManager` remains unfiltered across game types and claims owned bonds for `claim_addresses` across all `AggregateVerifier` implementations, caching `DelayedWETH` delays per contract address.

To migrate from game type `OLD` to `NEW` without dropping challenges or anchor updates:

1. Add `NEW` alongside `OLD` (`BASE_CHALLENGER_GAME_TYPE=OLD,NEW`) before registering `NEW` in `DisputeGameFactory`. Startup logs a warning for unregistered types as long as at least one configured type resolves (or the current `anchorGame` matches a configured retired type); `AnchorUpdater` uses the same `anchorGame` fallback to keep advancing retired chains while treating unregistered pre-configured types as a no-op.
2. Register `NEW` and switch the proposer and `AnchorStateRegistry.respectedGameType`.
3. Keep `OLD` listed until all in-flight `OLD` games resolve so `GameScanner` continues challenging invalid `OLD` games and `AnchorUpdater` can still advance the anchor while `OLD` remains respected. `BondManager` continues discovering and claiming owned `OLD` bonds even after `OLD` is removed.
4. Remove `OLD` from `BASE_CHALLENGER_GAME_TYPE`.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-challenger = { workspace = true }
```

## License

[MIT License](https://github.com/base/base/blob/main/LICENSE)
