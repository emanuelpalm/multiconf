set shell := ["bash", "-euo", "pipefail", "-c"]

# Show available development workflows
default:
    @just --list

# Install Node dependencies and verify local prerequisites
setup:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "==> Installing server dependencies..."
    (cd server && npm install)
    echo "==> Installing web dependencies..."
    (cd web && npm install)
    echo "==> Checking prerequisites..."
    if ! command -v docker >/dev/null 2>&1; then
      echo "  docker: MISSING (required for local LiveKit SFU, or run 'livekit-server --dev')"
    elif ! docker info >/dev/null 2>&1; then
      echo "  docker: installed, but daemon is not running"
    else
      echo "  docker: OK"
    fi
    command -v node >/dev/null && echo "  node:   $(node -v)" || echo "  node:   MISSING"
    command -v cargo >/dev/null && echo "  cargo:  $(cargo --version)" || echo "  cargo:  MISSING (optional if using in-browser virtual venues)"
    if [[ "$(uname -s)" == "Linux" ]]; then
      if bash -c 'for c in clang-23 clang-22 clang-21 clang; do command -v "$c" >/dev/null 2>&1 && v=$("$c" --version | sed -nE "s/.*version ([0-9]+)\..*/\1/p" | head -n1) && [[ -n "$v" && "$v" -ge 21 ]] && echo "  clang:  $c ($v) OK" && exit 0; done; exit 1'; then
        true
      else
        echo "  clang:  MISSING >= 21 (optional for web/server; required to build Rust client on Linux)"
      fi
    fi

# Start local LiveKit SFU in Docker (--dev mode) and wait until ready
livekit-up:
    #!/usr/bin/env bash
    set -euo pipefail
    if curl -fsS http://127.0.0.1:7880 >/dev/null 2>&1; then
      echo "==> LiveKit SFU already running on http://127.0.0.1:7880"
      exit 0
    fi

    if ! command -v docker >/dev/null 2>&1; then
      echo "error: Docker is not installed (required to run the local LiveKit SFU container)." >&2
      if [[ "$(uname -s)" == "Darwin" ]]; then
        echo "  Install Docker Desktop (https://www.docker.com/products/docker-desktop/), OrbStack, or Colima:" >&2
        echo "    brew install --cask orbstack" >&2
        echo "    # or: brew install colima docker docker-compose && colima start" >&2
        echo "  Alternative without Docker: run 'brew install livekit && livekit-server --dev' in another terminal." >&2
      else
        echo "  Install Docker Engine + Compose plugin: https://docs.docker.com/engine/install/" >&2
        echo "  Alternative without Docker: run 'livekit-server --dev' on http://127.0.0.1:7880." >&2
      fi
      exit 1
    fi

    if ! docker compose version >/dev/null 2>&1; then
      echo "error: 'docker compose' (Compose v2 plugin) is not installed." >&2
      if [[ "$(uname -s)" == "Darwin" ]]; then
        echo "  Install via Docker Desktop / OrbStack, or run: brew install docker-compose" >&2
      else
        echo "  Install the docker-compose-plugin package for your distribution." >&2
      fi
      exit 1
    fi

    if ! docker info >/dev/null 2>&1; then
      echo "error: Cannot connect to the Docker daemon." >&2
      if [[ "$(uname -s)" == "Darwin" ]]; then
        echo "  Start Docker Desktop, OrbStack, or Colima ('colima start') and try again." >&2
        echo "  If your runtime is already running, check 'docker context ls' or unset a stale DOCKER_HOST." >&2
        echo "  Alternative without Docker: run 'brew install livekit && livekit-server --dev' in another terminal." >&2
      else
        echo "  Start the Docker service (e.g. 'sudo systemctl start docker') and verify access to /var/run/docker.sock." >&2
      fi
      exit 1
    fi

    if [[ -z "${LIVEKIT_NODE_IP:-}" ]]; then
      if [[ "$(uname -s)" == "Darwin" ]]; then
        default_iface="$(route -n get default 2>/dev/null | awk '/interface:/{print $2; exit}' || true)"
        if [[ -n "$default_iface" ]]; then
          LIVEKIT_NODE_IP="$(ipconfig getifaddr "$default_iface" 2>/dev/null || true)"
        fi
        if [[ -z "${LIVEKIT_NODE_IP:-}" ]]; then
          LIVEKIT_NODE_IP="$(ipconfig getifaddr en0 2>/dev/null || ipconfig getifaddr en1 2>/dev/null || true)"
        fi
      else
        LIVEKIT_NODE_IP="$(hostname -I 2>/dev/null | awk '{print $1}' || true)"
      fi
      export LIVEKIT_NODE_IP="${LIVEKIT_NODE_IP:-127.0.0.1}"
    fi
    echo "==> Starting LiveKit SFU with advertised node IP: ${LIVEKIT_NODE_IP}"

    docker compose -f deploy/docker-compose.dev.yml up -d
    printf "Waiting for LiveKit SFU on http://127.0.0.1:7880"
    for _ in $(seq 1 30); do
      if curl -fsS http://127.0.0.1:7880 >/dev/null 2>&1; then
        echo " — ready"
        exit 0
      fi
      printf "."
      sleep 0.5
    done
    echo " — timed out (continuing anyway)"

