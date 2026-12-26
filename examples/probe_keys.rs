use minifb::{Key, ScaleMode, Window, WindowOptions};
use std::{thread, time::Duration};
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        GetForegroundWindow, SetForegroundWindow, ShowWindow, SW_SHOW,
    },
};

fn main() {
    let handle = thread::spawn(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let mut window = Window::new(
                "KeyProbe",
                800,
                450,
                WindowOptions {
                    resize: true,
                    scale_mode: ScaleMode::AspectRatioStretch,
                    ..WindowOptions::default()
                },
            )
            .unwrap();
            let hwnd = HWND(window.get_window_handle());
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
            let buffer = vec![0x00ff_ffff_u32; 800 * 450];
            let start = std::time::Instant::now();
            let mut last_log = std::time::Instant::now();
            while window.is_open() && start.elapsed() < Duration::from_secs(8) {
                window.update_with_buffer(&buffer, 800, 450).unwrap();
                let foreground = unsafe { GetForegroundWindow() };
                let keys = window.get_keys();
                if !keys.is_empty() {
                    println!(
                        "elapsed={} fg_match={} keys={keys:?}",
                        start.elapsed().as_millis(),
                        foreground == hwnd
                    );
                } else if last_log.elapsed() > Duration::from_millis(1000) {
                    println!(
                        "tick elapsed={} fg_match={} keys_empty",
                        start.elapsed().as_millis(),
                        foreground == hwnd
                    );
                    last_log = std::time::Instant::now();
                }
                if keys.iter().any(|key| *key == Key::Escape) {
                    break;
                }
                thread::sleep(Duration::from_millis(16));
            }
            println!("DONE");
        });
    });
    handle.join().unwrap();
}
