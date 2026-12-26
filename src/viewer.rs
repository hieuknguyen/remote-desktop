use crate::{
    protocol::{
        ClipboardMessage, HEARTBEAT_INTERVAL, INPUT_STATUS_RECORD, InputEvent, MAX_CLIPBOARD_BYTES,
        MAX_VIDEO_SIZE, SESSION_IDLE_TIMEOUT, VIDEO_HEARTBEAT_RECORD,
    },
    transport::{read_encrypted, write_encrypted},
    tunnel::QuickTunnelLink,
    ws_transport,
};
use anyhow::{Context, Result, ensure};
use arboard::Clipboard;
use bytes::Bytes;
use hang::catalog::VideoConfig;
use minifb::{Key as UiKey, MouseMode, ScaleMode, Window, WindowOptions};
use moq_net::Timestamp;
use moq_video::{
    Output,
    decode::{self, Sink as DecoderSink},
};
use serde::Deserialize;
use snow::TransportState;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicIsize, Ordering},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, split},
    sync::{mpsc, watch},
    time::{MissedTickBehavior, interval, timeout},
};

#[cfg(windows)]
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
        },
        WindowsAndMessaging::{
            BringWindowToTop, CallNextHookEx, GWL_STYLE, GetForegroundWindow, GetSystemMetrics,
            GetWindowLongPtrW, GetWindowRect, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, SM_CXSCREEN,
            SM_CYSCREEN, SM_SWAPBUTTON, SWP_FRAMECHANGED, SWP_NOOWNERZORDER, SWP_NOZORDER,
            SWP_SHOWWINDOW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
            SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
            WM_SYSKEYDOWN, WM_SYSKEYUP, WS_OVERLAPPEDWINDOW, WS_POPUP,
        },
    },
};

struct DisplayFrame {
    width: usize,
    height: usize,
    source_width: u32,
    source_height: u32,
    source_x: i32,
    source_y: i32,
    pixels: Vec<u32>,
}

const MOUSE_BUTTONS: [&str; 5] = ["left", "right", "middle", "back", "forward"];
const VIEWER_TITLE: &str = "Rust KVM — Qua Cloudflare — F11: toàn màn hình, Esc: thoát";
const KEY_REPEAT_DELAY: Duration = Duration::from_millis(500);
const KEY_REPEAT_INTERVAL: Duration = Duration::from_millis(33);

struct HookKeyEvent {
    vk: u16,
    scan: u16,
    extended: bool,
    down: bool,
}

thread_local! {
    static HOOK_KEY_EVENTS: RefCell<Vec<HookKeyEvent>> = const { RefCell::new(Vec::new()) };
}

