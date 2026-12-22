# `foldhash` (SP1 guest seeded shim)

`foldhash-seeded` provides a drop-in replacement for `foldhash` 0.2.0 in the SP1 zkVM guest
workspace (`crates/proof/zk/programs/succinct`). It keys every `alloy-primitives` and `hashbrown`
hash map (`U256Map`, transient storage, account storage, etc.) from a seed the guest installs out of
its committed input instead of ELF-constant code and stack addresses.

## Why this exists

Inside the SP1 zkVM there is no ASLR or entropy source. Upstream `foldhash` 0.2.0 derives its global
seed from code and stack addresses, which are constants of the guest ELF. Anyone can compute that
seed and pick 256-bit keys (for example `TSTORE` slots) that all collide to hash `0` in `evm2`
storage maps, making guest map cost quadratic while L2 gas stays linear.

## Usage and invariants

- The guest workspace patches `crates.io`'s `foldhash` 0.2.0 to this crate via `[patch.crates-io]`.
- Before creating any hash map, the guest calls [`fast::RandomState::install_global_seed`] with an
  unpredictable seed from its committed input (for example the boot L1 head in the range program).
  On-chain actors must be unable to predict or choose the seed before their keys are fixed; the
  prover may know it.
- Creating a [`fast::RandomState`] before a seed is installed panics (fail-closed), and installing a
  seed more than once panics.
- Each [`fast::RandomState`] instance derives a unique per-hasher seed from a salted monotonic
  counter so copying between two tables cannot trigger quadratic rehashing.

## Provenance

The core hashing primitives (`src/core.rs`) and [`fast::FoldHasher`] (`src/fast.rs`) are vendored
and adapted from `orlp/foldhash` v0.2.0 (commit `8f878c636fda9c9e93384824ea45e06d03f009f5`, Zlib
license — see `LICENSE`). Vendoring keeps reproducible `--locked` SP1 ELF builds self-contained
without relying on an external git repository.
