use anyhow::{Result, anyhow};
use eframe::egui::{self, Color32, RichText, Stroke, TextEdit};
use rust_kvm::{
    host::{self, ShareEvent},
    pairing::derive_pairing_key,
    tunnel::normalize_quick_tunnel_link,
    viewer,
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{
    mpsc::{self, error::TryRecvError},
    watch,
};

const PAGE_BG: Color32 = Color32::from_rgb(242, 246, 250);
const PANEL_BG: Color32 = Color32::from_rgb(255, 255, 255);
const PANEL_EDGE: Color32 = Color32::from_rgb(211, 221, 231);
const ACCENT: Color32 = Color32::from_rgb(50, 135, 224);
const TEXT: Color32 = Color32::from_rgb(36, 51, 68);
const MUTED: Color32 = Color32::from_rgb(104, 119, 137);
const ERROR: Color32 = Color32::from_rgb(174, 44, 56);

pub fn run() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([860.0, 460.0])
            .with_min_inner_size([820.0, 430.0])
            .with_resizable(false),
        ..Default::default()
    };

    eframe::run_native(
        "Rust KVM",
        options,
        Box::new(|creation_context| {
            install_vietnamese_font(&creation_context.egui_ctx);
            let app = LauncherApp::new();
            Ok(Box::new(app))
        }),
    )
    .map_err(|error| anyhow!("Không mở được cửa sổ Rust KVM: {error}"))
}

fn install_vietnamese_font(ctx: &egui::Context) {
    let windows_dir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let font_path = windows_dir.join("Fonts").join("segoeui.ttf");
    let Ok(font_bytes) = std::fs::read(font_path) else {
        return;
    };

    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "segoe_ui".to_owned(),
        Arc::new(egui::FontData::from_owned(font_bytes)),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "segoe_ui".to_owned());
    ctx.set_fonts(fonts);
}

struct LauncherApp {
    monitor_index: usize,
    monitor_count: usize,
    allow_software_encoder: bool,
    sharing: bool,
    share_active: bool,
    share_link: Option<String>,
    share_password: Option<String>,
    share_message: String,
    share_error: bool,
    restart_pending: bool,
    share_events_rx: Option<mpsc::UnboundedReceiver<ShareEvent>>,
    stop_signal: Option<watch::Sender<bool>>,
    peer_link: String,
    peer_password: String,
    controlling: bool,
    control_message: String,
    control_error: bool,
    control_connected: bool,
    control_status_rx: Option<mpsc::UnboundedReceiver<String>>,
    launcher_hidden: bool,
}

impl LauncherApp {
    fn new() -> Self {
        let monitor_count = xcap::Monitor::all()
            .map(|monitors| monitors.len())
            .unwrap_or(1)
            .max(1);
        Self {
            monitor_index: 0,
            monitor_count,
            allow_software_encoder: false,
            sharing: false,
            share_active: false,
            share_link: None,
            share_password: None,
            share_message: "Nhấn Bắt đầu chia sẻ để tạo link Cloudflare tạm thời và mật khẩu mới."
                .to_owned(),
            share_error: false,
            restart_pending: false,
            share_events_rx: None,
            stop_signal: None,
            peer_link: String::new(),
            peer_password: String::new(),
            controlling: false,
            control_message: String::new(),
            control_error: false,
            control_connected: false,
            control_status_rx: None,
            launcher_hidden: false,
        }
    }

