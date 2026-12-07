# `base-common-crypto`

Modular, `#![no_std]` cryptographic trait kernel for Base chain software.

## Overview

`base-common-crypto` defines zero-FFI, backend-agnostic traits for hashing, domain-separated
transcripts, signatures, blob commitments, rollout policies, wire authentication envelopes, and
entropy sources. Concrete cryptographic implementations live in separate provider crates so Base
subsystems—including bare-metal and zkVM proof guests—depend only on stable interfaces.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-common-crypto = { workspace = true }
```

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
