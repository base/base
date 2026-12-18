_cargo_prove := "~/.sp1/bin/cargo-prove"
_sp1_tag := "v6.10.0"
_repo_root := justfile_directory()
_succinct_dir := justfile_directory() / "crates/proof/zk/programs/succinct"

# Show available succinct commands
default:
    @just --justfile {{ source_file() }} --list

# Build all SP1 ELF files (range + aggregation)
build-elfs: build-range-elf build-agg-elf

# Build the range program ELF (reproducible docker build)
#
# SP1 v6.10.0's Docker rustc is 1.96, older than the workspace toolchain.
# Ignore package rust-version so the guest still compiles under it. Workspace
# crates built into the range and aggregation ELFs pin `rust-version = "1.96"`,
# so clippy's `incompatible_msrv` rejects newer std APIs in them. Keep that pin
# on any crate newly pulled into the guest until SP1 ships a newer rustc.
build-range-elf:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p "{{ _succinct_dir }}/elf"
    cd "{{ _succinct_dir }}/range/ethereum"
    {{ _cargo_prove }} prove build \
        --elf-name range-elf-embedded \
        --ignore-rust-version \
        --tag {{ _sp1_tag }} \
        --docker \
        --workspace-directory {{ _repo_root }} \
        --output-directory {{ _succinct_dir }}/elf

# Build the isolated devnet guest without replacing the production range ELF.
build-pq-range-elf:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p "{{ _succinct_dir }}/elf"
    cd "{{ _succinct_dir }}/range/ethereum"
    # leanVM and evm2 use APIs not yet stable in the pinned SP1 rustc.
    {{ _cargo_prove }} prove build \
        --elf-name range-pq-elf --features devnet-pq \
        --rustflags='-Zcrate-attr=feature(isolate_most_least_significant_one),-Zcrate-attr=feature(drop_guard)' \
        --ignore-rust-version --tag {{ _sp1_tag }} --docker \
        --workspace-directory {{ _repo_root }} \
        --output-directory {{ _succinct_dir }}/elf

# Build the aggregation program ELF (reproducible docker build)
build-agg-elf:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p "{{ _succinct_dir }}/elf"
    cd "{{ _succinct_dir }}/aggregation"
    {{ _cargo_prove }} prove build \
        --elf-name aggregation-elf \
        --ignore-rust-version \
        --tag {{ _sp1_tag }} \
        --docker \
        --workspace-directory {{ _repo_root }} \
        --output-directory {{ _succinct_dir }}/elf

# Remove built ELF artifacts
clean-elfs:
    #!/usr/bin/env bash
    set -euo pipefail
    shopt -s nullglob
    here="{{ _succinct_dir }}"
    rm -f "$here/elf/range-elf-embedded" "$here/elf/range-pq-elf" "$here/elf/aggregation-elf" "$here/elf"/*.bin

# Print range and aggregation verification key hashes as a markdown table.
vkeys mode="":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{ mode }}" in
        "")
            just succinct build-elfs
            ;;
        --build)
            just succinct clean-elfs
            just succinct build-elfs
            ;;
        *)
            echo "usage: just succinct vkeys [--build]" >&2
            exit 2
            ;;
    esac
    echo "Generating verification key hashes..."
    ETH_OUTPUT=$(BASE_SUCCINCT_ELF_REQUIRE=1 RUST_LOG=error cargo run -p base-proof-succinct-scripts --bin vkeys --release 2>&1)
    ETH_RANGE=$(echo "$ETH_OUTPUT" | grep "Range Verification Key Hash" | awk '{print $NF}')
    AGG_KEY=$(echo "$ETH_OUTPUT" | grep "Aggregation Verification Key Hash" | awk '{print $NF}')
    echo ""
    echo "| Program | Verification Key Hash |"
    echo "|--------|------------------------|"
    echo "| Range Verification Key | $ETH_RANGE |"
    echo "| Aggregation Verification Key | $AGG_KEY |"
