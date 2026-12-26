use crate::{
    pairing::{derive_pairing_key, generate_pairing_key},
    protocol::{
        ClipboardMessage, HEARTBEAT_INTERVAL, INPUT_STATUS_RECORD, InputEvent, MAX_CLIPBOARD_BYTES,
        MAX_VIDEO_SIZE, SESSION_IDLE_TIMEOUT, VIDEO_CHUNK_SIZE, VIDEO_HEARTBEAT_RECORD,
    },
    transport::{read_encrypted, write_encrypted},
    tunnel::{QuickTunnelLink, TUNNEL_STARTUP_TIMEOUT, TunnelError, TunnelProcess},
    ws_transport::{SessionServer, SessionStreams},
};
use anyhow::{Context, Result, ensure};
use arboard::Clipboard;
use enigo::{Axis, Button, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use moq_video::{
    Rate, Size,
    capture::{self, Config as CaptureConfig},
    encode::{self, Kind as EncoderKind, Sink as EncoderSink},
};
use serde::Serialize;
use snow::TransportState;
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::{Mutex, mpsc, watch},
    task::JoinSet,
    time::{MissedTickBehavior, interval, timeout},
};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput,
    },
    WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    },
};

const VIDEO_WIDTH_LIMIT: u32 = 1920;
const VIDEO_HEIGHT_LIMIT: u32 = 1080;
const VIDEO_FRAMERATE: u32 = 60;

#[derive(Serialize)]
struct VideoStart {
    config: hang::catalog::VideoConfig,
    source_width: u32,
    source_height: u32,
    source_x: i32,
    source_y: i32,
    encoder: String,
}

const MOUSE_BUTTONS: [(&str, Button); 5] = [
    ("left", Button::Left),
    ("right", Button::Right),
    ("middle", Button::Middle),
    ("back", Button::Back),
    ("forward", Button::Forward),
];

struct RemoteInput {
    enigo: Enigo,
    held_buttons: [bool; MOUSE_BUTTONS.len()],
}

impl RemoteInput {
    fn button(&mut self, name: &str, down: bool) -> Result<()> {
        if let Some(index) = MOUSE_BUTTONS.iter().position(|(code, _)| *code == name) {
            self.enigo.button(
                MOUSE_BUTTONS[index].1,
                if down {
                    Direction::Press
                } else {
                    Direction::Release
                },
            )?;
            self.held_buttons[index] = down;
        }
        Ok(())
    }
}

impl Drop for RemoteInput {
    fn drop(&mut self) {
        for ((_, button), held) in MOUSE_BUTTONS.into_iter().zip(self.held_buttons) {
            if held {
                let _ = self.enigo.button(button, Direction::Release);
            }
        }
    }
}

/// Updates sent from the host session thread to the launcher UI.
#[derive(Debug, Clone)]
pub enum ShareEvent {
    /// Tunnel is up and waiting for a viewer. Credentials are shown only in this state.
    Waiting {
        link: String,
        password: String,
        resumed: bool,
    },
    /// Both channels are authenticated and the viewer is active.
    Active,
    /// Non-fatal status text while a session is active.
    Notice(String),
    /// Sharing stopped cleanly (sent by the launcher thread wrapper).
    Stopped,
    /// Sharing failed; the message is ready to show in the UI.
    Error(String),
}