static KEYBOARD_HOOK_HWND: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let target = KEYBOARD_HOOK_HWND.load(Ordering::Relaxed);
        if target != 0 {
            let foreground = unsafe { GetForegroundWindow() }.0 as isize;
            if foreground == target {
                let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
                let message = wparam.0 as u32;
                let down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
                let up = message == WM_KEYUP || message == WM_SYSKEYUP;
                if down || up {
                    let event = HookKeyEvent {
                        vk: info.vkCode as u16,
                        scan: info.scanCode as u16,
                        extended: info.flags.contains(LLKHF_EXTENDED),
                        down,
                    };
                    let _ = HOOK_KEY_EVENTS.try_with(|events| {
                        if let Ok(mut events) = events.try_borrow_mut() {
                            events.push(event);
                        }
                    });
                    // Suppress the key locally so Windows shortcuts (Alt+Tab, Win,
                    // Ctrl+Shift+Esc, ...) are forwarded to the host instead.
                    return LRESULT(1);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

struct KeyboardHook {
    hook: HHOOK,
}

impl KeyboardHook {
    fn install(hwnd: HWND) -> Option<Self> {
        KEYBOARD_HOOK_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        HOOK_KEY_EVENTS.with(|events| events.borrow_mut().clear());
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0) } {
            Ok(hook) => Some(Self { hook }),
            Err(error) => {
                KEYBOARD_HOOK_HWND.store(0, Ordering::SeqCst);
                eprintln!("Could not install the viewer keyboard hook: {error}");
                None
            }
        }
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        KEYBOARD_HOOK_HWND.store(0, Ordering::SeqCst);
        HOOK_KEY_EVENTS.with(|events| events.borrow_mut().clear());
        let _ = unsafe { UnhookWindowsHookEx(self.hook) };
    }
}

fn drain_hook_key_events() -> Vec<HookKeyEvent> {
    HOOK_KEY_EVENTS.with(|events| events.borrow_mut().drain(..).collect())
}

fn hook_key_code(vk: u16, scan: u16, extended: bool) -> Option<&'static str> {
    const LETTERS: [&str; 26] = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r",
        "s", "t", "u", "v", "w", "x", "y", "z",
    ];
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    const NUMPAD: [&str; 10] = [
        "numpad0", "numpad1", "numpad2", "numpad3", "numpad4", "numpad5", "numpad6", "numpad7",
        "numpad8", "numpad9",
    ];
    const FUNCTION: [&str; 12] = [
        "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
    ];

    match vk {
        0x41..=0x5A => Some(LETTERS[(vk - 0x41) as usize]),
        0x30..=0x39 => Some(DIGITS[(vk - 0x30) as usize]),
        0x60..=0x69 => Some(NUMPAD[(vk - 0x60) as usize]),
        0x70..=0x7B => Some(FUNCTION[(vk - 0x70) as usize]),
        0x6E => Some("numpad_decimal"),
        0x6F => Some("numpad_divide"),
        0x6A => Some("numpad_multiply"),
        0x6D => Some("numpad_subtract"),
        0x6B => Some("numpad_add"),
        0x08 => Some("backspace"),
        0x09 => Some("tab"),
        0x0D => Some("enter"),
        0x10 => Some(if scan == 0x36 { "shift_r" } else { "shift_l" }),
        0x11 => Some(if extended { "ctrl_r" } else { "ctrl_l" }),
        0x12 => Some(if extended { "alt_r" } else { "alt_l" }),
        0x13 => Some("pause"),
        0x14 => Some("caps_lock"),
        0x1B => Some("escape"),
        0x20 => Some("space"),
        0x21 => Some("page_up"),
        0x22 => Some("page_down"),
        0x23 => Some("end"),
        0x24 => Some("home"),
        0x25 => Some("left"),
        0x26 => Some("up"),
        0x27 => Some("right"),
        0x28 => Some("down"),
        0x2D => Some("insert"),
        0x2E => Some("delete"),
        0x5B => Some("meta_l"),
        0x5C => Some("meta_r"),
        0x90 => Some("num_lock"),
        0x91 => Some("scroll_lock"),
        0xA0 => Some("shift_l"),
        0xA1 => Some("shift_r"),
        0xA2 => Some("ctrl_l"),
        0xA3 => Some("ctrl_r"),
        0xA4 => Some("alt_l"),
        0xA5 => Some("alt_r"),
        0xBA => Some(";"),
        0xBB => Some("="),
        0xBC => Some(","),
        0xBD => Some("-"),
        0xBE => Some("."),
        0xBF => Some("/"),
        0xC0 => Some("`"),
        0xDB => Some("["),
        0xDC => Some("\\"),
        0xDD => Some("]"),
        0xDE => Some("'"),
        _ => None,
    }
}

#[derive(Debug)]
pub struct SessionInterrupted {
    pub connected_for: Duration,
}

impl std::fmt::Display for SessionInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The remote session ended")
    }
}

impl std::error::Error for SessionInterrupted {}

#[derive(Deserialize)]
struct FrameStart {
    frame_id: u64,
    timestamp_us: u64,
    total_len: usize,
    chunk_count: usize,
    keyframe: bool,
}

#[derive(Deserialize)]
struct VideoStart {
    config: VideoConfig,
    source_width: u32,
    source_height: u32,
    source_x: i32,
    source_y: i32,
    encoder: String,
}