    fn start_sharing(&mut self) {
        if self.sharing {
            return;
        }

        self.sharing = true;
        self.share_active = false;
        self.share_link = None;
        self.share_password = None;
        self.restart_pending = false;
        self.share_message = "Đang tạo link Cloudflare…".to_owned();
        self.share_error = false;

        let monitor_index = self.monitor_index;
        let allow_software_encoder = self.allow_software_encoder;
        let (events_tx, events_rx) = mpsc::unbounded_channel::<ShareEvent>();
        let (stop_tx, stop_rx) = watch::channel(false);
        std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .map_err(|error| anyhow!("Không tạo được runtime: {error}"))?;
                runtime.block_on(host::share_while_open(
                    monitor_index,
                    allow_software_encoder,
                    events_tx.clone(),
                    stop_rx,
                ))
            })();
            match result {
                Ok(()) => {
                    let _ = events_tx.send(ShareEvent::Stopped);
                }
                Err(error) => {
                    let _ = events_tx.send(ShareEvent::Error(format!("{error:#}")));
                }
            }
        });

        self.share_events_rx = Some(events_rx);
        self.stop_signal = Some(stop_tx);
    }

    fn stop_sharing(&mut self) {
        if !self.sharing {
            return;
        }
        self.restart_pending = false;
        if let Some(signal) = &self.stop_signal {
            let _ = signal.send(true);
        }
        self.share_message = "Đang dừng chia sẻ…".to_owned();
        self.share_error = false;
    }

    fn restart_sharing_for_settings(&mut self) {
        if !self.sharing || self.restart_pending {
            return;
        }
        self.restart_pending = true;
        self.share_message = "Đã đổi thiết lập; đang tạo link Cloudflare mới…".to_owned();
        self.share_error = false;
        if let Some(signal) = &self.stop_signal {
            let _ = signal.send(true);
        }
    }

    fn start_control(&mut self, ctx: &egui::Context) {
        if self.controlling {
            return;
        }

        let link = match normalize_quick_tunnel_link(&self.peer_link) {
            Ok(link) => link,
            Err(message) => {
                self.control_error = true;
                self.control_message = format!("Link Cloudflare không hợp lệ: {message}");
                return;
            }
        };
        let key = match derive_pairing_key(&link.hostname, &self.peer_password) {
            Ok(key) => key,
            Err(_) => {
                self.control_error = true;
                self.control_message = "Kiểm tra mật khẩu của đối tác.".to_owned();
                return;
            }
        };

        let (status_tx, status_rx) = mpsc::unbounded_channel::<String>();
        let thread_status = status_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            // The viewer's minifb loop is synchronous and runs on the block_on
            // thread. Keep Tokio I/O tasks on worker threads so video reception
            // and input sending continue while that window is being drawn.
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = thread_status.send(format!("Không kết nối được: {error}"));
                    ctx.request_repaint();
                    return;
                }
            };
            runtime.block_on(async move {
                let mut retries = 0;
                loop {
                    let error =
                        match viewer::run_with_status(link.clone(), key, Some(status_tx.clone()))
                            .await
                        {
                            Ok(()) => break,
                            Err(error) => error,
                        };
                    let interrupted = error.downcast_ref::<viewer::SessionInterrupted>();
                    if interrupted.is_some_and(|interrupted| {
                        interrupted.connected_for >= Duration::from_secs(60)
                    }) {
                        retries = 0;
                    }
                    if interrupted.is_none() || retries >= 3 {
                        let _ = thread_status.send(format!(
                            "Không kết nối được: {}",
                            control_error_message(&error)
                        ));
                        break;
                    }
                    retries += 1;
                    let _ = thread_status.send(format!("Đang kết nối lại ({retries}/3)…"));
                    tokio::time::sleep(Duration::from_secs(4)).await;
                }
            });
            ctx.request_repaint();
        });

        self.control_status_rx = Some(status_rx);
        self.controlling = true;
        self.control_connected = false;
        self.control_error = false;
        self.control_message = "Đang kết nối tới Cloudflare…".to_owned();
    }

    fn finish_sharing_stopped(&mut self) {
        self.sharing = false;
        self.share_active = false;
        self.share_link = None;
        self.share_password = None;
        self.restart_pending = false;
        self.share_events_rx = None;
        self.stop_signal = None;
        self.share_error = false;
        self.share_message = "Đã dừng chia sẻ.".to_owned();
    }

    fn finish_sharing_error(&mut self, message: String) {
        self.sharing = false;
        self.share_active = false;
        self.share_link = None;
        self.share_password = None;
        self.restart_pending = false;
        self.share_events_rx = None;
        self.stop_signal = None;
        self.share_error = true;
        self.share_message = message;
    }

    fn handle_share_event(&mut self, event: ShareEvent) {
        match event {
            ShareEvent::Waiting {
                link,
                password,
                resumed,
            } => {
                if !self.sharing {
                    return;
                }
                self.share_active = false;
                self.share_link = Some(link);
                self.share_password = Some(password);
                self.share_message = if resumed {
                    "Đã ngắt kết nối. Đang chờ máy điều khiển kết nối mới…".to_owned()
                } else {
                    "Đang chờ máy điều khiển kết nối…".to_owned()
                };
                self.share_error = false;
            }
            ShareEvent::Active => {
                if !self.sharing {
                    return;
                }
                self.share_active = true;
                self.share_link = None;
                self.share_password = None;
                self.share_message =
                    "Đang được điều khiển từ xa. Nhấn Dừng chia sẻ để ngắt ngay.".to_owned();
                self.share_error = false;
            }
            ShareEvent::Notice(message) => {
                if self.sharing {
                    self.share_message = message;
                    self.share_error = false;
                }
            }
            ShareEvent::Stopped => {
                let restart = self.restart_pending;
                self.finish_sharing_stopped();
                if restart {
                    self.start_sharing();
                    self.share_message =
                        "Đã đổi thiết lập; đang tạo link Cloudflare mới…".to_owned();
                }
            }
            ShareEvent::Error(message) => {
                self.finish_sharing_error(message);
            }
        }
    }

    fn poll_status(&mut self) {
        let mut share_events = Vec::new();
        let mut share_disconnected = false;
        if let Some(receiver) = &mut self.share_events_rx {
            loop {
                match receiver.try_recv() {
                    Ok(event) => share_events.push(event),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        share_disconnected = true;
                        break;
                    }
                }
            }
        }
        for event in share_events {
            self.handle_share_event(event);
        }
        if share_disconnected && self.share_events_rx.is_some() && self.sharing {
            self.finish_sharing_error("Host gặp lỗi: luồng chia sẻ đã dừng.".to_owned());
        }

        let mut control_updates = Vec::new();
        if let Some(receiver) = &mut self.control_status_rx {
            loop {
                match receiver.try_recv() {
                    Ok(status) => control_updates.push(status),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        if self.controlling && control_updates.is_empty() {
                            control_updates
                                .push("Không kết nối được: Phiên đã kết thúc.".to_owned());
                        }
                        break;
                    }
                }
            }
        }
        for status in control_updates {
            self.control_error = status.starts_with("Không kết nối được:");
            if status == "Đã ngắt kết nối." || self.control_error {
                self.controlling = false;
                self.control_connected = false;
                self.control_status_rx = None;
            } else if status == "Đang điều khiển máy tính từ xa." {
                self.control_connected = true;
            } else if status.starts_with("Đang kết nối lại") {
                self.control_connected = false;
            }
            self.control_message = status;
        }
    }

    fn share_panel(&mut self, ui: &mut egui::Ui) {
        panel(ui, |ui| {
            ui.add_space(4.0);
            ui.label(RichText::new("Chia sẻ máy này").strong().color(TEXT));
            ui.add_space(6.0);

            if self.sharing && !self.share_active {
                if let Some(link) = self.share_link.clone() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Link Cloudflare").strong().color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Sao chép").clicked() {
                                copy_text(&link);
                            }
                        });
                    });
                    let mut link_text = link;
                    ui.add_sized(
                        [ui.available_width(), 32.0],
                        TextEdit::singleline(&mut link_text).interactive(false),
                    );
                    ui.add_space(6.0);
                }
                if let Some(password) = self.share_password.clone() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Mật khẩu").strong().color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Sao chép").clicked() {
                                copy_text(&password);
                            }
                        });
                    });
                    let mut password_text = password;
                    ui.add_sized(
                        [ui.available_width(), 32.0],
                        TextEdit::singleline(&mut password_text).interactive(false),
                    );
                }
            } else if self.sharing && self.share_active {
                ui.label(
                    RichText::new(
                        "Link và mật khẩu đã được ẩn để không bị truyền sang máy điều khiển.",
                    )
                    .size(12.0)
                    .color(MUTED),
                );
            } else {
                ui.label(
                    RichText::new(
                        "Link Cloudflare chỉ tồn tại trong lần chia sẻ này và sẽ mất khi dừng hoặc thoát app.",
                    )
                    .size(12.0)
                    .color(MUTED),
                );
            }

            ui.add_space(10.0);
            let mut capture_setting_changed = false;
            ui.horizontal(|ui| {
                ui.label(RichText::new("Màn hình").strong().color(TEXT));
                egui::ComboBox::from_id_salt("capture-monitor")
                    .selected_text(format!("Màn hình {}", self.monitor_index + 1))
                    .show_ui(ui, |ui| {
                        for index in 0..self.monitor_count {
                            capture_setting_changed |= ui
                                .selectable_value(
                                    &mut self.monitor_index,
                                    index,
                                    format!("Màn hình {}", index + 1),
                                )
                                .changed();
                        }
                    });
                ui.add_space(6.0);
                capture_setting_changed |= ui
                    .checkbox(&mut self.allow_software_encoder, "Cho phép encode CPU")
                    .changed();
            });
            if capture_setting_changed {
                self.restart_sharing_for_settings();
            }

            ui.add_space(8.0);
            if !self.share_message.is_empty() {
                let color = if self.share_error { ERROR } else { MUTED };
                ui.label(RichText::new(&self.share_message).color(color));
            }

            ui.add_space(8.0);
            if self.sharing {
                let button =
                    egui::Button::new(RichText::new("Dừng chia sẻ").strong().color(Color32::WHITE))
                        .fill(ERROR);
                if ui.add_sized([ui.available_width(), 36.0], button).clicked() {
                    self.stop_sharing();
                }
            } else {
                let button = egui::Button::new(
                    RichText::new("Bắt đầu chia sẻ")
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(ACCENT);
                if ui.add_sized([ui.available_width(), 36.0], button).clicked() {
                    self.start_sharing();
                }
            }
        });
    }

    fn control_panel(&mut self, ui: &mut egui::Ui) {
        panel(ui, |ui| {
            ui.add_space(4.0);
            ui.label(RichText::new("Điều khiển máy đối tác").strong().color(TEXT));
            ui.add_space(6.0);

            ui.label(RichText::new("Link Cloudflare").strong().color(TEXT));
            ui.add_space(3.0);
            let link_response = ui
                .add_enabled_ui(!self.controlling, |ui| {
                    ui.add_sized(
                        [ui.available_width(), 32.0],
                        TextEdit::singleline(&mut self.peer_link)
                            .char_limit(512)
                            .hint_text("Dán link https://…trycloudflare.com"),
                    )
                })
                .inner;

            ui.add_space(6.0);
            ui.label(RichText::new("Mật khẩu").strong().color(TEXT));
            ui.add_space(3.0);
            let password_response = ui
                .add_enabled_ui(!self.controlling, |ui| {
                    ui.add_sized(
                        [ui.available_width(), 32.0],
                        TextEdit::singleline(&mut self.peer_password)
                            .password(true)
                            .char_limit(262)
                            .hint_text("Dán mật khẩu từ máy đối tác"),
                    )
                })
                .inner;
            let submitted = (link_response.lost_focus() || password_response.lost_focus())
                && ui.input(|input| input.key_pressed(egui::Key::Enter));

            ui.add_space(12.0);
            let button = egui::Button::new(
                RichText::new(if self.control_connected {
                    "Đang điều khiển"
                } else if self.controlling {
                    "Đang kết nối..."
                } else {
                    "Bắt đầu điều khiển"
                })
                .strong()
                .color(Color32::WHITE),
            )
            .fill(ACCENT);
            if ui
                .add_enabled_ui(!self.controlling, |ui| {
                    ui.add_sized([ui.available_width(), 36.0], button)
                })
                .inner
                .clicked()
                || submitted
            {
                self.start_control(ui.ctx());
            }
            if !self.control_message.is_empty() {
                ui.add_space(4.0);
                let color = if self.control_error { ERROR } else { MUTED };
                ui.label(RichText::new(&self.control_message).color(color));
            }
        });
    }
}

