#!/usr/bin/env bash
set -euo pipefail

# Checks which crypto backends the Nitro prover binaries build `revm-precompile` with.
#
# `revm-precompile` selects its backends (libsecp256k1, blst, c-kzg) by cargo feature; without
# one it falls back to a slower pure-Rust implementation. Each binary enables its own:
#
# - The Nitro host re-executes blocks to collect the witness and is not trusted, so it must
#   resolve every native backend in NATIVE_BACKENDS (`base-reth-node` now executes on `evm2`
#   and no longer links `revm-precompile`).
# - The enclave holds the signing key and keeps the pure-Rust fallbacks, so it may resolve
#   only the features in ENCLAVE_ALLOWED_FEATURES. Enabling anything else there is a
#   deliberate change to the enclave's trusted code: set it in
#   bin/prover/nitro-enclave/Cargo.toml and update this check.
# - Both link blst and must build it `portable`, so blst picks CPU instructions at run time
#   instead of probing the build machine's CPU. For the enclave, which links blst through
#   c-kzg, that keeps the measured image independent of where it was built. For the host it
#   keeps the image runnable on CPUs without ADX.
#
# Release images are built per package, so this resolves each binary on its own with
# `cargo tree` instead of relying on workspace feature unification. It only reads the
# dependency graph: it does not compile the enclave for its musl target.

HOST_PACKAGE=base-prover-nitro-host
HOST_TARGET=x86_64-unknown-linux-gnu
ENCLAVE_PACKAGE=base-prover-nitro-enclave
ENCLAVE_TARGET=x86_64-unknown-linux-musl
NODE_PACKAGE=base-reth-node
# The native backends the Nitro host is expected to resolve on `revm-precompile`.
NATIVE_BACKENDS=(blst c-kzg secp256k1)
# The native backends the execution node is expected to resolve on `evm2`.
NODE_EVM2_BACKENDS=(blst c-kzg p256-aws-lc-rs secp256k1)
# The only `revm-precompile` features the enclave may resolve. An allowlist, so a backend
# this check has never heard of fails it too.
ENCLAVE_ALLOWED_FEATURES=(std)

failures=()

# Prints the features a package resolves for one of its dependencies, one per line.
# Fails if `cargo tree` fails. Bash clears `set -e` inside command substitutions, so the
# failure is returned explicitly and the calling assignment stops the script.
# Arguments: package, target, dependency.
resolved_features() {
  local tree
  tree=$(cargo tree --locked -p "$1" --target "$2" -e features,normal -i "$3" \
    --depth 0 --format '{f}') || {
    echo "ERROR: cargo tree failed resolving $3 for $1 ($2)." >&2
    return 1
  }
  printf '%s\n' "$tree" | tr ',' '\n' | sed '/^$/d' | sort -u
}

# Succeeds if a feature list (one per line) contains the feature.
# Arguments: feature list, feature.
has_feature() {
  printf '%s\n' "$1" | grep -qxF -- "$2"
}

# Prints a feature list on one line.
on_one_line() {
  printf '%s\n' "$1" | tr '\n' ' ' | sed 's/ $//'
}

host_features=$(resolved_features "$HOST_PACKAGE" "$HOST_TARGET" revm-precompile)
enclave_features=$(resolved_features "$ENCLAVE_PACKAGE" "$ENCLAVE_TARGET" revm-precompile)
node_evm2_features=$(resolved_features "$NODE_PACKAGE" "$HOST_TARGET" evm2)
host_blst_features=$(resolved_features "$HOST_PACKAGE" "$HOST_TARGET" blst)
enclave_blst_features=$(resolved_features "$ENCLAVE_PACKAGE" "$ENCLAVE_TARGET" blst)

echo "$HOST_PACKAGE revm-precompile features: $(on_one_line "$host_features")"
echo "$ENCLAVE_PACKAGE revm-precompile features: $(on_one_line "$enclave_features")"
echo "$NODE_PACKAGE evm2 features: $(on_one_line "$node_evm2_features")"
echo "$HOST_PACKAGE blst features: $(on_one_line "$host_blst_features")"
echo "$ENCLAVE_PACKAGE blst features: $(on_one_line "$enclave_blst_features")"

for backend in "${NATIVE_BACKENDS[@]}"; do
  if ! has_feature "$host_features" "$backend"; then
    failures+=("$HOST_PACKAGE is missing revm-precompile '$backend'; enable it on base-common-evm in bin/prover/nitro-host/Cargo.toml.")
  fi
done

for backend in "${NODE_EVM2_BACKENDS[@]}"; do
  if ! has_feature "$node_evm2_features" "$backend"; then
    failures+=("$NODE_PACKAGE is missing evm2 '$backend'; enable it on evm2 in crates/execution/node/Cargo.toml.")
  fi
done

enclave_allowed=$(printf '%s\n' "${ENCLAVE_ALLOWED_FEATURES[@]}")
while IFS= read -r feature; do
  if [ -n "$feature" ] && ! has_feature "$enclave_allowed" "$feature"; then
    failures+=("$ENCLAVE_PACKAGE resolves revm-precompile '$feature', which is not in ENCLAVE_ALLOWED_FEATURES; the enclave must keep the pure-Rust precompiles unless this check is changed on purpose.")
  fi
done <<< "$enclave_features"

if ! has_feature "$host_blst_features" portable; then
  failures+=("$HOST_PACKAGE builds blst without 'portable'; enable it on base-common-evm in bin/prover/nitro-host/Cargo.toml.")
fi

if ! has_feature "$enclave_blst_features" portable; then
  failures+=("$ENCLAVE_PACKAGE builds blst without 'portable'; enable the 'portable' feature of base-proof-tee-nitro-enclave in bin/prover/nitro-enclave/Cargo.toml.")
fi

if [ "${#failures[@]}" -ne 0 ]; then
  for failure in "${failures[@]}"; do
    echo "ERROR: $failure" >&2
  done
  exit 1
fi

echo "The Nitro host resolves all expected native precompile backends; the enclave resolves only its allowed features; both build blst portable."
