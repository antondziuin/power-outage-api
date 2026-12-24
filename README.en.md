# power-outage-api

[Українська](README.md) | **English**

Standalone **Rust** HTTP, WebSocket, and MCP API server for Ukrainian power outage schedules, address-level outage lookups, client subscriptions, and remote headless-Chromium workers.

## Architecture

Use the operator feed for Mykolaiv notifications. Keep eos-mykolaiv and eos-kirovohrad for comparison. An aggregator can drop possible outages or report power when data is missing. An empty grid alone does not establish cancellation.

To check the undated actual-gpv-graphs JSON response from [Kirovohradoblenergo](https://kiroe.com.ua/electricity-blackout), pipe it into `cargo run -p oe-outage-rs --features port-only --example kiroe_check`. The offline example validates 12 queues of 48 half-hours and preserves possible outages (10). It distinguishes unconfirmed_clear from no_data and never triggers notifications.

This repository is a unified Cargo workspace containing two binaries and their supporting library crates:

- **`apps/dtek-data-api`** — Pure-Rust HTTP/MCP/WebSocket API server (`core` mode by default):
  - **Multi-provider outage polling**: DTEK (Kyiv, Kyiv Oblast, Dnipro, Odesa, Donetsk), Mykolaivoblenergo, OE Outage Data (12 regional operators) and [eos_ua](https://github.com/oldevnet/eos_ua) (6 schedule feeds), plus optional Kyiv Digital (KD) and YASNO push/API integrations.
    Use `?source=eos-vinnytsia` or another eos- ID from the [catalog](sources.example.json) for regional schedules. Chernivtsi uses GPV1–GPV12. The eos-mykolaiv feed is independent of the native mykolaiv source.
  - **Address & schedule engine**: street/building catalog, regional address lookups, live outage state, manual group overrides, and fallback schedules.
  - **Public, Client, Bot & Integration APIs**: REST endpoints with OpenAPI/Swagger UI & ReDoc, Telegram WebApp client auth, service integration feeds, and optional MQTT push notifications.
  - **Read-only MCP server**: Streamable HTTP Model Context Protocol (`/mcp`) on a dedicated host (`POWER_MCP_HOST`) with revocable SHA-256 hashed bearer tokens.
  - **Remote Worker Coordinator**: WebSocket coordinator (`/api/workers/v1/ws`) for offloading headless-Chromium fetches to low-RAM remote workers with automatic local overflow.
  - **Web UI (`web/`)**: public outage viewer, Telegram client portal, admin console, MCP admin console, and Swagger/ReDoc documentation.
- **`apps/dtek-remote-worker`** — Memory-aware remote headless-Chromium worker designed for low-RAM Linux hosts (e.g., 1 GB VMs), connecting back to `dtek-data-api` over WebSocket with RAM/swap admission guards and optional ProxyHub / home-proxy egress.
- **`crates/*`** — Modular domain, storage (SQLite via `rusqlite`), HTTP/TLS, CDP browser automation, proxy pool, and MCP crates.

## Requirements

- **Rust**: pinned via [`rust-toolchain.toml`](rust-toolchain.toml) (`1.100.0`, edition `2024`).
- **Chromium / Chrome** (optional): required only when `DTEK_FETCHER=browser` or `DTEK_FETCHER=auto`, or when running `dtek-remote-worker`.
- SQLite is bundled via `rusqlite` (no external `libsqlite3` required).

## Quickstart

### 1. Build & Test

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bins
```

Binaries are produced at:
- `target/release/dtek-data-api`
- `target/release/dtek-remote-worker`

### 2. Configure and Run `dtek-data-api`

`dtek-data-api` runs in pure-Rust `core` mode by default and enforces an explicit safety envelope: every data path must be an absolute path outside the repository's `data/` folder, and every background worker switch must be explicitly set.

Copy `.env.example`, populate absolute paths (e.g. under `/var/lib/power-outage-api`), export the variables, and start the server:

```bash
mkdir -p /var/lib/power-outage-api/{backups,browser,logs}
cp .env.example .env
# Edit .env with your host paths and settings, then:
set -a && source .env && set +a
./target/release/dtek-data-api
```

Check CLI options:

```bash
./target/release/dtek-data-api --help
./target/release/dtek-remote-worker --help
```

### 3. Configure and Run `dtek-remote-worker` (Optional)

Enable the worker coordinator on `dtek-data-api` (`POWER_WORKERS_ENABLED=1`, `POWER_WORKER_TOKEN=<secret>`), then run on the worker host:

```bash
DTEK_WORKER_ID=worker-eu-1 \
DTEK_WORKER_SERVER_WS_URL=wss://power-api.example.invalid/api/workers/v1/ws \
DTEK_WORKER_TOKEN=<secret> \
./target/release/dtek-remote-worker
```

## Key Environment Variables (`dtek-data-api`)

| Variable | Description |
| --- | --- |
| `POWER_API_HOST` | Bind IP address (default `127.0.0.1`) |
| `PORT` / `HTTP_PLATFORM_PORT` | Bind port (default `8080`) |
| `POWER_WEB_ROOT` | Path containing `web/` assets (`POWER_ORIGINAL_ROOT` kept as fallback alias) |
| `POWER_OUTBOUND` | Outbound network guard: `any` (production) or `loopback` (isolated testing) |
| `DTEK_DB_PATH`, `KD_DB_PATH`, `YASNO_DB_PATH` | Absolute paths to SQLite databases |
| `POWER_ADMIN_PASSWORD_FILE` | Absolute path to admin password file |
| `POWER_BACKUP_DIR`, `POWER_BROWSER_STATE_DIR` | Absolute paths for DB backups and browser state |
| `POWER_SOURCES_FILE` | Absolute path to provider sources JSON (see [`sources.example.json`](sources.example.json)) or empty for built-in catalog |
| `POWER_MCP_HOST` | Hostname for dedicated read-only `/mcp` Streamable HTTP endpoint (default `mcp.example.invalid`, empty to disable) |
| `POWER_WORKERS_ENABLED`, `POWER_WORKER_TOKEN` | Enable remote worker WebSocket coordinator and shared bearer secret |
| `DTEK_FETCHER` | Fetch mode: `http`, `browser`, or `auto` |

See [`.env.example`](.env.example) for the complete list of required worker switches and optional integrations.

### Address polling intervals

Each source with active streets tracks the last hour independently. If HTTP 403 or 429 responses occur in at least three of four quarter-hour periods including the latest, and account for at least 5% of 40 or more responses, the service raises the delay by one step. At 1% or less it lowers the delay. The adjustment changes at most once per hour and is capped at five seconds or less based on the number of scheduled streets. Sampling starts over after a restart.

### Optional relay

On Unix, set `POWER_MOBILE_SOCKET` to an absolute path to a separate trusted relay socket. The feature is off by default. Before sending an HTTP request, the bridge can try the relay for allowlisted hosts on port 443. HTTP 403 and 429 responses are never replayed through the relay. Administrators can see daily usage in the workers view.

In the workers and phones tab, an administrator can approve requests, add a device by code, rename it or revoke access. The view shows the selected provider network and daily usage for each phone. Management requires a compatible relay supporting `MANAGE` on its private socket.

## Deployment Templates

Example production templates are provided under `deploy/`:
- [`deploy/systemd/dtek-data-api.service.example`](deploy/systemd/dtek-data-api.service.example)
- [`deploy/systemd/dtek-remote-worker.service.example`](deploy/systemd/dtek-remote-worker.service.example)
- [`deploy/nginx/power-api.conf.example`](deploy/nginx/power-api.conf.example)

## Security

Please review [`SECURITY.md`](SECURITY.md) before deploying to production or reporting a vulnerability.

## License

This project is licensed under the **GNU General Public License v3.0** (`GPL-3.0-only`). See [`LICENSE`](LICENSE) for the full license text.
