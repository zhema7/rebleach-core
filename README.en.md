<div align="center">

<img src="docs/images/logo.svg" width="88" alt="Rebleach logo" />

# Rebleach

**Turn any Windows machine into a workstation you can reach from anywhere.**

Low-latency screen, unattended agent, CLI and SSH automation, plus read-only browser viewing and recording — one protocol for all of it.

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
- **NV12 direct output**: when WGC supports it, the GPU outputs NV12 straight to the encoder, skipping BGRA read-back and
  per-pixel conversion. After three consecutive conversion failures the agent falls back to BGRA automatically
  (`REBLEACH_CAPTURE_FMT=bgra` forces the fallback path for verification).
- **High-refresh-rate throttling**: frames are dropped before GPU scaling and read-back according to the target frame rate,
  so 144 Hz displays no longer trigger a full-screen read-back per frame.
- **Adaptive backlog**: the encode queue adjusts between 60–150 ms based on RTT, loss, and queueing time instead of a fixed threshold.
- **Optional hardware encoding**: `--features hw-h264` enables Media Foundation hardware H.264 with automatic fallback to openh264.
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

### Read-only web viewer and recording
- **Web viewer**: the server issues a one-time session ticket (30 s TTL, `mode:"view"`). Open `/viewer?ticket=…` in a browser
  and receive H.264 plus PCM over the existing signaling WebSocket — no client install and no WebRTC.
- **Input injection blocked at the protocol layer**: viewers may only send `hello` / `ping` / `request_keyframe` / `media_feedback`.
  Mouse, keyboard, clipboard, terminal, and file messages are rejected by both the server and the agent.
- **RBF1 media frames**: a 22-byte header (kind / key frame / fragmentation / seq / timestamp / resolution or sample rate),
  Annex-B H.264 video, and 48 kHz stereo s16le audio, fragmented by `seq` when a frame exceeds the WS limit.
- **Standalone `rebleach-recorder`**: connect with a `mode:"record"` ticket. H.264 is muxed into MP4 **without transcoding**
  (video track only); audio is written separately as WAV or Ogg. Segments default to 300 s or 2 GiB, and reconnects resume
  from the next key frame.
- **Recording never blocks the session**: disk writes run on a separate thread with a bounded queue; slow disks only drop
  and count frames.
- **System audio**: WASAPI loopback capture resampled to 48 kHz. With the `opus` feature, audio is sent as `AFOP` packets;
  otherwise the compatible raw PCM path is used.
- **Capture pipeline mutual exclusion**: the agent never runs web push and a WebRTC controller session at the same time;
  web push pauses while a controller is connected and resumes after the last controller disconnects.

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
- Device identities are signed with **Ed25519** key pairs rather than guessable device numbers.
- **Fleets and API tokens**: `/api/v1/fleets` assigns devices and policies per fleet; API tokens and one-time session
  tickets are stored as SHA-256 digests only and can be revoked at any time.
- **Read-only viewer page**: `/viewer` is ticket-protected, and the server fans media out per device in-process so
  multiple viewers share a single encoded stream.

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
| RBF1 single-hop media | Web viewers skip WebRTC and send H.264 / PCM frames with a 22-byte header over the signaling WS; the server validates length and kind, then fans out per device |
| Transcode-free recording | H.264 Annex-B is only repackaged (Annex-B → AVCC) into MP4, avoiding the CPU cost and quality loss of a second encode |
| NV12 direct output | The GPU outputs NV12 straight to the encoder after scaling, skipping BGRA read-back and per-pixel conversion, with automatic fallback |
| Adaptive backlog | The encode queue adapts to RTT / loss / queueing time instead of a fixed threshold, balancing latency and jitter |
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
│   ├── src/rbf1.rs         RBF1 media frame format (web viewer / recorder)
│   ├── src/webviewer.rs    Read-only web push (no WebRTC)
│   ├── src/recorder.rs     Recording: MP4 muxing, WAV/Ogg, segmentation, audit
│   ├── src/audio*.rs       System audio capture (WASAPI loopback) and Opus framing
│   ├── src/hwenc.rs        Optional hardware H.264 encoding (Media Foundation)
│   ├── src/bin/            rebleach-client / rebleach-proxy / rebleach-recorder
│   └── examples/           CLI / LAN end-to-end tests
├── server/                 Signaling / management service (axum)
│   ├── src/main.rs         Signaling, management APIs (fleets / tokens / sessions / tickets), public enrollment routes
│   └── web/                Admin pages + /viewer read-only page + local mocks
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
├── docs/                   Usage and deployment documentation, plus the Phase 2 web viewer protocol
└── Cargo.toml              Workspace (Rust 2024)
```

---

## Build

Prerequisites: Rust 1.80+, WebView2 Runtime, NSIS (downloaded automatically by Tauri when packaging Windows installers).

```bash
# Core library / server
cargo build --release

# Optional: system audio over Opus (requires libopus; on Windows place opus.lib + opus.dll)
cargo build --release --features opus

# Optional: Windows hardware H.264 encoding (Media Foundation, off by default, auto-fallback)
cargo build --release --features hw-h264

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
cargo run -p rebleach-server --release -- \
  --addr 0.0.0.0:8088 \
  --db ./rebleach.db \
  --admin-user admin --admin-pass <admin-password> \
  --packages-dir ./packages \
  --public-url https://signal.example.com \
  --turn-url turn:signal.example.com:3478 \
  --turn-secret <coturn-static-auth-secret>
```

| Flag | Default | Description |
|---|---|---|
| `--addr` | `0.0.0.0:8088` | Listen address |
| `--db` | `./rebleach.db` | SQLite database (schema created on first start) |
| `--admin-user` / `--admin-pass` | `admin` / `admin` | Admin Basic Auth credentials; **change them before going live** |
| `--packages-dir` | `./packages` | Package directory, also used by `/bootstrap/agent` |
| `--public-url` | empty | Public URL used to build one-click install commands; inferred from request headers when empty |
| `--turn-url` / `--turn-secret` | empty | coturn URL and `static-auth-secret`; no TURN credentials are issued when empty |
| `--turn-ttl` | `600` | Lifetime of ephemeral TURN credentials (seconds) |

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

### Read-only viewing and recording

After issuing a one-time ticket for an online session, both the browser and the recorder connect with that ticket
and never establish WebRTC:

```powershell
# 1) Issue a view / record ticket (requires sessions:control, 30 s TTL)
curl -X POST "https://signal.example.com/api/v1/sessions/<session_id>/ticket" `
  -H "Authorization: Bearer rbt_..." -H "Content-Type: application/json" `
  -d '{"mode":"view"}'

# 2) Open in a browser (one-time ticket; record mode still displays but forbids media_feedback)
https://signal.example.com/viewer?ticket=<ticket>

# 3) Read-only recording; this binary has no path for sending input
rebleach-recorder --server wss://signal.example.com/ws --target <device_id> `
  --ticket "<record ticket>" --out ./recordings
```

Output is `rec-*.mp4` (video track only, H.264 not transcoded) plus `rec-*.wav` / `.ogg`
(48 kHz stereo). Segments default to 300 s or 2 GiB; parameter-set changes and reconnects start a new segment
at the next key frame. See the [Phase 2 web viewer protocol](docs/Phase2-WebViewer-协议.md) for the full contract.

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
- [Phase 2 · Web viewer protocol](docs/Phase2-WebViewer-协议.md)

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