pub async fn share_while_open(
    monitor_index: usize,
    allow_software_encoder: bool,
    events: mpsc::UnboundedSender<ShareEvent>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    if *stop.borrow() {
        return Ok(());
    }

    let password = generate_pairing_key();
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("Không mở được cổng nội bộ cho Cloudflare")?;
    let local_port = listener
        .local_addr()
        .context("Không đọc được cổng nội bộ")?
        .port();

    let mut tunnel = TunnelProcess::start(local_port)?;
    let startup = timeout(TUNNEL_STARTUP_TIMEOUT, tunnel.wait_ready());
    let link: QuickTunnelLink = tokio::select! {
        _ = wait_for_stop(&mut stop) => return Ok(()),
        result = startup => match result {
            Ok(Ok(link)) => link,
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => {
                return Err(TunnelError::StartupTimeout {
                    seconds: TUNNEL_STARTUP_TIMEOUT.as_secs(),
                }
                .into());
            }
        },
    };

    let key = derive_pairing_key(&link.hostname, &password)?;
    let mut server = SessionServer::start(listener, key);
    let _ = events.send(ShareEvent::Waiting {
        link: link.url.clone(),
        password: password.clone(),
        resumed: false,
    });

    loop {
        let streams = tokio::select! {
            _ = wait_for_stop(&mut stop) => return Ok(()),
            code = tunnel.wait_exit() => {
                return Err(TunnelError::ExitedAfterReady { code }.into());
            }
            result = server.accept_session() => match result {
                Ok(streams) => streams,
                Err(error) => return Err(error.into()),
            },
        };
        if events.send(ShareEvent::Active).is_err() {
            return Ok(());
        }
        let session_result = tokio::select! {
            _ = wait_for_stop(&mut stop) => return Ok(()),
            code = tunnel.wait_exit() => {
                return Err(TunnelError::ExitedAfterReady { code }.into());
            }
            result = run_session(streams, monitor_index, allow_software_encoder, &events) => result,
        };
        if let Err(error) = session_result {
            eprintln!("Remote session ended: {error:#}");
        }
        if events
            .send(ShareEvent::Waiting {
                link: link.url.clone(),
                password: password.clone(),
                resumed: true,
            })
            .is_err()
        {
            return Ok(());
        }
    }
}

async fn wait_for_stop(stop: &mut watch::Receiver<bool>) {
    if *stop.borrow() {
        return;
    }
    loop {
        if stop.changed().await.is_err() || *stop.borrow() {
            return;
        }
    }
}

async fn run_session(
    streams: SessionStreams,
    monitor_index: usize,
    allow_software_encoder: bool,
    events: &mpsc::UnboundedSender<ShareEvent>,
) -> Result<()> {
    let SessionStreams {
        video,
        video_transport,
        input,
        input_transport,
        connection,
    } = streams;
    let result = run_connected(
        video,
        video_transport,
        input,
        input_transport,
        monitor_index,
        allow_software_encoder,
        events,
    )
    .await;
    let _ = timeout(Duration::from_secs(2), connection.close()).await;
    result
}

async fn run_connected(
    video: tokio::io::DuplexStream,
    video_transport: TransportState,
    input: tokio::io::DuplexStream,
    input_transport: TransportState,
    monitor_index: usize,
    allow_software_encoder: bool,
    events: &mpsc::UnboundedSender<ShareEvent>,
) -> Result<()> {
    println!("Cloudflare session active.");
    // Give the launcher a moment to process ShareEvent::Active and hide the
    // link/password fields before the first captured frame can be sent.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let clipboard_state = Arc::new(Mutex::new(None));
    let (input_blocked, input_feedback) = watch::channel(false);
    let mut input_tasks = JoinSet::new();
    input_tasks.spawn(receive_input(
        input,
        input_transport,
        clipboard_state.clone(),
        input_blocked,
        events.clone(),
    ));
    let video_task = send_video(
        video,
        video_transport,
        monitor_index,
        allow_software_encoder,
        clipboard_state.clone(),
        input_feedback,
    );
    tokio::select! {
        result = video_task => result,
        result = input_tasks.join_next() => result.context("Input task stopped")??,
    }
}

