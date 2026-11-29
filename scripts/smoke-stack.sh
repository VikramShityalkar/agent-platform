#!/usr/bin/env sh
# Start api + tool-gateway + worker (debug builds) inside one container on the compose
# network, run `platformctl smoke`, print logs on failure. Real model via host Ollama.
# Usage: scripts/smoke-stack.sh [--model qwen2.5:3b] [--eval]
set -e
cd "$(dirname "$0")/.."
exec scripts/in-network.sh sh -c '
  export API_BIND=127.0.0.1:8080 GATEWAY_BIND=127.0.0.1:8081 WORKER_ADMIN_BIND=127.0.0.1:8082
  export TOOL_GATEWAY_URL=http://127.0.0.1:8081 PUBLIC_BASE_URL=http://127.0.0.1:8080 LOG_FORMAT=pretty
  export RUST_LOG=info,sqlx=warn
  # Judges use the smoke model unless JUDGE_MODEL is set in .env.
  prev=""; for a in "$@"; do [ "$prev" = "--model" ] && [ -z "$JUDGE_MODEL" ] && export JUDGE_MODEL="$a"; prev="$a"; done
  cargo build -q --bins || exit 1
  /target/debug/tool-gateway > /tmp/gw.log 2>&1 &
  /target/debug/platform-worker > /tmp/worker.log 2>&1 &
  /target/debug/platform-api > /tmp/api.log 2>&1 &
  for i in $(seq 1 60); do curl -sf http://127.0.0.1:8080/readyz >/dev/null && curl -sf http://127.0.0.1:8081/readyz >/dev/null && break; sleep 1; done
  /target/debug/platformctl smoke "$@"; rc=$?
  if [ $rc -ne 0 ]; then for f in api gw worker; do echo "== $f.log"; tail -40 /tmp/$f.log; done; fi
  exit $rc
' smoke "$@"
