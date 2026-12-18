# Miryn Architecture & Integration Reference

## 1. Workspace Topology

Miryn is a clean-room Rust + Tauri v2 monorepo targeting **Windows 10/11**, **Linux (X11 / Wayland / Headless)**, and **Android (ARM64-v8a bidirectional remote control)**:

| Crate / App | Responsibility |
| :--- | :--- |
| `crates/miryn-proto` | Frozen shared protocol contract: `DeviceRecord`, `PlatformKind`, `MeshKind`, `LinkQuality`, `MeshPeer`, `ControlMessage`, `VideoFramePacket`, `AudioFramePacket`, `InputEvent`, `SshTunnelMessage`, `FileTransferMessage`, `AuthSigner` (HMAC-SHA256 tokens & 16-byte lightweight frame tags), `MeshProvider` & `AsyncTransport` traits, and length-prefixed `bincode` framing. |
| `crates/miryn-server` | Single-binary server combining Axum HTTP control plane, embedded SQLite (`sqlx` migrations + batched expired relay cleanup), `/ready` DB readiness probe, authenticated `/api/v1/relay/stats` throughput counters, NAT punch signaling, and `quinn` QUIC bidirectional stream + datagram relay with optional persistent TLS cert (`MIRYN_RELAY_CERT_DIR`). |
| `crates/miryn-mesh` | Driverless mesh adapters implementing `MeshProvider`: default `EasyTierProvider` (`--no-tun` userspace sidecar + RPC), `TailscaleProvider` (LocalAPI Unix socket / Windows named pipe), `ZeroTierProvider` (strictly local HTTP API `127.0.0.1:9993` with `authtoken.secret`), `NetBirdProvider`, `WireGuardProvider` (`.conf` parser + user-space forwarder), and `MeshManager`. |
| `crates/miryn-transport` | Dual-mode QUIC transport engine (`quinn` + `rustls` ring): Happy Eyeballs parallel route selection (`LanDirect -> MeshP2P -> ServerP2P -> MeshRelay -> ServerRelay`), MTU adaptation (`1180..=1200` on mesh tunnels), 3s keepalive / 15s idle timeout dead-peer detection, skip-double-encryption lightweight HMAC mode, QUIC multi-stream isolation, and ABR signaling. |
| `crates/miryn-media` | Cross-platform screen capture (`#[cfg(target_os = "windows")]` DXGI Desktop Duplication; `#[cfg(target_os = "linux")]` X11 XShm / Wayland PipeWire Portal / Headless auto-detection; `mock` 60fps generator), Media Foundation H.264 encoder with live `ICodecAPI` bitrate adjustment, Windows desktop lock detector (`desktop_state::is_desktop_locked()`), `4:4:4` / `4:2:0` quality modes, virtual-desktop `SendInput` / XTest-libei input injection, VDD & privacy curtain controller, and UDP port 9 WOL magic packet broadcaster. |
| `crates/miryn-ssh` | Built-in PTY shell host (`portable-pty`) and bidirectional `SshTunnelMessage` stream forwarder supporting command echo, `cols x rows` resize, and clean teardown over QUIC streams. |
| `crates/miryn-host` | Embedded dual-mode host & client session engine: parallel LAN/Mesh/IPv6/public direct probing, live AIMD adaptive bitrate & 2x2 bilinear downscaling, OS lock-aware black placeholder & automatic DXGI recovery, native Win32 clipboard, DTX silence-gated remote audio/mic, `HostCapabilities` per-stream policy, permanent & ephemeral `iroh` P2P bridges, EasyTier node-pool discovery & fixed rooms, streaming resumable file transfer, and QUIC tunnel forwarding. |
| `apps/desktop` | Tauri v2 + React 18 + TypeScript + Tailwind CSS + Zustand + `@xterm/xterm` unified desktop & Android client featuring Light/Dark themes, resilient WebCodecs GPU H.264 rendering with automatic JPEG fallback, collapsible top remote desktop bar, multi-file upload/download queue with in-flight cancel/retry, OS-lock-synced Argon2 PIN lock, PiP window, TCP/SOCKS5 tunnels, LAN Wake-on-LAN, and Android `MediaProjection` + `AccessibilityService` native bridges (`gen/android`). |

## 2. Server HTTP & QUIC Relay Contract (`miryn-server`)