# Stop local LiveKit SFU container
livekit-down:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v docker >/dev/null 2>&1; then
      echo "error: Docker is not installed." >&2
      exit 1
    fi
    docker compose -f deploy/docker-compose.dev.yml down

# Follow local LiveKit SFU logs
livekit-logs:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v docker >/dev/null 2>&1; then
      echo "error: Docker is not installed." >&2
      exit 1
    fi
    docker compose -f deploy/docker-compose.dev.yml logs -f

# Fast dev mode: LiveKit SFU + Hono server + Vite HMR (use the in-browser Virtual Venues panel)
dev:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -d server/node_modules ]] || (cd server && npm install)
    [[ -d web/node_modules ]] || (cd web && npm install)
    just livekit-up

    pids=()
    cleanup() {
      trap - EXIT INT TERM
      echo ""
      echo "==> Shutting down dev processes..."
      for pid in "${pids[@]:-}"; do
        pkill -TERM -P "$pid" 2>/dev/null || true
        kill -TERM "$pid" 2>/dev/null || true
      done
      wait 2>/dev/null || true
    }
    wait_any() {
      if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
        wait -n "$@"
      else
        while true; do
          for pid in "$@"; do
            local stat
            stat="$(ps -o stat= -p "$pid" 2>/dev/null | tr -d '[:space:]' || true)"
            if [[ -z "$stat" || "$stat" == Z* ]]; then
              wait "$pid" || return $?
              return 0
            fi
          done
          sleep 0.5 &
          wait $!
        done
      fi
    }
    trap cleanup EXIT
    trap 'cleanup; exit 0' INT TERM

    (cd server && exec npm run dev) > >(sed -u 's/^/[server] /') 2>&1 &
    pids+=($!)
    (cd web && exec npm run dev) > >(sed -u 's/^/[web]    /') 2>&1 &
    pids+=($!)

    echo ""
    echo "==> Dashboard: http://localhost:5173 (dev quick-login + Virtual Venues panel enabled)"
    echo "==> Control:   http://127.0.0.1:3000"
    echo "==> Press Ctrl+C to stop server & web (LiveKit stays running; stop via 'just livekit-down')"
    echo ""
    wait_any "${pids[@]}"

