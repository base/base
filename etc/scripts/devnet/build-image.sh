#!/usr/bin/env bash
# Build local images in Podman's own store. Release builds still use docker-bake.hcl.
set -euo pipefail

target=$1
profile=${2:-dev}
case "$target" in
  devnet|tx-observability)
    bash "$0" base "$profile"
    bash "$0" op-batcher "$profile"
    if [[ $target == tx-observability ]]; then bash "$0" audit-archiver "$profile"; fi
    exit 0 ;;
  setup-devnet)
    exec podman build --jobs=0 --target "${DEVNET_SETUP_TARGET:-standard}" \
      -t "${DEVNET_SETUP_IMAGE:-devnet-setup:local-v2}" -f etc/docker/Dockerfile.devnet . ;;
  op-batcher|profiling-tools)
    tag=op-batcher
    if [[ $target == profiling-tools ]]; then tag=base-profiling-tools; fi
    exec podman build -t "$tag:local" -f "etc/docker/Dockerfile.$target" . ;;
  nitro-host-local)
    exec podman build --build-arg "PROFILE=$profile" --build-arg 'CARGO_FEATURES=--features local' \
      -t base-prover-nitro-host:local -f etc/docker/Dockerfile.nitro-host . ;;
esac

tag=base-$target
package=$tag
args=(--build-arg RUNTIME_BASE=runtime-podman)
case "$target" in
  base) tag=base; package='' ;; # Dockerfile defaults to the four compatibility binaries.
  unified) package=base ;;
  execution) package=base-reth-node ;;
  consensus|sidecrush) ;;
  builder|snapshotter|proposer|prover-service) package+=-bin ;;
  basectl|audit-archiver) tag=$target; package=$target ;;
  zk-host)
    package=''
    if [[ $profile == dev || $profile == profiling ]]; then args+=(--build-arg BASE_SUCCINCT_ELF_REQUIRE=0); fi
    profile=release ;;
  *) echo "Unknown devnet image: $target" >&2; exit 1 ;;
esac
args+=(--build-arg "PROFILE=$profile" --build-arg "SCCACHE_CACHE_ID=rust-services-$target-sccache")
if [[ -n $package ]]; then args+=(--build-arg "CARGO_CHEF_ARGS=--package $package"); fi
if [[ $profile == profiling ]]; then
  args+=(--build-arg 'RUSTFLAGS=-C link-arg=-fuse-ld=lld -Cforce-frame-pointers=yes')
  case "$target" in
    base) args+=(--build-arg 'CARGO_FEATURES=--features=base/jemalloc-prof,base-reth-node/jemalloc-prof') ;;
    unified|execution|builder) args+=(--build-arg 'CARGO_FEATURES=--features=jemalloc-prof') ;;
  esac
fi
exec podman build "${args[@]}" --target "$target" -t "$tag:local" -f etc/docker/Dockerfile.rust-services .
