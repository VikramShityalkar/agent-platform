#!/usr/bin/env sh
# Run any command inside the rust:1 image on the compose network (no local toolchain).
# Container hostnames replace localhost; the token issuer stays http://localhost:8180.
# Usage: scripts/in-network.sh cargo test -p keycloak-admin --test keycloak_spike -- --ignored
set -e
ROOT="$(cd "$(dirname "$0")/.." && (pwd -W 2>/dev/null || pwd))"
set -a; . "$ROOT/.env"; set +a
MSYS_NO_PATHCONV=1 exec docker run --rm -i \
  --network agent-platform_default \
  --add-host host.docker.internal:host-gateway \
  -v "$ROOT:/work" -w /work \
  -v agentplat-cargo-registry:/usr/local/cargo/registry \
  -v agentplat-cargo-git:/usr/local/cargo/git \
  -v agentplat-target:/target -e CARGO_TARGET_DIR=/target \
  -v agentplat-rustup:/usr/local/rustup \
  -v agentplat-cargo-bin:/usr/local/cargo/bin \
  --env-file "$ROOT/.env" \
  -e DATABASE_URL="postgres://platform_app:${PLATFORM_APP_DB_PASSWORD}@postgres:5432/platform" \
  -e DATABASE_MIGRATOR_URL="postgres://platform_migrator:${PLATFORM_MIGRATOR_DB_PASSWORD}@postgres:5432/platform" \
  -e TEST_DATABASE_URL="postgres://postgres:${POSTGRES_PASSWORD}@postgres:5432/postgres" \
  -e REDIS_URL="redis://redis:6379/0" \
  -e KEYCLOAK_INTERNAL_URL="http://keycloak:8080" \
  -e LANGFUSE_BASE_URL="http://langfuse-web:3000" \
  -e OLLAMA_BASE_URL="http://host.docker.internal:11434" \
  rust:1-bookworm "$@"