async fn receive_input<S>(
    mut stream: S,
    mut transport: TransportState,
    clipboard_state: Arc<Mutex<Option<String>>>,
    input_blocked: watch::Sender<bool>,
    events: mpsc::UnboundedSender<ShareEvent>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut input = RemoteInput {
        enigo: Enigo::new(&Settings::default())
            .context("Could not initialize keyboard/mouse control")?,
        held_buttons: [false; MOUSE_BUTTONS.len()],
    };
    let mut clipboard = Clipboard::new().ok();
    let mut failed = [false; 4];
    if clipboard.is_none() {
        eprintln!("Text clipboard sync is unavailable on the controlled PC.");
    }
    loop {
        let plaintext = match timeout(
            SESSION_IDLE_TIMEOUT,
            read_encrypted(&mut stream, &mut transport),
        )
        .await
        .context("Viewer input heartbeat expired (Cloudflare)")?
        {
            Ok(record) => record,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::UnexpectedEof) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let event: InputEvent =
            serde_json::from_slice(&plaintext).context("Invalid input event")?;
        let (kind, applied) = match event {
            InputEvent::Heartbeat => {
                timeout(
                    SESSION_IDLE_TIMEOUT,
                    write_encrypted(&mut stream, &mut transport, b"pong"),
                )
                .await
                .context("Could not acknowledge viewer input heartbeat")??;
                continue;
            }
            InputEvent::ClipboardText { text } => {
                if text.len() > MAX_CLIPBOARD_BYTES {
                    continue;
                }
                if clipboard.is_none() {
                    clipboard = Clipboard::new().ok();
                }
                if let Some(clipboard) = clipboard.as_mut() {
                    let mut last = clipboard_state.lock().await;
                    match clipboard.set_text(text.clone()) {
                        Ok(()) => *last = Some(text),
                        Err(error) => {
                            eprintln!("Could not update the host text clipboard: {error}")
                        }
                    }
                }
                continue;
            }
            InputEvent::MouseMove { x, y } => (0, move_pointer(x, y)),
            InputEvent::MouseButton { button, down } => (1, input.button(&button, down)),
            key @ InputEvent::Key { .. } => (2, apply_input(&mut input.enigo, key)),
            scroll @ InputEvent::MouseScroll { .. } => (3, apply_input(&mut input.enigo, scroll)),
        };
        if !failed[kind]
            && let Err(error) = &applied
        {
            eprintln!("Windows input injection failed: {error:#}");
        }
        failed[kind] = applied.is_err();
        let blocked = failed.contains(&true);
        if input_blocked.send_if_modified(|previous| {
            let changed = *previous != blocked;
            *previous = blocked;
            changed
        }) {
            let message = if blocked {
                "Windows chưa nhận thao tác. Hãy thử trên cửa sổ thông thường ở máy này."
            } else {
                "Đã khôi phục điều khiển."
            };
            let _ = events.send(ShareEvent::Notice(message.to_owned()));
        }
    }
}

fn apply_input(enigo: &mut Enigo, event: InputEvent) -> Result<()> {
    match event {
        InputEvent::MouseMove { .. } => unreachable!("pointer events are handled separately"),
        InputEvent::MouseButton { .. } => unreachable!("button events are handled separately"),
        InputEvent::Key { code, down } => {
            if let Some(key) = key_from_code(&code) {
                enigo.key(
                    key,
                    if down {
                        Direction::Press
                    } else {
                        Direction::Release
                    },
                )?;
            }
        }
        InputEvent::MouseScroll { x, y } => {
            if x != 0 {
                enigo.scroll(x, Axis::Horizontal)?;
            }
            if y != 0 {
                enigo.scroll(y, Axis::Vertical)?;
            }
        }
        InputEvent::ClipboardText { .. } => unreachable!("clipboard events are handled separately"),
        InputEvent::Heartbeat => unreachable!("heartbeats are handled separately"),
    }
    Ok(())
}

fn move_pointer(x: i32, y: i32) -> Result<()> {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    ensure!(
        width > 0 && height > 0,
        "Could not read the Windows desktop bounds"
    );
    let normalize = |position: i32, origin: i32, size: i32| {
        let relative = (i64::from(position) - i64::from(origin)).clamp(0, i64::from(size - 1));
        ((relative * 65_536 + 32_768) / i64::from(size)) as i32
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: normalize(x, left, width),
                dy: normalize(y, top, height),
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ..Default::default()
            },
        },
    };
    // Send movement through the same Windows input queue as button presses and releases.
    let count = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    ensure!(count == 1, "Could not inject Windows mouse movement");
    Ok(())
}

