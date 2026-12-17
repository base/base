#!/usr/bin/env bash
# Depot runners use Docker for the Rust system-test containers.
set -euo pipefail

docker build --load -t devnet-setup:local-v2 -f etc/docker/Dockerfile.devnet .
docker pull ghcr.io/paradigmxyz/reth:v2.5.2
docker pull sigp/lighthouse:v8.2.2