# Full dev mode: LiveKit + server + web + headless Rust virtual venues (venue-a & venue-b)
dev-full:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -d server/node_modules ]] || (cd server && npm install)
    [[ -d web/node_modules ]] || (cd web && npm install)
    echo "==> Building headless Rust client (once)..."
    just build-client-headless
    just livekit-up

    pids=()
    cleanup() {
      trap - EXIT INT TERM
      echo ""
      echo "==> Shutting down full dev stack..."
      for pid in "${pids[@]:-}"; do
        pkill -TERM -P "$pid" 2>/dev/null || true
        kill -TERM "$pid" 2>/dev/null || true
      done
      wait 2>/dev/null || true
    }
    wait_any() {
      if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
        wait -n "$@"
      else
        while true; do
          for pid in "$@"; do
            local stat
            stat="$(ps -o stat= -p "$pid" 2>/dev/null | tr -d '[:space:]' || true)"
            if [[ -z "$stat" || "$stat" == Z* ]]; then
              wait "$pid" || return $?
              return 0
            fi
          done
          sleep 0.5 &
          wait $!
        done
      fi
    }
    trap cleanup EXIT
    trap 'cleanup; exit 0' INT TERM

    (cd server && exec npm run dev) > >(sed -u 's/^/[server]  /') 2>&1 &
    pids+=($!)
    (cd web && exec npm run dev) > >(sed -u 's/^/[web]     /') 2>&1 &
    pids+=($!)

    printf "Waiting for control server on http://127.0.0.1:3000/api/health"
    for _ in $(seq 1 40); do
      if curl -fsS http://127.0.0.1:3000/api/health >/dev/null 2>&1; then
        echo " — ready"
        break
      fi
      printf "."
      sleep 0.5
    done

    BIN="client/target/debug/conf-client"
    "$BIN" --dev --headless --mode venue-a > >(sed -u 's/^/[venue-a] /') 2>&1 &
    pids+=($!)
    "$BIN" --dev --headless --mode venue-b > >(sed -u 's/^/[venue-b] /') 2>&1 &
    pids+=($!)

    echo ""
    echo "==> Dashboard: http://localhost:5173"
    echo "==> Headless Rust virtual venues connected: venue-a, venue-b"
    echo "==> Press Ctrl+C to stop all processes"
    echo ""
    wait_any "${pids[@]}"

# Run headless Rust virtual venues (venue-a & venue-b) against an already-running dev server
venues:
    #!/usr/bin/env bash
    set -euo pipefail
    just build-client-headless

    pids=()
    cleanup() {
      trap - EXIT INT TERM
      echo ""
      echo "==> Stopping virtual venues..."
      for pid in "${pids[@]:-}"; do
        pkill -TERM -P "$pid" 2>/dev/null || true
        kill -TERM "$pid" 2>/dev/null || true
      done
      wait 2>/dev/null || true
    }
    wait_any() {
      if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
        wait -n "$@"
      else
        while true; do
          for pid in "$@"; do
            local stat
            stat="$(ps -o stat= -p "$pid" 2>/dev/null | tr -d '[:space:]' || true)"
            if [[ -z "$stat" || "$stat" == Z* ]]; then
              wait "$pid" || return $?
              return 0
            fi
          done
          sleep 0.5 &
          wait $!
        done
      fi
    }
    trap cleanup EXIT
    trap 'cleanup; exit 0' INT TERM

    BIN="client/target/debug/conf-client"
    "$BIN" --dev --headless --mode venue-a > >(sed -u 's/^/[venue-a] /') 2>&1 &
    pids+=($!)
    "$BIN" --dev --headless --mode venue-b > >(sed -u 's/^/[venue-b] /') 2>&1 &
    pids+=($!)

    echo "==> Running headless Rust virtual venues (venue-a, venue-b). Press Ctrl+C to stop."
    wait_any "${pids[@]}"

# Run a single headless Rust virtual venue (mode: venue-a, venue-b, or obs-bridge)
venue mode="venue-a" *args="":
    just build-client-headless
    client/target/debug/conf-client --dev --headless --mode {{mode}} {{args}}

# Build and run the full GUI Rust desktop client in local dev mode
client mode="venue-a" *args="":
    ./scripts/cargo-client.sh run -- --dev --mode {{mode}} {{args}}

# Build headless Rust client binary (fast, skips GPUI-kit)
build-client-headless:
    ./scripts/cargo-client.sh build --no-default-features

# Build full GUI Rust client binary
build-client:
    ./scripts/cargo-client.sh build

# Build production web SPA bundle
build-web:
    cd web && npm run build

# Build production server bundle
build-server:
    cd server && npm run build

# Build web and server for production
build: build-web build-server

# Run server unit tests
test-server:
    cd server && npm test

# Run web TypeScript typecheck
typecheck-web:
    cd web && npm run typecheck

# Run server TypeScript typecheck
typecheck-server:
    cd server && npm run typecheck

# Run Rust headless client unit tests
test-client:
    ./scripts/cargo-client.sh test --no-default-features

# Run all JS/TS checks (tests + typechecks + production builds)
check-web-server: test-server typecheck-server typecheck-web build-web build-server

# Run full test & check suite across server, web, and client
check: check-web-server test-client