pub async fn run_with_status(
    link: QuickTunnelLink,
    key: [u8; 32],
    status: Option<mpsc::UnboundedSender<String>>,
) -> Result<()> {
    let streams = ws_transport::connect_viewer(&link, &key, status.as_ref()).await?;
    let connection = streams.connection;
    let video_stream = streams.video;
    let video_transport = streams.video_transport;
    let input_stream = streams.input;
    let input_transport = streams.input_transport;
    if let Some(status) = &status {
        let _ = status.send("Đã xác thực. Đang chờ hình ảnh…".to_owned());
    }
    println!("Authenticated Cloudflare session.");
    let (frame_tx, mut frame_rx) = mpsc::channel::<DisplayFrame>(1);
    let (clipboard_tx, mut clipboard_rx) = mpsc::unbounded_channel::<String>();
    let (input_feedback_tx, mut input_feedback) = watch::channel(false);
    let video_task = tokio::spawn(read_video(
        video_stream,
        video_transport,
        frame_tx,
        clipboard_tx,
        input_feedback_tx,
    ));
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<InputEvent>();
    let input_task =
        tokio::spawn(async move { send_input(input_stream, input_transport, &mut event_rx).await });
    if let Some(status) = &status {
        let _ = status.send("Đã ghép đôi; đang chờ hình ảnh...".to_owned());
    }

    let first = timeout(Duration::from_secs(25), frame_rx.recv())
        .await
        .context("Timed out waiting for the screen-capture stream")
        .and_then(|frame| frame.context("Host closed before sending the first frame"));
    let first = match first {
        Ok(frame) => frame,
        Err(error) => {
            input_task.abort();
            video_task.abort();
            let _ = timeout(Duration::from_secs(2), connection.close()).await;
            return Err(error);
        }
    };
    let mut window = Window::new(
        "Rust KVM — Qua Cloudflare",
        first.width,
        first.height,
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        },
    )
    .context("Could not open the viewer window")?;
    window.set_target_fps(60);
    let hwnd = HWND(window.get_window_handle());
    window.set_title(VIEWER_TITLE);
    window
        .update_with_buffer(&first.pixels, first.width, first.height)
        .context("Could not draw the first frame in the viewer window")?;
    let _ = unsafe { BringWindowToTop(hwnd) };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    let keyboard_hook = KeyboardHook::install(hwnd);
    let mut hook_held_keys = HashSet::<String>::new();
    if let Some(status) = &status {
        let _ = status.send("Đang điều khiển máy tính từ xa.".to_owned());
    }
    println!("Close the viewer window to disconnect.");
    let connected_at = Instant::now();

    let mut frame = first;
    let mut previous_keys = HashSet::<String>::new();
    let mut key_repeat_deadlines = HashMap::<String, Instant>::new();
    let mut fullscreen = false;
    let mut windowed_placement = None;
    let mut previous_f11_down = false;
    let mut previous_escape_down = false;
    let mut previous_mouse = None;
    let mut previous_buttons = mouse_buttons();
    let mut forwarded_buttons = [false; 5];
    let mut clipboard = Clipboard::new().ok();
    let mut clipboard_text = clipboard
        .as_mut()
        .and_then(|clipboard| clipboard.get_text().ok());
    if clipboard.is_none() {
        eprintln!("Text clipboard sync is unavailable on the viewer PC.");
    }
    let mut next_clipboard_poll = Instant::now();
    let mut host_clipboard_preferred = false;
    let mut scroll_x_remainder = 0.0f32;
    let mut scroll_y_remainder = 0.0f32;
    while window.is_open() && !video_task.is_finished() && !input_task.is_finished() {
        if input_feedback.has_changed().unwrap_or(false) {
            let blocked = *input_feedback.borrow_and_update();
            window.set_title(if blocked {
                "Rust KVM — Windows ở máy đích chưa nhận thao tác"
            } else {
                VIEWER_TITLE
            });
        }
        while let Ok(next) = frame_rx.try_recv() {
            if next.width == frame.width && next.height == frame.height {
                frame = next;
            }
        }

        while let Ok(text) = clipboard_rx.try_recv() {
            if clipboard.is_none() {
                clipboard = Clipboard::new().ok();
            }
            if let Some(clipboard) = clipboard.as_mut() {
                match clipboard.set_text(text.clone()) {
                    Ok(()) => {
                        clipboard_text = Some(text);
                        host_clipboard_preferred = true;
                    }
                    Err(error) => eprintln!("Could not update the viewer text clipboard: {error}"),
                }
            }
        }
        let focused = unsafe { GetForegroundWindow() } == hwnd;
        let pressed_codes: HashSet<String> = if keyboard_hook.is_some() {
            let events = drain_hook_key_events();
            if focused {
                for event in events {
                    if let Some(code) = hook_key_code(event.vk, event.scan, event.extended) {
                        if event.down {
                            hook_held_keys.insert(code.to_owned());
                        } else {
                            hook_held_keys.remove(code);
                        }
                    }
                }
            } else {
                hook_held_keys.clear();
            }
            hook_held_keys.clone()
        } else if focused {
            window.get_keys().into_iter().filter_map(key_code).collect()
        } else {
            HashSet::new()
        };
        let ctrl_shortcut = (pressed_codes.contains("ctrl_l") || pressed_codes.contains("ctrl_r"))
            && !pressed_codes.contains("alt_l")
            && !pressed_codes.contains("alt_r");
        if ctrl_shortcut && pressed_codes.contains("c") && !previous_keys.contains("c") {
            // A quick paste after a remote copy should use the host's new clipboard.
            clipboard_text = clipboard
                .as_mut()
                .and_then(|clipboard| clipboard.get_text().ok());
            host_clipboard_preferred = true;
        }
        let paste_pressed =
            ctrl_shortcut && pressed_codes.contains("v") && !previous_keys.contains("v");
        if paste_pressed || Instant::now() >= next_clipboard_poll {
            next_clipboard_poll = Instant::now() + Duration::from_millis(200);
            if clipboard.is_none() {
                clipboard = Clipboard::new().ok();
            }
            if let Some(clipboard) = clipboard.as_mut()
                && let Ok(text) = clipboard.get_text()
                && (clipboard_text.as_deref() != Some(text.as_str())
                    || (paste_pressed && !host_clipboard_preferred))
            {
                clipboard_text = Some(text.clone());
                if text.len() <= MAX_CLIPBOARD_BYTES {
                    let _ = event_tx.send(InputEvent::ClipboardText { text });
                    host_clipboard_preferred = true;
                } else {
                    eprintln!(
                        "Clipboard text is {} bytes; sync limit is {} bytes.",
                        text.len(),
                        MAX_CLIPBOARD_BYTES
                    );
                }
            }
        }

        let f11_down = pressed_codes.contains("f11");
        let escape_down = pressed_codes.contains("escape");
        let consume_escape = fullscreen && escape_down;
        let toggle_fullscreen =
            (f11_down && !previous_f11_down) || (consume_escape && !previous_escape_down);
        previous_f11_down = f11_down;
        previous_escape_down = escape_down;
        if toggle_fullscreen {
            toggle_viewer_fullscreen(&window, &mut windowed_placement)?;
            fullscreen = windowed_placement.is_some();
        }
        let current_keys: HashSet<String> = pressed_codes
            .into_iter()
            .filter(|code| code != "f11" && !(consume_escape && code == "escape"))
            .collect();
        forward_key_changes(&event_tx, &previous_keys, &current_keys);
        forward_key_repeats(
            &event_tx,
            &current_keys,
            &mut key_repeat_deadlines,
            Instant::now(),
        );
        previous_keys = current_keys;

        let mut pointer_on_image = false;
        if focused && let Some((x, y)) = window.get_unscaled_mouse_pos(MouseMode::Pass) {
            let (window_width, window_height) = window.get_size();
            let (image_x, image_y, image_width, image_height) = fit_image_rect(
                window_width as f32,
                window_height as f32,
                frame.width as f32,
                frame.height as f32,
            );
            pointer_on_image = x >= image_x
                && x < image_x + image_width
                && y >= image_y
                && y < image_y + image_height;
            let image_x_ratio = ((x - image_x) / image_width).clamp(0.0, 1.0);
            let image_y_ratio = ((y - image_y) / image_height).clamp(0.0, 1.0);
            let source_offset = |ratio: f32, size: u32| {
                ((ratio * size as f32) as u32).min(size.saturating_sub(1)) as i32
            };
            let x = frame
                .source_x
                .saturating_add(source_offset(image_x_ratio, frame.source_width));
            let y = frame
                .source_y
                .saturating_add(source_offset(image_y_ratio, frame.source_height));
            if (pointer_on_image || forwarded_buttons.contains(&true))
                && previous_mouse != Some((x, y))
            {
                let _ = event_tx.send(InputEvent::MouseMove { x, y });
                previous_mouse = Some((x, y));
            }
        }
        if !pointer_on_image && !forwarded_buttons.contains(&true) {
            previous_mouse = None;
        }
        let buttons = mouse_buttons();
        for (index, name) in MOUSE_BUTTONS.into_iter().enumerate() {
            let down = focused
                && buttons[index]
                && (forwarded_buttons[index] || (pointer_on_image && !previous_buttons[index]));
            if down != forwarded_buttons[index] {
                let _ = event_tx.send(InputEvent::MouseButton {
                    button: name.to_owned(),
                    down,
                });
                forwarded_buttons[index] = down;
            }
        }
        previous_buttons = buttons;
        if pointer_on_image && let Some((wheel_x, wheel_y)) = window.get_scroll_wheel() {
            scroll_x_remainder += wheel_x / 12.0;
            scroll_y_remainder += wheel_y / 12.0;
            let scroll_x = scroll_x_remainder.trunc() as i32;
            let scroll_y = scroll_y_remainder.trunc() as i32;
            scroll_x_remainder -= scroll_x as f32;
            scroll_y_remainder -= scroll_y as f32;
            if scroll_x != 0 || scroll_y != 0 {
                let _ = event_tx.send(InputEvent::MouseScroll {
                    x: scroll_x,
                    y: -scroll_y,
                });
            }
        }
        window
            .update_with_buffer(&frame.pixels, frame.width, frame.height)
            .context("Could not update the viewer window")?;
    }

    let remote_disconnected = window.is_open();
    let connected_for = connected_at.elapsed();
    drop(keyboard_hook);
    drop(event_tx);
    drop(window);
    let input_result = if input_task.is_finished() {
        input_task
            .await
            .context("Input sender stopped")
            .and_then(|result| result)
    } else {
        input_task.abort();
        Ok(())
    };
    let video_result = if video_task.is_finished() {
        video_task
            .await
            .context("Video receiver stopped")
            .and_then(|result| result)
    } else {
        video_task.abort();
        Ok(())
    };
    let _ = timeout(Duration::from_secs(2), connection.close()).await;
    if remote_disconnected {
        input_result.context(SessionInterrupted { connected_for })?;
        video_result.context(SessionInterrupted { connected_for })?;
        return Err(SessionInterrupted { connected_for }.into());
    }
    if let Some(status) = status {
        let _ = status.send("Đã ngắt kết nối.".to_owned());
    }
    Ok(())
}

