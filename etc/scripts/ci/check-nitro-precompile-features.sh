#!/usr/bin/env bash
set -euo pipefail

# Checks that the Nitro prover binaries resolve every `revm-precompile` feature
# the node binary resolves, and that the enclave also resolves `portable`.
#
# `revm-precompile` selects its crypto backends (libsecp256k1, blst, c-kzg) by
# cargo feature. The Nitro host and the enclave both re-execute the blocks they
# prove, so a prover binary missing a backend runs a different, slower
# implementation than the node. `portable` keeps blst from probing the build
# machine's CPU, so the enclave image does not depend on where it was built.
#
# Release images are built per package, so this resolves each binary on its own
# with `cargo tree` instead of relying on workspace feature unification. It
# builds nothing and does not need the musl target installed.

NODE_PACKAGE=base-reth-node
NODE_TARGET=x86_64-unknown-linux-gnu
HOST_PACKAGE=base-prover-nitro-host
HOST_TARGET=x86_64-unknown-linux-gnu
ENCLAVE_PACKAGE=base-prover-nitro-enclave
ENCLAVE_TARGET=x86_64-unknown-linux-musl
ENCLAVE_ONLY_FEATURES=(portable)

# Prints the resolved `revm-precompile` features of a package, one per line.
precompile_features() {
  cargo tree --locked -p "$1" --target "$2" -e features,normal -i revm-precompile \
    --depth 0 --format '{f}' | tr ',' '\n' | sed '/^$/d' | sort -u
}

# Fails if a package does not resolve every required feature.
# Arguments: package, target, required features (one per line).
check_package() {
  local package=$1 target=$2 required=$3 resolved missing
  resolved=$(precompile_features "$package" "$target")
  missing=$(comm -23 <(echo "$required" | sort -u) <(echo "$resolved"))
  echo "$package revm-precompile features: $(echo $resolved)"
  if [ -n "$missing" ]; then
    echo "ERROR: $package is missing revm-precompile features: $(echo $missing)" >&2
    echo "Enable them on base-common-evm in crates/proof/tee/nitro-enclave/Cargo.toml." >&2
    return 1
  fi
}

node_features=$(precompile_features "$NODE_PACKAGE" "$NODE_TARGET")
echo "$NODE_PACKAGE revm-precompile features: $(echo $node_features)"

status=0
check_package "$HOST_PACKAGE" "$HOST_TARGET" "$node_features" || status=1
check_package "$ENCLAVE_PACKAGE" "$ENCLAVE_TARGET" \
  "$(printf '%s\n' $node_features "${ENCLAVE_ONLY_FEATURES[@]}")" || status=1

if [ "$status" -ne 0 ]; then
  exit 1
fi

echo "The Nitro prover binaries resolve the node's revm-precompile backends."
