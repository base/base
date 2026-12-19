# `base-common-precompiles`

Base precompile definitions and fork-specific precompile sets.

## Overview

Provides the Base-specific precompile layer used by the Base EVM (`base-common-evm2`). The crate
defines the fork-specific BN254 and BLS12-381 input-size limits and capped EVM2 precompile
wrappers, and it owns the native precompiles (Beryl B-20 token system and Cobalt Base transaction
precompiles) installed via `BaseEvm2Precompiles`.

The crate also exports the ABI types, storage adapters, entry points, and shared token traits for
the native B-20 token system. Those exports cover the activation registry, policy registry, B-20
factory, default B-20 token, stablecoin token, security token, and the reusable role, pause, policy,
permit, and accounting helpers used by those precompiles.

## Execution engine

Native precompile logic (each `*Storage` dispatcher and the B-20 token `run` functions) is
engine-neutral: it runs on a `base-precompile-storage` `StorageCtx`. The EVM2 integration sits
behind the `evm2` cargo feature:

| Feature | Entry point | Engine |
| --- | --- | --- |
| `evm2` | `BaseEvm2Precompiles` is an evm2 `PrecompileProvider` | evm2 |

`BaseEvm2Precompiles` installs the native precompiles at their upgrade-gated addresses and reports
each entry's precompile ID (the `ID` of each entry type such as `NonceManager`). It rejects
`DELEGATECALL`/`CALLCODE` with `DelegateCallNotAllowed` and zero gas, and prices storage with the
Osaka gas schedule whatever the active spec. B-20 token addresses are resolved on lookup, so they
are neither listed among the precompile addresses nor pre-warmed. `BaseEvm2Precompiles` wraps a
caller-supplied static evm2 `Precompiles` set for every other address. The fork-specific
input-size limits (`GRANITE_MAX_INPUT_SIZE` and friends) are available without the `evm2` feature.

## Behavior

Bedrock, Regolith, Canyon, and Ecotone use the matching Ethereum precompile set for their execution
spec. Fjord adds RIP-7212 secp256r1 verification. Granite and Holocene use the Fjord set with the
Base bn254 pairing input limit. Isthmus adds the Prague BLS12-381 precompiles with Base-specific
limits. Jovian replaces the variable-input bn254 and BLS12-381 entries with tighter Base limits.
Azul adopts Osaka pricing and bounds for MODEXP and P256VERIFY. Beryl uses the same static table as
Azul and activates the B-20 native precompiles (B-20 factory, dynamic B-20 token lookup, policy
registry, and activation registry). Cobalt adds the Base transaction `TxContext` and
`NonceManager` native precompiles.

The activation registry lives at `0x8453000000000000000000000000000000000001`. It stores feature
flags keyed by `bytes32`, defaults every feature to inactive, and exposes `isActivated(bytes32)`,
`admin()`, `activate(bytes32)`, and `deactivate(bytes32)`. The optional activation admin configured
with `with_activation_admin_address()` is the only account that can change feature state. Without a
configured admin, `admin()` reports the zero address and activation mutations revert as
unauthorized. B-20 tokens, the B-20 factory, and the policy registry all check the registry before
serving their own ABI calls.

The policy registry is the global B-20 policy precompile at
`0x8453000000000000000000000000000000000002`. It creates and manages allowlist and blocklist
policies, supports staged admin transfer and admin renunciation, and provides built-in policies for
"always allow" and "always block" behavior.

The B-20 factory is the singleton precompile at `0xB20F000000000000000000000000000000000000`. It
creates deterministic B-20 token addresses from the caller, variant, and salt. B-20 token addresses
use the `0xb2` prefix with the variant encoded in the address. The default B-20 variant uses 18
decimals, while stablecoin and security variants use 6 decimals.

Default B-20 tokens implement the ERC-20 surface plus roles, pausing, supply caps, memo transfers,
policy hooks, EIP-2612 permits, ERC-5267 domain reporting, and ERC-7572 contract metadata. The
stablecoin variant adds currency metadata. The security variant adds share-ratio accounting,
batched mint and burn operations, security identifiers, and announcement
flows that can execute internal token calls.

## Usage

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
base-common-precompiles = { workspace = true, features = ["evm2"] }
```

```rust,ignore
use alloy_primitives::address;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::BaseEvm2Precompiles;
use evm2::{Precompiles, SpecId};

let activation_admin = address!("0000000000000000000000000000000000000001");
let precompiles =
    BaseEvm2Precompiles::new(Precompiles::base(SpecId::OSAKA), BaseUpgrade::Beryl)
        .with_activation_admin_address(Some(activation_admin));
```

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