fn forward_key_changes(
    events: &mpsc::UnboundedSender<InputEvent>,
    previous: &HashSet<String>,
    current: &HashSet<String>,
) {
    let is_modifier = |code: &str| {
        matches!(
            code,
            "ctrl_l" | "ctrl_r" | "shift_l" | "shift_r" | "alt_l" | "alt_r" | "meta_l" | "meta_r"
        )
    };
    for (down, changed, other) in [(false, previous, current), (true, current, previous)] {
        for modifier in [down, !down] {
            for code in changed
                .difference(other)
                .filter(|code| is_modifier(code) == modifier)
            {
                let _ = events.send(InputEvent::Key {
                    code: code.clone(),
                    down,
                });
            }
        }
    }
}

fn is_repeatable_key(code: &str) -> bool {
    match code {
        "space" | "enter" | "backspace" | "delete" | "insert" | "home" | "end" | "page_up"
        | "page_down" | "left" | "right" | "up" | "down" => true,
        _ if code.len() == 1 => true,
        _ if code.starts_with("numpad") => true,
        _ => false,
    }
}

/* minifb only reports which keys are currently held, so Windows auto-repeat
 * must be synthesized here. Each repeat is sent as a tap so the host sees a
 * regular key press even while the viewer key stays held. */
fn forward_key_repeats(
    events: &mpsc::UnboundedSender<InputEvent>,
    current: &HashSet<String>,
    deadlines: &mut HashMap<String, Instant>,
    now: Instant,
) {
    deadlines.retain(|code, _| current.contains(code));
    for code in current {
        if !is_repeatable_key(code) {
            continue;
        }
        let deadline = deadlines
            .entry(code.clone())
            .or_insert_with(|| now + KEY_REPEAT_DELAY);
        if now >= *deadline {
            let _ = events.send(InputEvent::Key {
                code: code.clone(),
                down: true,
            });
            let _ = events.send(InputEvent::Key {
                code: code.clone(),
                down: false,
            });
            while *deadline <= now {
                *deadline += KEY_REPEAT_INTERVAL;
            }
        }
    }
}

