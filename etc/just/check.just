_elf_stub := "BASE_SUCCINCT_ELF_STUB=1"

# Show check commands
default:
    @just --justfile {{source_file()}} --list --list-prefix '  check::'

# Runs formatting, clippy, udeps, and deny checks
all: format clippy udeps deny

# Checks formatting
format:
    cargo +nightly fmt --all -- --check
    cargo +nightly fmt --manifest-path {{justfile_directory()}}/crates/proof/zk/programs/succinct/Cargo.toml --all -- --check

# Lints the SP1 guest foldhash shim (excluded from the root workspace)
clippy-succinct-foldhash:
    cargo clippy --locked --manifest-path {{justfile_directory()}}/crates/proof/zk/programs/succinct/Cargo.toml -p foldhash --all-features --all-targets -- -D warnings

# Checks clippy
clippy: _build-contracts clippy-succinct-foldhash
    {{_elf_stub}} cargo clippy --workspace --all-features --all-targets -- -D warnings

# Checks clippy with ci profile
clippy-ci: _build-contracts clippy-succinct-foldhash
    {{_elf_stub}} cargo clippy --locked --workspace --all-features --all-targets --profile ci -- -D warnings

# Checks clippy for only affected packages with ci profile
clippy-affected-ci base="main": _build-contracts clippy-succinct-foldhash
    #!/usr/bin/env bash
    set -euo pipefail
    pkg_args_output="$(python3 {{justfile_directory()}}/etc/scripts/local/affected-crates.py {{ base }} --cargo-args)"
    pkg_args=()
    while IFS= read -r line; do
        [ -n "$line" ] && pkg_args+=("$line")
    done <<< "$pkg_args_output"
    if [ "${#pkg_args[@]}" -eq 0 ]; then
        echo "No affected crates to lint."
        exit 0
    fi
    echo "Linting affected crates:${pkg_args[*]}"
    {{_elf_stub}} cargo clippy --locked --all-features --all-targets --profile ci "${pkg_args[@]}" -- -D warnings

# Checks unused dependencies
udeps: _build-contracts
    @command -v cargo-udeps >/dev/null 2>&1 || cargo install cargo-udeps
    {{_elf_stub}} cargo +nightly udeps --locked --workspace --all-features --all-targets

# Runs cargo deny to check dependencies
deny:
    @command -v cargo-deny >/dev/null 2>&1 || cargo install cargo-deny
    (cd {{justfile_directory()}} && cargo deny check bans --hide-inclusion-graph)

# Checks no_std crates compile without std
no-std:
    @{{justfile_directory()}}/etc/scripts/ci/check-no-std.sh

# Checks proof crates compile for bare-metal FPVM
no-std-proof:
    @{{justfile_directory()}}/etc/scripts/ci/check-no-std-proof.sh

# Checks crate dependency boundary rules
crate-deps:
    @{{justfile_directory()}}/etc/scripts/ci/check-crate-deps.sh

# Checks the precompile backends the Nitro host and enclave binaries resolve
nitro-precompile-features:
    @{{justfile_directory()}}/etc/scripts/ci/check-nitro-precompile-features.sh

# Verifies git-based reth-* workspace deps match etc/upstream-pins/reth.toml
reth-pin:
    python3 {{justfile_directory()}}/etc/scripts/local/pin-reth.py check

[private]
_build-contracts:
    cd {{justfile_directory()}}/crates/utilities/test-utils/contracts && forge soldeer install && forge build
