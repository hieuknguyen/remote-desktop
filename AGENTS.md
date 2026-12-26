# AGENTS.md

## Project shape

- Rust (edition 2024) Windows-first remote desktop using a Cloudflare Quick Tunnel: the same `rust-kvm.exe` is launcher, host, and viewer. There is no TURN/VPS dependency in the Windows flow; `src/signaling.rs`, `src/bin/backend.rs`, and `dist/rust-kvm-backend-*` are legacy TURN rendezvous code retained untouched.
- `src/lib.rs` gates `host`, `pairing`, `tunnel`, `viewer`, and `ws_transport` behind `#[cfg(windows)]`; `protocol`, `signaling`, and `transport` compile cross-platform for the backend.
- Bins (`autobins = false`): `rust-kvm` (`src/bin/app.rs` -> `launcher.rs`, requires `--features windows-app`) and legacy `rust-kvm-backend`. All UI text is Vietnamese and lives in `launcher.rs`.
- `HANDOFF-CLOUDFLARE.md` is the original task/acceptance handoff, not a live status report. README and source are current.

## Build and verify

- Clean-checkout helper preparation (Windows only, writes ignored `assets/cloudflared-windows-amd64.exe`):
  ```powershell
  pwsh -File scripts\prepare-cloudflared.ps1
  ```
  Pinned cloudflared `2026.12.2`, SHA-256 `6957105ACAF646BD45A85F651057BDE93738A7124DC41D6324F8ABFE530A7264`; license is `licenses/cloudflared.txt`. `build.rs` refuses Windows builds if the helper digest/license is missing or wrong, then `src/tunnel.rs` embeds both via `include_bytes!`. Do not commit or rely on `target/tools/cloudflared.bin`.
- Commands (run from repo root):
  ```powershell
  cargo fmt --check
  cargo test --locked --release --features windows-app
  cargo build --locked --release --bin rust-kvm --features windows-app
  ```
  No TURN env var is needed. `RUST_KVM_TURN_PASSWORD` is now only relevant to the legacy TURN flow.
- Tests are in `src/tunnel.rs`, `src/pairing.rs`, and `src/ws_transport.rs`. Two `#[ignore]` tests need real network: `tunnel::tests::real_cloudflared_*` (helper startup/stop) and `ws_transport::tests::real_quick_tunnel_end_to_end` (WSS through Cloudflare). Loopback tests cover wrong password, fake links, mixed/duplicate channels, concurrent viewers, oversized messages, channel disconnect, timeouts, and auth lockout. A real two-PC, two-network Quick Tunnel test is still required; `dist/rust-kvm.exe` is now the Cloudflare build and should be refreshed from `target\release\rust-kvm.exe` after rebuilding.

## Transport and tunnel invariants

- `src/tunnel.rs`: `normalize_quick_tunnel_link` accepts only canonical `https://<single-label>.trycloudflare.com` (no userinfo, port, path, query, fragment, nested labels, or `api` label) and is shared by launcher validation and cloudflared stdout/stderr parsing. Cloudflared runs as `tunnel --no-autoupdate --url http://127.0.0.1:<ephemeral-port>` from an extracted temp dir, under a Windows Job Object with `KILL_ON_JOB_CLOSE`; the host listener binds plain HTTP WebSocket on `127.0.0.1:0`, while the viewer uses `wss://` with default native-tls certificate verification.
- `src/pairing.rs`: salt is `rust-kvm-pairing-v2:{canonical hostname}` (not the old room ID). Generated passwords are 20 chars, minimum 8; never log them or put them in URLs.
- `src/ws_transport.rs`: two binary WebSocket paths `/video` and `/input`. Each channel sends a Noise `NNpsk0_25519_ChaChaPoly_BLAKE2s` initiator message whose JSON payload (`SessionHello`) contains protocol version 1, role, and a per-attempt UUID session ID. Host `SessionServer` pairs channels by the authenticated session ID, requires matching path/role, rejects duplicates/extra viewers, and sends the Noise `"ready"` response only after both channels for the session are reserved (`complete_or_store`). Do not reintroduce arrival-order pairing or sending data before both channels authenticate.
- Host limits live in `TransportConfig`: 10 s handshake, 10 s pair timeout, 20 s viewer connect timeout, 8 pending TCP connections/channels, 8 auth failures before lockout (lockout stops sharing). WS max message/frame 128 KiB, bridge chunks 16 KiB, duplex buffer 512 KiB, bounded write buffer. Any bridge task ending/erroring triggers the shared stop watch so both channels close; `SessionConnection::close`/Drop also signals stop.
- `SessionStreams` already carries `video_transport`/`input_transport` `TransportState`s; host/viewer must use them directly and must not repeat the Noise handshake. `transport.rs` exposes `initiator_handshake_state`/`responder_handshake_state` plus encrypted record framing; `write_encrypted`/`read_encrypted` max record 65,535 bytes, heartbeat 5 s / idle timeout 20 s (`protocol.rs`).
- Host session loop (`host.rs`): start tunnel -> derive key -> wait for paired viewer -> send `ShareEvent::Active` -> run video/input. On stop/tunnel exit/session end, dropping `TunnelProcess` terminates the helper tree and removes the temp dir; stopping or changing monitor/encoder settings creates a fresh link/password. `ShareEvent` is the only host->launcher update channel (`Waiting { link, password, resumed }`, `Active`, `Notice`, plus wrapper `Stopped`/`Error`).

## UI and runtime gotchas

- Opening the app must not start sharing. Host must explicitly press **Bắt đầu chia sẻ**; viewer never launches cloudflared.
- Do not use `WDA_EXCLUDEFROMCAPTURE` on the launcher: it makes the window disappear for users viewing the desktop through any screen capture/remote tooling. Keep the window normally visible, clear `share_link`/`share_password` on `Active`, and keep the 250 ms host delay in `run_connected` so the credentials are hidden before capture starts. Keep the host launcher visible (never auto-hide it) so **Dừng chia sẻ** is always usable; only the viewer hides its launcher while `control_connected`.
- Each host/viewer session spawns a thread with a 2-worker multi-thread Tokio runtime because viewer `minifb` rendering is synchronous on the `block_on` thread; a current-thread runtime stalls WebSocket I/O.
- Viewer keyboard capture uses a Windows `WH_KEYBOARD_LL` hook (`KeyboardHook` in `src/viewer.rs`) installed on the viewer loop thread; minifb's `PeekMessage` pump drives its callbacks. While the viewer HWND is foreground every keyboard event is queued via thread-local storage and suppressed from Windows so Alt+Tab/Win/Ctrl+Shift+Esc combos reach the host; `hook_key_code` maps raw VK codes (including Alt/Win, which minifb does not map) to the existing key-code strings. When focus leaves, queued/held keys are cleared so releases are sent; Ctrl+Alt+Del cannot be intercepted. If hook installation fails, code falls back to minifb `get_keys()`. Keep the pump running each frame and keep `KeyboardHook` alive for the loop.
- Status/error plumbing is string-matched: `poll_status`/`control_error_message` in `launcher.rs` depend on exact prefixes/suffixes such as `"Không kết nối được:"`, `"Đang điều khiển máy tính từ xa."`, `"Host rejected the session"`, `"Could not reach the partner through Cloudflare"`, `"The remote session ended"`. If you change `ws_transport`/viewer/host messages, update launcher mappings in the same edit. Viewer reconnect only retries `SessionInterrupted` up to 3 times; non-interrupted errors (wrong password, dead link) must not loop.