fn mouse_buttons() -> [bool; 5] {
    let mut keys = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2];
    if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 {
        keys.swap(0, 1);
    }
    keys.map(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 })
}

fn fit_image_rect(
    window_width: f32,
    window_height: f32,
    image_width: f32,
    image_height: f32,
) -> (f32, f32, f32, f32) {
    let scale = (window_width / image_width).min(window_height / image_height);
    let width = image_width * scale;
    let height = image_height * scale;
    (
        (window_width - width) * 0.5,
        (window_height - height) * 0.5,
        width.max(1.0),
        height.max(1.0),
    )
}

#[cfg(windows)]
fn toggle_viewer_fullscreen(
    window: &Window,
    windowed_placement: &mut Option<(isize, RECT)>,
) -> Result<()> {
    let hwnd = HWND(window.get_window_handle());
    let flags = SWP_FRAMECHANGED | SWP_NOOWNERZORDER | SWP_NOZORDER | SWP_SHOWWINDOW;
    if let Some((style, rect)) = windowed_placement.take() {
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            SetWindowPos(
                hwnd,
                None,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                flags,
            )?;
        }
    } else {
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect) }
            .context("Could not save the viewer window position")?;
        let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        ensure!(
            width > 0 && height > 0,
            "Could not read the screen dimensions"
        );
        *windowed_placement = Some((style, rect));
        let fullscreen_style = (style & !(WS_OVERLAPPEDWINDOW.0 as isize)) | WS_POPUP.0 as isize;
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, fullscreen_style);
            SetWindowPos(hwnd, None, 0, 0, width, height, flags)?;
        }
    }
    Ok(())
}