### HTTP Control Plane (default `0.0.0.0:8787`)
- `GET /health` — Liveness probe returning `{ "ok": true, "node_name": "..." }`.
- `GET /ready` — Readiness probe verifying SQLite query responsiveness within 2s (`200` / `503`).
- `GET /api/v1/node` — Returns `ServerNodeInfo` (online device count, active relay count, QUIC relay address, uptime).
- `GET /api/v1/relay/stats` — Authenticated relay telemetry (`active_relays`, cumulative `forwarded_bytes`).
- `POST /api/v1/devices/register` — Registers/updates a device in SQLite, assigns a 9-digit device ID if omitted, and issues an HMAC-signed `session_token`.
- `POST /api/v1/devices/heartbeat` — Updates live LAN/mesh IPs, observed peer address, link quality, and online freshness.
- `GET /api/v1/devices` — Lists all registered devices.
- `GET /api/v1/devices/{id}` — Fetches a single device record (`404` when absent).
- `POST /api/v1/signaling/punch` — Returns target endpoint candidates plus a signed 10-minute `RelayTicket` (`scope = "relay"`).

### Server Production Env Vars
- `MIRYN_RELAY_RETENTION_DAYS` — Optional retention window (1–36500 days; default `0` disables deletion) for periodic batched cleanup of expired `relay_sessions`.
- `MIRYN_RELAY_CLEANUP_BATCH` — Batch size per 15s cleanup pass (default `500`, clamped `1..=10000`).
- `MIRYN_RELAY_CERT_DIR` — Optional directory to persist `relay-cert.der` and `relay-key.der` across restarts.
- `MIRYN_ALLOW_{DESKTOP,SSH,FILE_UPLOAD,FILE_DOWNLOAD,AUDIO,MIC,TUNNEL,CLIPBOARD}` — Granular host-side capability policy flags (all default `true`).

### QUIC Relay Plane (default `0.0.0.0:8788`, container `0.0.0.0:14433`)
- Client/Host open initial bidirectional stream and exchange `RelayConnectRequest` / `RelayConnectResponse`.
- Verified `Host` and `Client` connections matching the same `session_id` are paired to forward initial stream bytes, additional bidirectional QUIC streams, and QUIC datagrams.

## 3. Desktop Tauri IPC Commands (`apps/desktop/src-tauri`)

| IPC Command | Purpose |
| :--- | :--- |
| `get_bootstrap_state` | Hydrates local device code, platform kind, discovered devices, mesh state, and defaults. |
| `list_devices` | Refreshes merged local, mesh-discovered, and server-synced devices. |
| `set_mesh_provider_enabled` | Toggles external mesh providers (`tailscale`, `zerotier`, `netbird`, `wireguard`) in `MeshManager`. |
| `send_wol` | Broadcasts a 102-byte UDP port 9 Wake-on-LAN magic packet via `miryn-media::wol`. |
| `start_desktop_session` / `stop_desktop_session` | Starts/stops `MediaEngine` capture/encode session with `4:4:4` and VDD options. |
| `update_desktop_options` | Live-switches `SharpText444`/`SmoothMotion420`, VDD virtual display state, and Privacy Curtain blackout. |
| `get_desktop_telemetry` | Returns live frame render preview and `LatencyBreakdown` (`capture_ms`, `encode_ms`, `network_ms`, `decode_ms`, `total_ms`). |
| `ssh_open` / `ssh_write` / `ssh_resize` / `ssh_close` | Drives a real `miryn-ssh` PTY session streaming output over Tauri event `"ssh-output"` to `xterm.js`. |
| `window_minimize` / `window_toggle_maximize` / `window_close` | Controls frameless native window chrome (Windows 11 & Linux GNOME styles). |

## 4. Build, Test & Deployment Commands

```bash
# Run full Rust workspace tests (proto, server, mesh, transport, media, ssh)
cargo test --workspace

# Build desktop frontend
pnpm --dir apps/desktop build

# Build desktop debug binary (Windows/Linux)
pnpm --dir apps/desktop tauri build --debug --no-bundle

# Build signed Android ARM64 APK (requires Frostmark signing profile)
powershell -ExecutionPolicy Bypass -File .\scripts\build-android.ps1

# Build single-container server image (Control Plane + QUIC Relay + SQLite)
docker build -f deploy/Dockerfile -t miryn-node:latest .

# Launch via Docker Compose
docker compose -f deploy/docker-compose.yml up -d
```