fn key_from_code(code: &str) -> Option<Key> {
    if code.len() == 1 {
        let c = code.chars().next()?;
        if c.is_ascii_alphanumeric() || c.is_ascii_punctuation() {
            #[cfg(target_os = "windows")]
            if let Some(key) = windows_ascii_key(c) {
                return Some(key);
            }
            #[cfg(not(target_os = "windows"))]
            return Some(Key::Unicode(c));
        }
    }
    Some(match code {
        "space" => Key::Space,
        "enter" => Key::Return,
        "backspace" => Key::Backspace,
        "delete" => Key::Delete,
        "insert" => Key::Insert,
        "tab" => Key::Tab,
        "escape" => Key::Escape,
        "pause" => Key::Pause,
        "num_lock" => Key::Numlock,
        "caps_lock" => Key::CapsLock,
        #[cfg(target_os = "windows")]
        "scroll_lock" => Key::Scroll,
        #[cfg(not(target_os = "windows"))]
        "scroll_lock" => Key::ScrollLock,
        "home" => Key::Home,
        "end" => Key::End,
        "page_up" => Key::PageUp,
        "page_down" => Key::PageDown,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "shift_l" => Key::LShift,
        "shift_r" => Key::RShift,
        "ctrl_l" => Key::LControl,
        "ctrl_r" => Key::RControl,
        "alt_l" | "alt_r" => Key::Alt,
        "meta_l" | "meta_r" => Key::Meta,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        "numpad0" => Key::Numpad0,
        "numpad1" => Key::Numpad1,
        "numpad2" => Key::Numpad2,
        "numpad3" => Key::Numpad3,
        "numpad4" => Key::Numpad4,
        "numpad5" => Key::Numpad5,
        "numpad6" => Key::Numpad6,
        "numpad7" => Key::Numpad7,
        "numpad8" => Key::Numpad8,
        "numpad9" => Key::Numpad9,
        "numpad_decimal" => Key::Decimal,
        "numpad_divide" => Key::Divide,
        "numpad_multiply" => Key::Multiply,
        "numpad_subtract" => Key::Subtract,
        "numpad_add" => Key::Add,
        _ => return None,
    })
}

#[cfg(target_os = "windows")]
fn windows_ascii_key(c: char) -> Option<Key> {
    Some(match c.to_ascii_lowercase() {
        'a' => Key::A,
        'b' => Key::B,
        'c' => Key::C,
        'd' => Key::D,
        'e' => Key::E,
        'f' => Key::F,
        'g' => Key::G,
        'h' => Key::H,
        'i' => Key::I,
        'j' => Key::J,
        'k' => Key::K,
        'l' => Key::L,
        'm' => Key::M,
        'n' => Key::N,
        'o' => Key::O,
        'p' => Key::P,
        'q' => Key::Q,
        'r' => Key::R,
        's' => Key::S,
        't' => Key::T,
        'u' => Key::U,
        'v' => Key::V,
        'w' => Key::W,
        'x' => Key::X,
        'y' => Key::Y,
        'z' => Key::Z,
        '0' => Key::Num0,
        '1' => Key::Num1,
        '2' => Key::Num2,
        '3' => Key::Num3,
        '4' => Key::Num4,
        '5' => Key::Num5,
        '6' => Key::Num6,
        '7' => Key::Num7,
        '8' => Key::Num8,
        '9' => Key::Num9,
        '\'' => Key::OEM7,
        '`' => Key::OEM3,
        '\\' => Key::OEM5,
        ',' => Key::OEMComma,
        '=' => Key::OEMPlus,
        '[' => Key::OEM4,
        '-' => Key::OEMMinus,
        '.' => Key::OEMPeriod,
        ']' => Key::OEM6,
        ';' => Key::OEM1,
        '/' => Key::OEM2,
        _ => return None,
    })
}

