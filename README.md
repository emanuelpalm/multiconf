# Dual-Venue Conference AV Bridge (`multiconf`)

Connects two physical conference venues (**Venue A** and **Venue B**) and one **OBS Studio / Zoom Webinar** production machine over a single Hetzner VM running LiveKit SFU, Redis, Caddy L4 SNI routing, and a Hono/Vue 3 control plane.

## Monorepo Layout

- `deploy/` — Hetzner single-VM Docker Compose stack (`docker-compose.yml`, `caddy.yaml`, `livekit.yaml`, `.env.example`) plus local dev LiveKit stack (`docker-compose.dev.yml`).
- `server/` — Hono (Node.js 22 + TypeScript) control plane: signed HTTP-only cookie auth, API-key token minting (`livekit-server-sdk`), LiveKit Room Metadata routing state machine, static SPA hosting, and unit tests.
- `web/` — Vue 3 + Vite + TypeScript + Tailwind v4 SPA dashboard: low-res simulcast previews, 60 fps Web Audio API dBFS VU meters with peak hold, private cue monitor toggle, orchestrator-only routing controls, and auto-reconnect.
- `client/` — Unified Rust desktop client (`gpui-kit` + `livekit` + `grafton-ndi` + `cpal` + `ringbuf` + `nokhwa`) supporting `venue-a`, `venue-b`, and `obs-bridge` modes on Linux and Windows 11.

## Quick Start (Local Development)

### 1. Start local LiveKit SFU

```bash
docker compose -f deploy/docker-compose.dev.yml up -d
```

### 2. Run Hono Control Server

```bash
cd server
npm install
npm test
npm run dev
```

Default dev credentials (when `NODE_ENV !== "production"`):
- Orchestrator password: `admin`
- Viewer password: `view`
- Venue A API key: `venue-a-dev-key`
- Venue B API key: `venue-b-dev-key`
- OBS Bridge API key: `obs-dev-key`

### 3. Run Vue 3 Dashboard (HMR)

```bash
cd web
npm install
npm run dev
```

Open `http://localhost:5173`. Production build outputs to `web/dist/` and is served directly by `server/`.

### 4. Run Rust Client (Venue A, Venue B, OBS Bridge)

On Linux, `libwebrtc` (`webrtc-sys`) requires Clang 21+ to compile against its hermetic `libc++`. On Ubuntu 24.04, install `clang-21` from `apt.llvm.org` and pass `CC=clang-21 CXX=clang++-21`:

```bash
cd client
# Venue A (Test Pattern)
CC=clang-21 CXX=clang++-21 cargo run -- --mode venue-a --server-url http://127.0.0.1:3000 --api-key venue-a-dev-key --auto-connect
# Venue B (Test Pattern)
CC=clang-21 CXX=clang++-21 cargo run -- --mode venue-b --server-url http://127.0.0.1:3000 --api-key venue-b-dev-key --auto-connect
# OBS Bridge
CC=clang-21 CXX=clang++-21 cargo run -- --mode obs-bridge --server-url http://127.0.0.1:3000 --api-key obs-dev-key --auto-connect
```

Pass `--headless` for display-less CI or loopback testing, or `--force-relay` to test TURN/TLS TCP fallback.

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