async fn send_input<S>(
    stream: S,
    mut transport: TransportState,
    events: &mut mpsc::UnboundedReceiver<InputEvent>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = split(stream);
    let mut heartbeat = interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut pong_deadline = Box::pin(tokio::time::sleep(SESSION_IDLE_TIMEOUT));
    let mut received = vec![0; crate::protocol::MAX_WIRE_RECORD];
    // Keep the pending read alive across input events. Cancelling a partial read
    // would lose the framing of the acknowledgement.
    let (pong_tx, mut pong_rx) = mpsc::channel(1);
    let pong_reader = async {
        loop {
            let ciphertext = crate::transport::read_wire(&mut reader).await?;
            pong_tx
                .send(ciphertext)
                .await
                .context("Input sender stopped")?;
        }
    };
    let send = async {
        loop {
            let event = tokio::select! {
                _ = &mut pong_deadline => anyhow::bail!("Cloudflare input heartbeat expired"),
                _ = heartbeat.tick() => InputEvent::Heartbeat,
                event = events.recv() => match event {
                    Some(event) => event,
                    None => return Ok(()),
                },
                pong = pong_rx.recv() => {
                    let pong = pong.context("Input acknowledgement stream closed")?;
                    let len = transport.read_message(&pong, &mut received)?;
                    ensure!(&received[..len] == b"pong", "Invalid input acknowledgement");
                    pong_deadline.as_mut().reset(tokio::time::Instant::now() + SESSION_IDLE_TIMEOUT);
                    continue;
                }
            };
            let bytes = serde_json::to_vec(&event)?;
            timeout(
                SESSION_IDLE_TIMEOUT,
                write_encrypted(&mut writer, &mut transport, &bytes),
            )
            .await
            .context("Cloudflare input heartbeat expired")??;
        }
    };
    tokio::select! {
        result = send => result,
        result = pong_reader => result,
    }
}