impl Drop for LauncherApp {
    fn drop(&mut self) {
        if let Some(signal) = self.stop_signal.take() {
            let _ = signal.send(true);
        }
    }
}

impl eframe::App for LauncherApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let was_controlling = self.control_connected;
        self.poll_status();

        // Only the viewer hides the launcher while its remote window is open.
        // The host keeps its launcher and stop button visible at all times.
        let hide_launcher = self.control_connected;
        if hide_launcher != self.launcher_hidden {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(!hide_launcher));
            self.launcher_hidden = hide_launcher;
            if !hide_launcher && was_controlling {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        root_ui.ctx().set_visuals(egui::Visuals::light());

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(PAGE_BG).inner_margin(16))
            .show(root_ui, |ui| {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("Kết nối qua Cloudflare")
                                .size(12.0)
                                .color(MUTED),
                        );
                    });
                });
                ui.add_space(10.0);

                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.columns(2, |columns| {
                        self.share_panel(&mut columns[0]);
                        self.control_panel(&mut columns[1]);
                    });
                });
            });
    }
}

fn panel(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(PANEL_BG)
        .stroke(Stroke::new(1.0, PANEL_EDGE))
        .inner_margin(14.0)
        .show(ui, |ui| {
            contents(ui);
            ui.set_min_height(250.0);
        });
}

