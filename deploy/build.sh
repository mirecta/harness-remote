#!/usr/bin/env bash
# Builds a release binary inside Debian bookworm (glibc 2.36) so it runs on older servers too.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p target/docker-cargo
docker run --rm -u "$(id -u):$(id -g)" \
  -v "$PWD":/src -v "$PWD/target/docker-cargo":/cargo -e CARGO_HOME=/cargo \
  -w /src rust:1-bookworm cargo build --release --target-dir target/docker
ls -la target/docker/release/harnessr
