#!/usr/bin/env bash
# Run Ethereum execution-spec transaction fixtures against the Base frame wire format.
set -euo pipefail
cd "$(dirname "$0")/../../../.."

release=tests-hegota-devnet%40v0.1.0
digest=481361a8c4e6accde005a3bf47bd14576a31c9dc331aa5d7bc9533c41a6e1f39
archive=${EEST_ARCHIVE:-${XDG_CACHE_HOME:-$HOME/.cache}/base/fixtures-hegota-v0.1.0.tar.gz}
fixtures=fixtures/transaction_tests/for_bogota/bogota/eip8141_frame_transactions
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

verify() {
    local actual
    actual=$(shasum -a 256 < "$1")
    if [[ ${actual%% *} != "$digest" ]]; then
        echo "Unexpected Hegota v0.1.0 fixture checksum: $1" >&2
        exit 1
    fi
}

if [[ ! -f $archive && -z ${EEST_ARCHIVE:-} ]]; then
    mkdir -p "$(dirname "$archive")"
    curl -fL --retry 2 --connect-timeout 15 --max-time 1200 \
        "https://github.com/ethereum/execution-specs/releases/download/$release/fixtures_hegota-devnet.tar.gz" \
        -o "$tmp/archive"
    verify "$tmp/archive"
    mv "$tmp/archive" "$archive"
else
    verify "$archive"
fi

tar -xzf "$archive" -C "$tmp" "$fixtures"
EEST_FRAMES="$tmp/$fixtures" cargo test --locked -p base-common-consensus --test eest_frames \
    -- --ignored --nocapture