async fn read_video<S>(
    stream: S,
    mut transport: TransportState,
    frames: mpsc::Sender<DisplayFrame>,
    clipboard_updates: mpsc::UnboundedSender<String>,
    input_feedback: watch::Sender<bool>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, _writer) = split(stream);
    let info_record = read_encrypted(&mut reader, &mut transport).await?;
    ensure!(
        info_record.first() == Some(&0x01),
        "Expected H.264 stream configuration"
    );
    let info: VideoStart =
        serde_json::from_slice(&info_record[1..]).context("Invalid H.264 stream configuration")?;
    ensure!(
        info.source_width > 0 && info.source_height > 0,
        "Invalid source display dimensions"
    );
    let mut decode_config = decode::Config::new();
    decode_config.output = Output::Cpu;
    let mut decoder = DecoderSink::open(&info.config, &decode_config)
        .await
        .context("Could not initialize the H.264 decoder")?;
    println!(
        "Receiving H.264 from {} and decoding with {}.",
        info.encoder,
        decoder.name()
    );
    let mut active: Option<(FrameStart, Vec<u8>, usize)> = None;
    loop {
        let record = timeout(
            SESSION_IDLE_TIMEOUT,
            read_encrypted(&mut reader, &mut transport),
        )
        .await
        .context("Cloudflare video heartbeat expired")??;
        match record.first().copied() {
            Some(VIDEO_HEARTBEAT_RECORD) => {
                ensure!(
                    record.len() == 1 && active.is_none(),
                    "Invalid video heartbeat"
                );
            }
            Some(0x10) => {
                ensure!(record.len() == 24, "Invalid video-frame header");
                ensure!(record[23] <= 1, "Invalid keyframe marker");
                let start = parse_header(&record)?;
                ensure!(
                    start.total_len > 0 && start.total_len <= MAX_VIDEO_SIZE,
                    "Encoded video frame exceeds the size limit"
                );
                ensure!(
                    start.chunk_count > 0 && start.chunk_count <= 512,
                    "Invalid video chunk count"
                );
                ensure!(
                    start.chunk_count
                        == start.total_len.div_ceil(crate::protocol::VIDEO_CHUNK_SIZE),
                    "Video chunk count does not match the frame size"
                );
                active = Some((start, Vec::new(), 0));
            }
            Some(0x02) => {
                ensure!(
                    active.is_none(),
                    "Clipboard update interrupted a video frame"
                );
                let update: ClipboardMessage =
                    serde_json::from_slice(&record[1..]).context("Invalid clipboard update")?;
                ensure!(
                    update.text.len() <= MAX_CLIPBOARD_BYTES,
                    "Clipboard update exceeds the size limit"
                );
                clipboard_updates
                    .send(update.text)
                    .context("Viewer window closed")?;
            }
            Some(INPUT_STATUS_RECORD) => {
                ensure!(
                    active.is_none() && matches!(record.as_slice(), [_, 0 | 1]),
                    "Invalid input status"
                );
                input_feedback.send_replace(record[1] == 1);
            }
            Some(0x11) => {
                ensure!(record.len() >= 11, "Invalid video-frame chunk");
                let frame_id = u64::from_be_bytes(record[1..9].try_into()?);
                let chunk_index = u16::from_be_bytes(record[9..11].try_into()?) as usize;
                let (start, bytes, expected_chunk) = active
                    .as_mut()
                    .context("Received a video chunk before its frame header")?;
                ensure!(
                    frame_id == start.frame_id,
                    "Video-frame sequence changed unexpectedly"
                );
                ensure!(
                    chunk_index == *expected_chunk,
                    "Video chunks arrived out of order"
                );
                ensure!(
                    record.len() - 11 <= crate::protocol::VIDEO_CHUNK_SIZE,
                    "Video chunk is too large"
                );
                bytes.extend_from_slice(&record[11..]);
                *expected_chunk += 1;
                let complete = *expected_chunk == start.chunk_count;
                let mut finished = None;
                if complete {
                    ensure!(
                        bytes.len() == start.total_len,
                        "Video-frame size does not match its header"
                    );
                    finished = Some((
                        Bytes::from(std::mem::take(bytes)),
                        start.timestamp_us,
                        start.keyframe,
                    ));
                }
                if let Some((payload, timestamp_us, keyframe)) = finished {
                    active = None;
                    let decoded = timeout(
                        SESSION_IDLE_TIMEOUT,
                        decoder.decode(payload, Timestamp::from_micros(timestamp_us)?, keyframe),
                    )
                    .await
                    .context("H.264 decoder stopped responding")?
                    .context("Could not decode H.264 video frame")?;
                    for frame in decoded {
                        let rgba = frame
                            .surface
                            .to_rgba(&moq_video::convert::Config::default())
                            .context("Could not convert decoded frame for display")?
                            .into_data();
                        let width = frame.size().width as usize;
                        let height = frame.size().height as usize;
                        let pixels = rgba
                            .chunks_exact(4)
                            .map(|pixel| {
                                ((pixel[0] as u32) << 16)
                                    | ((pixel[1] as u32) << 8)
                                    | pixel[2] as u32
                            })
                            .collect();
                        frames
                            .send(DisplayFrame {
                                width,
                                height,
                                source_width: info.source_width,
                                source_height: info.source_height,
                                source_x: info.source_x,
                                source_y: info.source_y,
                                pixels,
                            })
                            .await
                            .context("Viewer window closed")?;
                    }
                }
            }
            _ => anyhow::bail!("Unknown video record type"),
        }
    }
}