async fn send_video<S>(
    mut stream: S,
    mut transport: TransportState,
    monitor_index: usize,
    allow_software_encoder: bool,
    clipboard_state: Arc<Mutex<Option<String>>>,
    mut input_feedback: watch::Receiver<bool>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut clipboard = Clipboard::new().ok();
    if clipboard.is_none() {
        eprintln!("Text clipboard sync is unavailable on the controlled PC.");
    }
    let initial_clipboard = clipboard
        .as_mut()
        .and_then(|clipboard| clipboard.get_text().ok());
    *clipboard_state.lock().await = initial_clipboard;

    let displays = capture::displays()
        .await
        .context("Could not enumerate Windows displays")?;
    let display = displays.get(monitor_index).with_context(|| {
        format!("Display index {monitor_index} was not found. Select another display in Rust KVM.")
    })?;
    let source_width = display.width;
    let source_height = display.height;
    let monitor = xcap::Monitor::all()
        .context("Could not read display coordinates")?
        .into_iter()
        .find(|monitor| monitor.name().is_ok_and(|name| name == display.name))
        .with_context(|| format!("Could not find coordinates for display {}", display.name))?;
    let source_x = monitor.x().context("Could not read display x coordinate")?;
    let source_y = monitor.y().context("Could not read display y coordinate")?;
    let target = fit_size(source_width, source_height);
    let mut capture_config = CaptureConfig::default();
    capture_config.source = display.source();
    capture_config.width = Some(target.width);
    capture_config.height = Some(target.height);
    capture_config.framerate = Some(Rate::new(VIDEO_FRAMERATE, 1)?);
    capture_config.cursor = true;
    let mut capture = capture::open(&capture_config)
        .await
        .context("Could not start Windows Graphics Capture")?;

    let mut encoder_config =
        encode::Config::new(target.width, target.height, Rate::new(VIDEO_FRAMERATE, 1)?);
    encoder_config.bitrate = Some(moq_net::bandwidth::Rate::from_mbps(12));
    encoder_config.kind = if allow_software_encoder {
        EncoderKind::Auto
    } else {
        EncoderKind::Hardware
    };
    let mut rendition = encoder_config
        .probe()
        .await
        .context("Could not initialize the H.264 encoder")?;
    rendition.optimize_for_latency = Some(true);
    let mut encoder = EncoderSink::open(&encoder_config)
        .await
        .context("Could not open the configured H.264 encoder")?;
    let encoder_name = encoder.name().to_owned();
    println!(
        "Capturing {source_width}x{source_height} at ({source_x}, {source_y}) with WGC; encoding {}x{} H.264 using {encoder_name}.",
        target.width, target.height
    );
    let writer = &mut stream;
    let info = VideoStart {
        config: rendition,
        source_width,
        source_height,
        source_x,
        source_y,
        encoder: encoder_name,
    };
    let mut info_record = vec![0x01];
    info_record.extend_from_slice(&serde_json::to_vec(&info)?);
    write_encrypted(writer, &mut transport, &info_record).await?;

    let mut frame_id = 0u64;
    let mut clipboard_poll = interval(Duration::from_millis(100));
    clipboard_poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut heartbeat = interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        // Clipboard changes also need to travel when the desktop produces no new frame.
        let next_frame = tokio::select! {
            _ = heartbeat.tick() => {
                write_encrypted(writer, &mut transport, &[VIDEO_HEARTBEAT_RECORD]).await?;
                continue;
            }
            Ok(()) = input_feedback.changed() => {
                let blocked = *input_feedback.borrow_and_update();
                let record = [INPUT_STATUS_RECORD, u8::from(blocked)];
                write_encrypted(writer, &mut transport, &record).await?;
                continue;
            }
            _ = clipboard_poll.tick() => {
                sync_clipboard_to_viewer(
                    clipboard.as_mut(), &clipboard_state, writer, &mut transport,
                ).await?;
                continue;
            }
            frame = capture.read() => frame.context("Windows display capture failed")?,
        };
        let Some(mut frame) = next_frame else { break };
        if frame.size() != target {
            frame = frame
                .resize(target, &moq_video::resize::Config::default())
                .context("Could not resize the captured display frame")?;
        }
        for encoded in timeout(SESSION_IDLE_TIMEOUT, encoder.encode(frame))
            .await
            .context("H.264 encoder stopped responding")?
            .context("H.264 hardware encoding failed")?
        {
            ensure!(
                encoded.payload.len() <= MAX_VIDEO_SIZE,
                "Encoded H.264 frame exceeds the 16 MiB session limit"
            );
            let keyframe = is_h264_keyframe(&encoded.payload);
            let chunk_count = encoded.payload.len().div_ceil(VIDEO_CHUNK_SIZE);
            let chunk_count = u16::try_from(chunk_count).context("Too many video chunks")?;
            let timestamp_us = u64::try_from(encoded.timestamp.as_micros())
                .context("Encoded frame timestamp is out of range")?;
            let mut header = Vec::with_capacity(24);
            header.push(0x10);
            header.extend_from_slice(&frame_id.to_be_bytes());
            header.extend_from_slice(&timestamp_us.to_be_bytes());
            header.extend_from_slice(&(encoded.payload.len() as u32).to_be_bytes());
            header.extend_from_slice(&chunk_count.to_be_bytes());
            header.push(u8::from(keyframe));
            write_encrypted(writer, &mut transport, &header).await?;

            for (index, data) in encoded.payload.chunks(VIDEO_CHUNK_SIZE).enumerate() {
                let mut chunk = Vec::with_capacity(11 + data.len());
                chunk.push(0x11);
                chunk.extend_from_slice(&frame_id.to_be_bytes());
                chunk.extend_from_slice(&(index as u16).to_be_bytes());
                chunk.extend_from_slice(data);
                write_encrypted(writer, &mut transport, &chunk).await?;
            }
            frame_id = frame_id.wrapping_add(1);
        }
    }
    Ok(())
}

