# Dual-Venue Conference AV Bridge (`multiconf`)

Connects two physical conference venues (**Venue A** and **Venue B**) and one **OBS Studio / Zoom Webinar** production machine over a single Hetzner VM running LiveKit SFU, Redis, Caddy L4 SNI routing, and a Hono/Vue 3 control plane.

## Monorepo Layout

- `justfile` & `scripts/` — One-command local dev, build, virtual venue, and test workflows (with automatic Linux Clang 21+ detection).
- `deploy/` — Hetzner single-VM Docker Compose stack (`docker-compose.yml`, `caddy.yaml`, `livekit.yaml`, `.env.example`) plus local dev LiveKit stack (`docker-compose.dev.yml`).
- `server/` — Hono (Node.js 22 + TypeScript) control plane: signed HTTP-only cookie auth, API-key token minting (`livekit-server-sdk`), LiveKit Room Metadata routing state machine, static SPA hosting, and unit tests.
- `web/` — Vue 3 + Vite + TypeScript + Tailwind v4 SPA dashboard: low-res simulcast previews, 60 fps Web Audio API dBFS VU meters with peak hold, private cue monitor toggle, orchestrator-only routing controls, auto-reconnect, and a dev-only in-browser Virtual Venues simulator.
- `client/` — Unified Rust desktop client (`gpui-kit` + `livekit` + `grafton-ndi` + `cpal` + `ringbuf` + `nokhwa`) supporting `venue-a`, `venue-b`, and `obs-bridge` modes on Linux and Windows 11.

## Quick Start (Local Development)

Requires Docker (for LiveKit SFU), Node.js 22+, and [`just`](https://github.com/casey/just). Rust + Clang 21+ (on Linux) are only needed when building or running the native desktop client.

```bash
# 1. Install JS dependencies and check local prerequisites
just setup

# 2. Fast dev mode (LiveKit SFU + Hono server + Vite HMR — no Rust build needed)
just dev
```

Open `http://localhost:5173`, use the **Dev Quick Sign-In** buttons (`admin` / `view`), and click **Start All** in the **Virtual Venues (Dev Only)** panel to stream synthetic 720p color bars + modulated audio into LiveKit with protocol-accurate EchoGuard auto-mute. Both the quick sign-in buttons and Virtual Venues panel (along with `POST /api/dev/venue-token`) are automatically disabled and excluded from production builds.

### Headless Rust Virtual Venues & Desktop Client

To exercise the real Rust `conf-client` WebRTC pipeline locally:

```bash
# Full stack: LiveKit + server + web + headless Rust virtual venues (venue-a & venue-b)
just dev-full

# Or attach headless Rust virtual venues to an already-running `just dev` session
just venues

# Launch a single headless virtual venue or the full GUI client in dev mode
just venue venue-a
just client venue-a
just client obs-bridge
```

When running `conf-client` directly, `--dev` applies clean local defaults (`--no-config`, `http://127.0.0.1:3000`, matching dev API key, `--video-source test-pattern`, `--test-tone`, `--auto-connect`, plus `--no-audio-io` when `--headless` so virtual venues never open host speakers/mics):

```bash
cd client
# Headless virtual venue (builds fast without GPUI-kit)
CC=clang-21 CXX=clang++-21 cargo run --no-default-features -- --dev --headless --mode venue-a
# Full GUI client connected to local dev server
CC=clang-21 CXX=clang++-21 cargo run -- --dev --mode venue-a
```

Pass `--config <path>` or `--no-config` to isolate config files, `--no-audio-io` to skip host `cpal` devices, `--test-tone` to enable synthetic modulated audio, or `--force-relay` to test TURN/TLS TCP fallback.

Default dev credentials (when `NODE_ENV !== "production"`):
- Orchestrator password: `admin`
- Viewer password: `view`
- Venue A API key: `venue-a-dev-key`
- Venue B API key: `venue-b-dev-key`
- OBS Bridge API key: `obs-dev-key`

### Common `just` Commands

- `just check-web-server` — run server tests, TS/Vue typechecks, and production web/server builds.
- `just check` — run `check-web-server` plus Rust client unit tests (`cargo test --no-default-features`).
- `just livekit-down` — stop the local LiveKit dev container.


## Production Deployment (Single Hetzner VM)

1. Point DNS `A` records for `app.yourdomain.com`, `lk.yourdomain.com`, and `turn.yourdomain.com` to the VM's public IPv4.
2. Copy `deploy/.env.example` to `deploy/.env` and populate strong secrets.
3. Open Hetzner Cloud Firewall ports: `22/TCP`, `80/TCP`, `443/TCP`, `3478/UDP`, `7881/TCP`, `50000-60000/UDP`.
4. Start the stack:

```bash
cd deploy
docker compose up -d --build
```

## NDI Runtime Notes

`grafton-ndi` dynamically loads the NDI 6 Runtime at runtime (no NDI SDK needed at build time):
- **Windows 11:** Install NDI Tools (sets `NDI_RUNTIME_DIR_V6`).
- **Linux:** Install NDI 6 Runtime/SDK for Linux (`libndi.so.6`) and ensure `NDI_RUNTIME_DIR_V6` or `LD_LIBRARY_PATH` includes it. If absent, `conf-client` still starts cleanly for LiveKit/Test Pattern testing and reports `NDI 6 Runtime: Missing` in the UI.
