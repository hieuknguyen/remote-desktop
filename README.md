# Rust KVM

Rust KVM is a Windows-first remote desktop prototype built around a Cloudflare Quick Tunnel. Both Windows PCs use the same `rust-kvm.exe`. The controlled PC captures its display through Windows Graphics Capture (WGC) and applies mouse and keyboard input. Video, input, and clipboard data are encrypted end to end over two authenticated WebSocket channels relayed by Cloudflare. No VPS, open port, router configuration, or separate cloudflared installation is required.

## Connection layout

```text
Viewer PC ───── WSS video + input ─────► Cloudflare edge ◄──── Quick Tunnel ──── cloudflared (managed by Rust KVM)
                                                                                    │
                                                                          127.0.0.1:<dynamic port>
                                                                                    │
                                                                              Rust KVM host
```

Opening the app does not start sharing. On the controlled PC, choose a monitor (and optionally **Cho phép encode CPU**) and press **Bắt đầu chia sẻ**. Rust KVM binds a local listener on `127.0.0.1:0`, extracts the embedded `cloudflared` helper into a temporary directory, runs it with `tunnel --no-autoupdate --url http://127.0.0.1:<port>`, and waits for a Quick Tunnel link of the form `https://<name>.trycloudflare.com`. It generates a fresh random password for that share. Link and password are displayed as two separate values, each with a copy button.

On the viewer PC, open the same EXE, paste the link and password into the two fields, and press **Bắt đầu điều khiển**. The viewer never launches `cloudflared`. **Dừng chia sẻ** on the host stays available during the whole share and cuts the session and tunnel immediately; exiting the app or changing the monitor/encoder setting also ends the tunnel and link. A new share always creates a new link and password.

The link/password fields are cleared as soon as a viewer is authenticated and the host waits briefly before starting capture, so the password is not visible on the transmitted desktop. The host remains foreground-only: there is no Windows service or auto-start.

## Build

On Windows x64, prepare the pinned `cloudflared` helper once on a clean checkout, then build the single executable:

```powershell
pwsh -File scripts\prepare-cloudflared.ps1
cargo fmt --check
cargo test --locked --release --features windows-app
cargo build --locked --release --bin rust-kvm --features windows-app
```

The preparation script downloads the pinned cloudflared `2026.12.2` Windows amd64 binary, checks its SHA-256 (`6957105ACAF646BD45A85F651057BDE93738A7124DC41D6324F8ABFE530A7264`), and stores it at `assets\cloudflared-windows-amd64.exe`. `build.rs` refuses to build Windows targets unless that exact digest and the readable license at `licenses\cloudflared.txt` are present. Both the helper and its license are embedded in the executable; at runtime the helper is extracted only under a per-session temporary directory and removed after it exits.

The output is `target\release\rust-kvm.exe`, and `dist\rust-kvm.exe` is the packaged copy of this Cloudflare build; no TURN password or other build-time environment variable is needed. The old Ubuntu rendezvous package in `dist\rust-kvm-backend-ubuntu-24.04-x86_64.tar.gz` and the `rust-kvm-backend` source/bin are retained for reference, but the Cloudflare mode does not contact that service.

## Start a session

1. On the controlled PC, open `rust-kvm.exe`, select the monitor, and press **Bắt đầu chia sẻ**. Wait until **Link Cloudflare** and **Mật khẩu** appear.
2. Send the link and password to the viewer separately (for example through two different channels). Keep the app open.
3. On the viewer PC, open the same `rust-kvm.exe`, paste the full `https://…trycloudflare.com` link and the password into the right-hand panel, and press **Bắt đầu điều khiển**.
4. When the remote window opens: F11 toggles fullscreen, Esc leaves fullscreen, and closing the window disconnects. The host can press **Dừng chia sẻ** at any time.

If an active session drops, the viewer retries up to 3 times while the same tunnel remains valid. If the host stopped sharing or the Quick Tunnel link changed, ask the host for a new link and password.

## Features and limits

- Host capture uses WGC at up to 1920×1080 and 60 fps; H.264 hardware encoding is required unless **Cho phép encode CPU** is enabled. The viewer decodes to a CPU buffer and displays it with correct aspect ratio scaling.
- Mouse movement, all five buttons, vertical scrolling, keyboard shortcuts (including Alt+Tab, Win combinations, and Ctrl/Shift/Alt combinations), held-key auto-repeat (for example holding Backspace, Delete or the arrow keys), and plain-text clipboard sync both ways (up to 8 KiB) are supported. A Windows low-level keyboard hook captures and suppresses these shortcuts locally while the viewer window is focused so they reach the host instead. Ctrl+Alt+Del is reserved by Windows and cannot be forwarded. Live IME composition is not forwarded; copy/paste text instead. Clipboard images and other formats are not synced.
- Only one authenticated viewer is allowed at a time. Two WebSocket channels (`video` and `input`) are paired by a per-connection session ID authenticated inside a Noise PSK handshake; no image, clipboard, or input data is sent until both channels are authenticated. Pairings are bounded by handshake, pairing, buffer, message-size, connection-count, and authentication-failure limits.
- The pairing key is derived with Argon2id from the normalized Quick Tunnel hostname and the random password. Noise `NNpsk0_25519_ChaChaPoly_BLAKE2s` encrypts and authenticates each channel end to end. The viewer connects with WSS using normal certificate verification. The password is never placed in a URL or written to logs.
- Cloudflare relays all session traffic; this is an application-level client/server model, not peer-to-peer UDP. Quick Tunnel URLs are temporary, have no uptime guarantee, and are intended for testing. Latency and FPS depend on the network and hardware and have not been benchmarked here.
- The host is a foreground process and accepts sequential sessions on the same link/password until sharing is stopped. When the tunnel process dies, the link is cleared and sharing stops; a new share is required.
- WGC needs a desktop surface. An unplugged monitor removed by Windows may leave nothing to capture; a virtual display driver is outside this prototype.
- If `cloudflared` cannot start, exits before producing a link, times out during startup (45 s), or exits later, the host shows a Vietnamese error and does not keep showing a stale link. Stopping sharing terminates only the helper process tree created by that session through a Windows Job Object (`KILL_ON_JOB_CLOSE`).

## Verification scope

`cargo test --locked --release --features windows-app` runs loopback tests with fake encrypted payloads for: valid pairing, wrong password, fake/invalid links, mixed or duplicate channels, concurrent viewers, oversized WebSocket messages, one-channel disconnects, handshake/connect/pairing timeouts, and authentication-failure lockout. These tests do not replace a real Quick Tunnel test between two machines on different networks, which must still be performed before release.
"# remote-desktop" 