fn control_error_message(error: &anyhow::Error) -> String {
    let details = format!("{error:#}");
    if details.contains("Host rejected the pairing key")
        || details.contains("Host rejected the session")
        || details.contains("Pairing-key authentication failed")
    {
        "Không ghép đôi được. Kiểm tra mật khẩu của đối tác và bảo đảm máy chia sẻ đang chờ kết nối."
            .to_owned()
    } else if details.contains("The remote session ended") {
        "Phiên điều khiển đã ngắt. Bạn có thể kết nối lại.".to_owned()
    } else if details.contains("Timed out connecting to the partner through Cloudflare") {
        "Không kết nối được tới máy đối tác qua Cloudflare. Kiểm tra link còn hiệu lực và mạng của cả hai máy."
            .to_owned()
    } else if details.contains("Could not reach the partner through Cloudflare") {
        "Không kết nối được tới link Cloudflare. Link có thể đã hết hiệu lực; hãy xin link mới từ máy chia sẻ."
            .to_owned()
    } else if details.contains("Timed out waiting for the screen-capture stream")
        || details.contains("screen-capture stream")
        || details.contains("first frame")
    {
        "Đã ghép đôi nhưng chưa nhận được hình. Kiểm tra trạng thái chia sẻ trên máy đối tác."
            .to_owned()
    } else if details.contains("Cloudflare input heartbeat expired")
        || details.contains("Cloudflare video heartbeat expired")
        || details.contains("Cloudflare session")
    {
        "Kết nối tới máy đối tác đã bị ngắt. Bạn có thể kết nối lại.".to_owned()
    } else if details.contains("Incompatible partner app") {
        "Hãy dùng cùng bản Rust KVM mới nhất trên cả hai máy.".to_owned()
    } else {
        details
    }
}

fn copy_text(text: &str) {
    match arboard::Clipboard::new() {
        Ok(mut clipboard) => {
            if let Err(error) = clipboard.set_text(text.to_owned()) {
                eprintln!("Clipboard copy failed: {error}");
            }
        }
        Err(error) => eprintln!("Clipboard access failed: {error}"),
    }
}