async fn sync_clipboard_to_viewer<W>(
    clipboard: Option<&mut Clipboard>,
    clipboard_state: &Arc<Mutex<Option<String>>>,
    writer: &mut W,
    transport: &mut TransportState,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let Some(clipboard) = clipboard else {
        return Ok(());
    };
    let text = {
        let mut last = clipboard_state.lock().await;
        let Ok(text) = clipboard.get_text() else {
            return Ok(());
        };
        if last.as_deref() == Some(text.as_str()) {
            return Ok(());
        }
        *last = Some(text.clone());
        text
    };
    if text.len() > MAX_CLIPBOARD_BYTES {
        eprintln!(
            "Clipboard text is {} bytes; sync limit is {} bytes.",
            text.len(),
            MAX_CLIPBOARD_BYTES
        );
        return Ok(());
    }
    let mut record = vec![0x02];
    record.extend_from_slice(&serde_json::to_vec(&ClipboardMessage { text })?);
    write_encrypted(writer, transport, &record).await
}

fn fit_size(width: u32, height: u32) -> Size {
    let scale = (VIDEO_WIDTH_LIMIT as f64 / width as f64)
        .min(VIDEO_HEIGHT_LIMIT as f64 / height as f64)
        .min(1.0);
    let width = ((width as f64 * scale) as u32 & !1).max(2);
    let height = ((height as f64 * scale) as u32 & !1).max(2);
    Size::new(width, height)
}

fn is_h264_keyframe(payload: &[u8]) -> bool {
    let mut index = 0;
    while index + 3 < payload.len() {
        let prefix = if payload[index..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if payload[index..].starts_with(&[0, 0, 1]) {
            3
        } else {
            index += 1;
            continue;
        };
        if index + prefix < payload.len() && payload[index + prefix] & 0x1f == 5 {
            return true;
        }
        index += prefix;
    }
    false
}