fn parse_header(record: &[u8]) -> Result<FrameStart> {
    let frame_id = u64::from_be_bytes(record[1..9].try_into()?);
    let timestamp_us = u64::from_be_bytes(record[9..17].try_into()?);
    let total_len = u32::from_be_bytes(record[17..21].try_into()?) as usize;
    let chunk_count = u16::from_be_bytes(record[21..23].try_into()?) as usize;
    Ok(FrameStart {
        frame_id,
        timestamp_us,
        total_len,
        chunk_count,
        keyframe: record[23] == 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_key_code_maps_modifiers_and_combinations() {
        assert_eq!(hook_key_code(0xA2, 0x1D, false), Some("ctrl_l"));
        assert_eq!(hook_key_code(0xA3, 0x1D, true), Some("ctrl_r"));
        assert_eq!(hook_key_code(0xA4, 0x38, false), Some("alt_l"));
        assert_eq!(hook_key_code(0xA5, 0x38, true), Some("alt_r"));
        assert_eq!(hook_key_code(0xA0, 0x2A, false), Some("shift_l"));
        assert_eq!(hook_key_code(0xA1, 0x36, false), Some("shift_r"));
        assert_eq!(hook_key_code(0x5B, 0x5B, false), Some("meta_l"));
        assert_eq!(hook_key_code(0x5C, 0x5C, true), Some("meta_r"));
        assert_eq!(hook_key_code(0x41, 0x1E, false), Some("a"));
        assert_eq!(hook_key_code(0x31, 0x02, false), Some("1"));
        assert_eq!(hook_key_code(0x09, 0x0F, false), Some("tab"));
        assert_eq!(hook_key_code(0x70, 0x3B, false), Some("f1"));
        assert_eq!(hook_key_code(0x0D, 0x1C, false), Some("enter"));
        assert_eq!(hook_key_code(0x2E, 0x53, true), Some("delete"));
        assert_eq!(hook_key_code(0xBA, 0x27, false), Some(";"));
    }
}

fn key_code(key: UiKey) -> Option<String> {
    let code = match key {
        UiKey::A => "a",
        UiKey::B => "b",
        UiKey::C => "c",
        UiKey::D => "d",
        UiKey::E => "e",
        UiKey::F => "f",
        UiKey::G => "g",
        UiKey::H => "h",
        UiKey::I => "i",
        UiKey::J => "j",
        UiKey::K => "k",
        UiKey::L => "l",
        UiKey::M => "m",
        UiKey::N => "n",
        UiKey::O => "o",
        UiKey::P => "p",
        UiKey::Q => "q",
        UiKey::R => "r",
        UiKey::S => "s",
        UiKey::T => "t",
        UiKey::U => "u",
        UiKey::V => "v",
        UiKey::W => "w",
        UiKey::X => "x",
        UiKey::Y => "y",
        UiKey::Z => "z",
        UiKey::Key0 => "0",
        UiKey::Key1 => "1",
        UiKey::Key2 => "2",
        UiKey::Key3 => "3",
        UiKey::Key4 => "4",
        UiKey::Key5 => "5",
        UiKey::Key6 => "6",
        UiKey::Key7 => "7",
        UiKey::Key8 => "8",
        UiKey::Key9 => "9",
        UiKey::NumPad0 => "numpad0",
        UiKey::NumPad1 => "numpad1",
        UiKey::NumPad2 => "numpad2",
        UiKey::NumPad3 => "numpad3",
        UiKey::NumPad4 => "numpad4",
        UiKey::NumPad5 => "numpad5",
        UiKey::NumPad6 => "numpad6",
        UiKey::NumPad7 => "numpad7",
        UiKey::NumPad8 => "numpad8",
        UiKey::NumPad9 => "numpad9",
        UiKey::NumPadDot => "numpad_decimal",
        UiKey::NumPadSlash => "numpad_divide",
        UiKey::NumPadAsterisk => "numpad_multiply",
        UiKey::NumPadMinus => "numpad_subtract",
        UiKey::NumPadPlus => "numpad_add",
        UiKey::Space => "space",
        UiKey::Enter | UiKey::NumPadEnter => "enter",
        UiKey::Backspace => "backspace",
        UiKey::Delete => "delete",
        UiKey::Tab => "tab",
        UiKey::Insert => "insert",
        UiKey::Escape => "escape",
        UiKey::Pause => "pause",
        UiKey::NumLock => "num_lock",
        UiKey::CapsLock => "caps_lock",
        UiKey::ScrollLock => "scroll_lock",
        UiKey::Home => "home",
        UiKey::End => "end",
        UiKey::PageUp => "page_up",
        UiKey::PageDown => "page_down",
        UiKey::Left => "left",
        UiKey::Right => "right",
        UiKey::Up => "up",
        UiKey::Down => "down",
        UiKey::LeftShift => "shift_l",
        UiKey::RightShift => "shift_r",
        UiKey::LeftCtrl => "ctrl_l",
        UiKey::RightCtrl => "ctrl_r",
        UiKey::LeftAlt => "alt_l",
        UiKey::RightAlt => "alt_r",
        UiKey::LeftSuper => "meta_l",
        UiKey::RightSuper => "meta_r",
        UiKey::F1 => "f1",
        UiKey::F2 => "f2",
        UiKey::F3 => "f3",
        UiKey::F4 => "f4",
        UiKey::F5 => "f5",
        UiKey::F6 => "f6",
        UiKey::F7 => "f7",
        UiKey::F8 => "f8",
        UiKey::F9 => "f9",
        UiKey::F10 => "f10",
        UiKey::F11 => "f11",
        UiKey::F12 => "f12",
        UiKey::Apostrophe => "'",
        UiKey::Backquote => "`",
        UiKey::Backslash => "\\",
        UiKey::Comma => ",",
        UiKey::Equal => "=",
        UiKey::LeftBracket => "[",
        UiKey::Minus => "-",
        UiKey::Period => ".",
        UiKey::RightBracket => "]",
        UiKey::Semicolon => ";",
        UiKey::Slash => "/",
        _ => return None,
    };
    Some(code.to_owned())
}
