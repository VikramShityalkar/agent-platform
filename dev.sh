#!/usr/bin/env sh
# Run a command inside the official Rust image (no local toolchain needed).
# Usage: ./dev.sh cargo test --workspace
# Cargo registry and target dir live in Docker volumes for speed.
set -e
ROOT="$(cd "$(dirname "$0")" && (pwd -W 2>/dev/null || pwd))"
MSYS_NO_PATHCONV=1 exec docker run --rm \
  -v "$ROOT:/work" -w /work \
  -v agentplat-cargo-registry:/usr/local/cargo/registry \
  -v agentplat-cargo-git:/usr/local/cargo/git \
  -v agentplat-target:/target -e CARGO_TARGET_DIR=/target \
  -e SQLX_OFFLINE=true \
  -v agentplat-rustup:/usr/local/rustup \
  -v agentplat-cargo-bin:/usr/local/cargo/bin \
  --add-host host.docker.internal:host-gateway \
  rust:1-bookworm "$@"
