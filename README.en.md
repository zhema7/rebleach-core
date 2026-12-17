<div align="center">

<img src="docs/images/logo.svg" width="88" alt="Rebleach logo" />

# Rebleach

**Turn any Windows machine into a workstation you can reach from anywhere.**

Low-latency screen, unattended agent, CLI and SSH automation — one protocol for all of it.

[简体中文](README.md) · [Usage guide](docs/Rebleach-Usage.md) · [Server setup](#run-the-server) · [CLI access](#ssh-access-from-the-cli)

![version](https://img.shields.io/badge/version-0.4.2-2dd4bf)
![platform](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-0b1220)
![rust](https://img.shields.io/badge/Rust-2024-orange)
![license](https://img.shields.io/badge/license-PolyForm%20Strict%201.0-blue)

</div>

> This project is intended for remote management of **your own devices or devices you are explicitly
> authorized to access**. Do not use it for unauthorized remote control.

## Preview

<p align="center">
  <img src="docs/images/connect.png" width="49%" alt="Connect page: quick connect, recent devices, LAN discovery" />
  <img src="docs/images/session.png" width="49%" alt="Remote session: floating toolbar and link status" />
</p>

<p align="center"><sub>Left: connect page · Right: remote session (illustrative)</sub></p>

## Why Rebleach

| Capability | What it gives you |
|---|---|
| **Gets through** | P2P hole punching first, TURN only as fallback; direct LAN mode on the same subnet; automatic reconnect and session keep-alive while locked. |
| **Keeps up** | WGC → DXGI → GDI capture fallback; GPU downscaling + H.264 encoding; frame-pool reuse for 1080p, so machines without a discrete GPU still stream. |
| **Stays manageable** | Windowless tray agent + Windows service; one-time enrollment tokens; devices, grants, audit and package delivery in the built-in admin UI. |
| **Automates** | `exec` remote commands, `tunnel` port forwarding, OpenSSH ProxyCommand, Ansible inventory, terminal recording and replay. |

## Three steps

1. **Install the agent** — run the Rebleach Agent installer, then copy its ID and PIN from the tray menu.
2. **Connect** — open Rebleach Controller, enter the ID and the PIN.
3. **Automate** — `rebleach-client exec <device> -- "hostname"`, or generate an SSH config with `setup`.

> Build from source: [Build](#build). Server and one-click enrollment: [Run the server](#run-the-server).

---

## Features

### Remote screen
- **Automatic three-tier capture fallback**: Windows Graphics Capture (WGC) → DXGI Desktop Duplication (DDA) → GDI `BitBlt`,
  so even older systems without a GPU or WGC can still produce frames.
- **GPU downscaling + H.264 encoding**: captured textures are scaled to the target resolution on the GPU before encoding,
  avoiding per-pixel CPU copies. Bitrate and frame rate are adjustable at runtime.
- **Multi-monitor support**: switch the capture target from the controller's dropdown; virtual displays are marked with `💻`.
- **Remote virtual display management**: the agent plugs/unplugs virtual monitors via the usbmmidd driver's `IOCTL_PLUG`.
  New displays are automatically placed to the right of the physical screen, preventing coordinate gaps that make the
  cursor "hit a wall" between monitors.

### Remote input
- **Mouse / keyboard injection** (Win32 `SendInput`): DPI-aware coordinate translation that adds the origin offset of the
  currently captured display in the virtual desktop, so clicks stay accurate with multiple monitors and 200% scaling.
- **Bidirectional clipboard sync** with loop suppression, so the two sides do not overwrite each other repeatedly.
- **Lock-screen unlock**: works together with a UIAccess helper process to inject input on the secure desktop.
- **System key combinations** such as Ctrl+Alt+Del, plus wheel and drag operations.

### Connectivity
- **WebRTC P2P first**: direct connections are used whenever ICE hole punching succeeds; TURN relaying is only used as a fallback.
- **Multiple STUN candidates** improve direct-connect success rates behind symmetric NAT.
- **LAN direct mode**: UDP broadcast discovery plus a built-in mini signaling server on the agent. Devices on the same subnet
  can connect without a public server and authenticate with a LAN passcode.
- **Automatic reconnect** and session keep-alive while the screen is locked (the session is not torn down, so no re-registration is needed after unlock).

### Terminal and CLI automation
- **`exec`**: run one-off remote commands and get the agent's real exit code and plain-text output
  (UTF-8 is set automatically; no ANSI escape sequences).
- **`tunnel`**: map loopback / private-network ports on the agent to `127.0.0.1` on your machine. Destinations are restricted
  to private addresses so the agent cannot be abused as a public jump host.
- **`rebleach-proxy`**: a pure protocol bridge for OpenSSH `ProxyCommand`. SSH into the agent without a public IP or an open port 22.
- **`setup` / `ssh-config` / `inventory`**: generate an operator key and register its public key with the server, render
  `~/.ssh/config.d/rebleach.conf`, and emit an Ansible inventory.
- **Terminal recording**: asciicast v2 by default, with plain-text replay via `term-replay` for searching and auditing.

### Enrollment and one-click deployment
- **Enrollment tokens**: one-time, expiring tokens generated from the admin UI and revocable at any time.
- **One-click install**: run `irm "<server>/bootstrap/install.ps1?token=<token>" | iex` on the target machine to download,
  enroll, and silently install the agent.
- **Centralized key distribution**: controller public keys are stored on the server; agents sync `ssh_authorized_keys`
  every 60 seconds, so authorization changes require no reinstall or restart.

### Server and administration
- Signaling / management service built on `axum`: device registration, online status, grants, audit logs, and package distribution.
- **Built-in admin pages** under `/admin` for devices, grants, packages, audit, and access configuration, protected by Basic Auth.
- **TURN REST ephemeral credentials**: the server signs short-lived TURN accounts with `static-auth-secret`, so long-term
  secrets never reach clients.
- **Platform skeleton (Phase 1)**: multi-tenancy (`tenants`), fleets with inherited policy (`fleets`), sessions with
  single-use 30-second tickets, and `rbt_*` API tokens (scopes / expiry / revocation) — all in the same SQLite file,
  with automatic in-place upgrades of existing databases.
- Device identities are signed with **Ed25519** key pairs rather than guessable device numbers.

### Packaging and updates
- Tauri produces two separate installers: `Rebleach Controller` and `Rebleach Agent`.
- The agent installer registers a Windows service and creates a tray auto-start entry; driver components are installed
  with administrator privileges through NSIS hooks.
- **Signed auto-update**: minisign key pairs plus NSIS passive install; updates with invalid signatures are rejected.

---

## Technical highlights

| Highlight | Description |
|---|---|
| Signaling/media separation | H.264 frames bypass Tauri IPC and are streamed to the frontend over a local `127.0.0.1` WebSocket binary channel, avoiding JSON serialization and base64 CPU overhead |
| Capture buffer reuse | Frame pool plus read-back buffer pool reuse allocated `Vec`s per frame, avoiding ~9 MB allocations per frame at 1080p |
| Session 0 → user session | The service runs as SYSTEM and spawns the tray agent in the logged-in session with `CreateProcessAsUser`, combining boot auto-start / windowless operation with access to the real desktop |
| DPI-correct input injection | The capture side sends the "encoded frame → physical coordinates" scale and screen origin to the injection module via `set_mapping` |
| Display layout API | Virtual display layout uses `QueryDisplayConfig` + `SetDisplayConfig` (path/mode arrays) instead of `ChangeDisplaySettingsEx`, which IDD drivers may roll back |
| WOW64 safety | 32-bit processes that need 64-bit PowerShell use `Sysnative` to avoid `SysWOW64` redirection pitfalls |
| Dual-role split | The same crate supports `controller` (GUI) and `agent` (tray/service) builds via feature flags, sharing the `client` protocol library |

---

## Repository layout

```
rebleach-core/
├── client/                 Cross-platform core library (session, WebRTC, capture, injection, protocol) + CLI
│   ├── src/cli.rs          CLI subcommands (exec / tunnel / ssh-config / setup ...)
│   ├── src/sshd.rs         Built-in SSH server and authorized-key sync
│   ├── src/bin/            rebleach-client / rebleach-proxy
│   └── examples/           CLI / LAN end-to-end tests
├── server/                 Signaling / management service (axum)
│   ├── src/main.rs         Server and public enrollment routes (/bootstrap/*, /agent/ssh-keys)
│   └── web/                Admin pages (devices / grants / packages / audit / access)
├── app/
│   ├── src-tauri/          Tauri controller and agent
│   │   ├── src/
│   │   │   ├── controller.rs     Controller session and media channel
│   │   │   ├── agent.rs          Agent session loop
│   │   │   ├── agent_app.rs      Tray agent
│   │   │   ├── service.rs        Windows service
│   │   │   ├── child.rs          CreateProcessAsUser session spawning
│   │   │   ├── virtual_display.rs Virtual display add/remove and layout
│   │   │   └── lan.rs            LAN direct mode
│   │   ├── nsis/                 NSIS installer hooks
│   │   └── resources/            Bundled resources (including virtual display scripts)
│   ├── ui/                 Controller frontend (vanilla HTML/JS)
│   ├── ui-agent/           Agent empty window
│   └── ui-shim/            UIAccess helper process
├── docs/                   Usage and deployment documentation (Chinese)
└── Cargo.toml              Workspace (Rust 2024)
```

---

## Build

Prerequisites: Rust 1.80+, WebView2 Runtime, NSIS (downloaded automatically by Tauri when packaging Windows installers).

```bash
# Core library / server
cargo build --release

# Controller installer
cd app
cargo tauri build

# Agent installer (tray-only agent)
cd app
cargo tauri build --config src-tauri/tauri.agent.conf.json \
  -- --no-default-features --features agent
```

### Run the server

```bash
# Prefer environment variables for secrets: they stay out of ps / unit files / shell history
export REBLEACH_ADMIN_PASS='<admin-password>'
export REBLEACH_TURN_SECRET='<coturn-static-auth-secret>'

cargo run -p rebleach-server --release -- \
  --addr 127.0.0.1:8088 \
  --db ./rebleach.db \
  --admin-user admin \
  --packages-dir ./packages \
  --public-url https://signal.example.com \
  --turn-url turn:signal.example.com:3478
```

| Flag | Default | Description |
|---|---|---|
| `--addr` | `0.0.0.0:8088` | Listen address. Behind Caddy prefer `127.0.0.1:8088` and never expose 8088 publicly |
| `--db` | `./rebleach.db` | SQLite database (schema created on first start, WAL enabled automatically) |
| `--admin-user` / `--admin-pass` | `admin` / `admin` | Admin Basic Auth credentials. **The server refuses to start with the default `admin/admin`** (see below) |
| `--packages-dir` | `./packages` | Package directory, also used by `/bootstrap/agent` |
| `--public-url` | empty | Public URL used to build one-click install commands; **set it explicitly in production** (otherwise inferred from request headers) |
| `--turn-url` / `--turn-secret` | empty | coturn URL and `static-auth-secret`; no TURN credentials are issued when empty |
| `--turn-ttl` | `600` | Lifetime of ephemeral TURN credentials (seconds) |
| `--max-clients` | `10000` | Global concurrent WebSocket limit; extra handshakes get 503 (`ws_rejected`) |
| `--ws-queue` | `256` | Per-connection outbound queue depth; full queue means a slow peer, messages are dropped and counted in `outbound_dropped` |
| `--ws-max-frame` | `262144` | WebSocket frame/message size limit in bytes (256 KiB) |
| `--register-per-min` | `60` | Device registrations per source IP per minute (first `X-Forwarded-For` entry); 0 disables |
| `--presence-flush-ms` | `5000` | Batch interval for persisting `last_seen`/`busy` (minimum 200ms) |
| `--allow-insecure-defaults` | off | Allow `admin/admin` at startup; local development only |

Environment variables: `REBLEACH_ADMIN_PASS` and `REBLEACH_TURN_SECRET` map to `--admin-pass` and `--turn-secret`.

#### Startup safety check

With the default `admin/admin` password the server exits immediately (exit code 1):

```
Error: refusing to start: admin password is still the default admin/admin ...
```

Use `--allow-insecure-defaults` only for local debugging. Passwords shorter than 8 characters log a warning.

#### Operational endpoints

| Endpoint | Auth | Purpose |
|---|---|---|
| `/health` | none | Liveness + database probe (503 `db_unavailable` when SQLite is unusable) |
| `/api/v1/status` | Basic Auth | Runtime counters: online connections, `pending_presence_writes`, `ws_accepted/rejected`, `outbound_dropped`, `audit_failures`, `audit_throttled`, `session_end_blocked` |
| `/api/v1/devices` | Basic Auth | Device list; `online` comes from the in-process connection table, `last_seen`/`busy` reflect in-memory state |

Admin mutations only accept their proper method: revoking a grant is `DELETE /api/v1/grants/{id}`; `GET` on the same path returns **405** (prevents Basic-Auth CSRF from a plain link/image).

#### AI audit ingest (`POST /api/v1/ai/audit`)

Lets an AI agent/sidecar ship hash-chained operation audit events with at-least-once retry and idempotent dedup.

```bash
# Prefer environment variables so the token stays out of ps / unit files / logs
export REBLEACH_AI_AUDIT_TOKEN='<long-random-token>'   # empty = endpoint disabled
# optional: --ai-audit-max-batch 500  --ai-audit-max-body 2097152

curl -sS -X POST https://signal.example.com/api/v1/ai/audit \
  -H "Authorization: Bearer $REBLEACH_AI_AUDIT_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"stream_id":"agent-200000002","events":[
        {"seq":1,"ts":1760000000,"prev_hash":"","hash":"<hex64>","kind":"tool_call","payload":{"tool":"screenshot"}},
        {"seq":2,"ts":1760000001,"prev_hash":"<hex64 = seq1.hash>","hash":"<hex64>","kind":"tool_result","payload":{}}]}'
# => {"accepted":2,"duplicates":0}
```

Semantics and limits:

| Item | Rule |
|---|---|
| Auth | `Authorization: Bearer <token>` only; admin Basic Auth does **not** work; **503** when no token is configured, **401** on mismatch (token is never logged or echoed) |
| `seq` | Must strictly increase inside a batch, and be greater than the stream's last stored seq (replays excepted) |
| `prev_hash` | Must equal the previous event's `hash`; the first event of a stream may use an empty string or all zeros (`"0"*n`) |
| Duplicates | Same `stream_id + seq` with the same `hash` → ignored and counted in `duplicates` (safe to replay a whole batch) |
| Conflict | Same `stream_id + seq` with a different `hash` → **409** (treated as chain tampering) |
| Broken chain / bad order | **422**, and the **whole batch is rolled back** (no partial accept) |
| Field checks | `hash`/`prev_hash` must be hex (≤128 chars), `stream_id` 1..=128 printable ASCII, `kind` 1..=64 |
| Batch size | More than `--ai-audit-max-batch` (default 500) events → **413** |
| Body size | Larger than `--ai-audit-max-body` (default 2 MiB) → **413** |
| Storage | Table `ai_audit(stream_id, seq, ts, prev_hash, hash, kind, payload_json, received_at)`, primary key `(stream_id, seq)` |
| Observability | `/api/v1/status` exposes `ai_audit_accepted` / `ai_audit_duplicates` / `ai_audit_rejected` |

The endpoint only enforces chain integrity and idempotency; it does not verify event signatures. If authenticity matters,
sign the payload on the AI side or restrict the route to internal networks at the reverse proxy.

#### Shutdown and backup

- `SIGTERM`/`Ctrl-C` triggers a graceful stop: stop accepting connections → flush pending presence → reset `busy` → `PRAGMA wal_checkpoint(TRUNCATE)`. Logs print `收到停机信号` and `服务已停止`.
- WAL mode adds `rebleach.db-wal` / `rebleach.db-shm`. **Back up with SQLite's online backup**, do not just copy the main file:
  ```bash
  sqlite3 ./rebleach.db ".backup './backup-$(date +%F).db'"
  ```
- `audit`, `enroll_tokens` and `grants` are never pruned automatically; add your own retention/archival job.

Admin pages (Basic Auth):

| Page | Purpose |
|---|---|
| `/admin/devices` | Device list and online status |
| `/admin/grants` | Controller ↔ device grants |
| `/admin/packages` | Package center |
| `/admin/audit` | Audit log |
| `/admin/access` | Enrollment tokens and controller public keys |

### Enroll an agent (one-click install)

1. Open `/admin/access` and generate an enrollment token (15 minutes / 1 hour / 24 hours). You get a one-time token.
2. On the target machine, open PowerShell as administrator:

   ```powershell
   irm "<server>/bootstrap/install.ps1?token=<token>" | iex
   ```

3. The script exchanges the token at `/bootstrap/claim` for a device ID, downloads the agent package, and installs it silently.

Tokens are single-use and expire automatically. Unused tokens can be deleted at any time; deleting a used token returns 404.
Place an `.exe` installer whose filename contains both `rebleach` and `agent` in `--packages-dir`, otherwise
`/bootstrap/agent` returns 404.

### SSH access from the CLI

```powershell
# First run: generate an operator key, register the public key, write the ssh config
rebleach-client --server wss://signal.example.com/ws setup --device <controller_id> --user admin --pass <password>

# Later: re-render the config after grants change
rebleach-client --server wss://signal.example.com/ws ssh-config --controller <controller_id>

# Connect
ssh rbl-<device_id>
```

`setup` will:

- create (or reuse) an operator key at `%APPDATA%\rebleach\ssh\<controller_id>.key`;
- register the public key through `POST /api/v1/ssh-keys`;
- render `~/.ssh/config.d/rebleach.conf` from active grants returned by `GET /api/v1/grants`, and make sure
  `~/.ssh/config` contains `Include ~/.ssh/config.d/*.conf`.

The agent syncs authorized keys from `/agent/ssh-keys` every 60 seconds into `ssh_authorized_keys`, so new grants take
effect within one minute without restarting the service. See the [usage guide](docs/Rebleach-Usage.md) for the full
walkthrough.

---

## Configuration notes (replace as needed for your deployment)

- **Default signaling address**: injected at build time via an environment variable; a placeholder is used when unset:

  ```bash
  REBLEACH_DEFAULT_SERVER=wss://your-server.example.com/ws cargo build --release
  ```

- **Auto-update endpoints**: the endpoints in `tauri.conf.json` / `tauri.agent.conf.json` are placeholders; replace them with your own update service URL at deployment time. The update signing key is provided by `TAURI_SIGNING_PRIVATE_KEY` at build time and is **never committed**.
- **STUN / TURN**: public STUN is used by default. For production, run your own coturn and issue short-lived credentials
  through the server's `--turn-url` / `--turn-secret`.
- **TLS root certificates**: `app/src-tauri/certs/rebleach-root.crt` and `client/certs/rebleach-root.crt` are **public
  certificates** (used to verify the chain). Replace them with your own CA certificate.
- **Virtual display driver**: usbmmidd is third-party software. The repository only contains the invocation scripts;
  place the driver files yourself. See [virtual-display/README.md](app/src-tauri/resources/virtual-display/README.md).

---

## Notes

- The repository contains no private keys, tokens, or device identifiers. Addresses in the documentation are examples;
  substitute your own for real deployments.
- Device identity keys are generated locally on first run and stored only in the user data directory.

## Documentation

- [Usage guide (English: GUI / CLI / SSH / server enrollment)](docs/Rebleach-Usage.md)
- [使用说明（简体中文）](docs/Rebleach-使用说明.md)

## License

This project is licensed under the [PolyForm Strict License 1.0.0](LICENSE). The source is publicly visible, but this is
**not an OSI-approved open-source license**.

| Action | Allowed |
|---|---|
| Personal study, research, testing, noncommercial use | ✅ Yes |
| Internal use by nonprofits, educational / research / government institutions | ✅ Yes |
| Commercial use, production use inside a company | ❌ Written permission required |
| Copying, distribution, redistribution | ❌ Written permission required |
| Modification, derivative works, building on this project | ❌ Written permission required |

For commercial licensing, derivative development, or distribution, contact the author via GitHub
[@zhema7](https://github.com/zhema7) to obtain written permission.

Third-party components (such as `app/ui/vendor/xterm` and the usbmmidd scripts/drivers) remain under their own licenses
and are not affected by this project's license.

Copyright (c) 2026 zhema7. All rights not expressly granted are reserved.
