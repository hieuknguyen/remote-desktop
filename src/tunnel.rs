use std::{
    fmt, fs,
    io::{BufRead, BufReader, Read},
    process::{Command, Stdio},
    thread,
    time::Duration,
};
use tempfile::TempDir;
use tokio::sync::watch;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            Threading::{
                CREATE_NO_WINDOW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, WaitForSingleObject,
            },
        },
    },
    core::PCWSTR,
};

const CLOUDFLARED_BYTES: &[u8] = include_bytes!("../assets/cloudflared-windows-amd64.exe");
const CLOUDFLARED_LICENSE: &[u8] = include_bytes!("../licenses/cloudflared.txt");

pub const TUNNEL_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const PROCESS_WAIT_MILLIS: u32 = 3_000;

/// A validated Cloudflare Quick Tunnel link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickTunnelLink {
    /// Canonical link without a trailing slash, e.g. `https://name.trycloudflare.com`.
    pub url: String,
    /// Canonical lowercase hostname, also used as the pairing salt.
    pub hostname: String,
}

/// Accept only an HTTPS Quick Tunnel root URL with a single subdomain label.
pub fn normalize_quick_tunnel_link(input: &str) -> Result<QuickTunnelLink, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Link Cloudflare đang trống.".to_owned());
    }
    if trimmed
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(
            "Link Cloudflare không được chứa khoảng trắng hay ký tự điều khiển.".to_owned(),
        );
    }

    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("Link phải bắt đầu bằng https://.".to_owned());
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err("Link phải dùng HTTPS (https://).".to_owned());
    }
    if rest.contains(['@', '?', '#', ':', '\\']) {
        return Err(
            "Link không được chứa thông tin đăng nhập, cổng, query, fragment hoặc đường dẫn lạ."
                .to_owned(),
        );
    }

    let host = rest.strip_suffix('/').unwrap_or(rest);
    if host.is_empty() || host.contains('/') || host.len() > 253 {
        return Err("Link Cloudflare không hợp lệ.".to_owned());
    }

    let hostname = host.to_ascii_lowercase();
    let labels: Vec<&str> = hostname.split('.').collect();
    if labels.len() != 3 || labels[1] != "trycloudflare" || labels[2] != "com" {
        return Err("Link phải có dạng https://<tên>.trycloudflare.com.".to_owned());
    }
    let label = labels[0];
    let valid_label = !label.is_empty()
        && label != "api"
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if !valid_label {
        return Err("Tên miền Quick Tunnel không hợp lệ.".to_owned());
    }

    Ok(QuickTunnelLink {
        url: format!("https://{hostname}"),
        hostname,
    })
}

/// Find the first valid Quick Tunnel link in a line printed by cloudflared.
fn extract_quick_tunnel_link(line: &str) -> Option<QuickTunnelLink> {
    for (index, _) in line.match_indices("https://") {
        let token: String = line[index..]
            .chars()
            .take_while(|character| {
                !character.is_whitespace()
                    && !matches!(
                        character,
                        '|' | '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']'
                    )
            })
            .collect();
        if let Ok(link) = normalize_quick_tunnel_link(&token) {
            return Some(link);
        }
    }
    None
}

#[derive(Debug)]
pub enum TunnelError {
    TempDir(String),
    Spawn(String),
    StartupTimeout { seconds: u64 },
    ExitedBeforeReady { code: Option<i32> },
    ExitedAfterReady { code: Option<i32> },
}

impl fmt::Display for TunnelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TempDir(error) => {
                write!(
                    formatter,
                    "Không chuẩn bị được thư mục tạm cho cloudflared: {error}"
                )
            }
            Self::Spawn(error) => write!(formatter, "Không chạy được cloudflared: {error}"),
            Self::StartupTimeout { seconds } => write!(
                formatter,
                "Cloudflare chưa tạo được link sau {seconds} giây. Kiểm tra mạng, DNS hoặc tường lửa rồi thử lại."
            ),
            Self::ExitedBeforeReady { code } => write!(
                formatter,
                "cloudflared đã thoát trước khi tạo được link (mã {}). Kiểm tra kết nối mạng tới Cloudflare rồi thử lại.",
                exit_code_text(*code)
            ),
            Self::ExitedAfterReady { code } => write!(
                formatter,
                "Tunnel Cloudflare đã dừng (mã {}). Hãy bắt đầu chia sẻ lại để tạo link mới.",
                exit_code_text(*code)
            ),
        }
    }
}

fn exit_code_text(code: Option<i32>) -> String {
    code.map_or_else(|| "không rõ".to_owned(), |code| code.to_string())
}

impl std::error::Error for TunnelError {}

#[derive(Debug, Clone)]
enum TunnelState {
    Starting,
    Ready(QuickTunnelLink),
    Exited(Option<i32>),
}

/// Owns one extracted cloudflared child process, its Job Object, and its temp dir.
pub struct TunnelProcess {
    _state_tx: watch::Sender<TunnelState>,
    state_rx: watch::Receiver<TunnelState>,
    job: Option<isize>,
    process: Option<isize>,
    temp_dir: Option<TempDir>,
}

impl TunnelProcess {
    pub fn start(local_port: u16) -> Result<Self, TunnelError> {
        let temp_dir = tempfile::Builder::new()
            .prefix("rust-kvm-cloudflared-")
            .tempdir()
            .map_err(|error| TunnelError::TempDir(error.to_string()))?;
        let helper_path = temp_dir.path().join("cloudflared.exe");
        fs::write(&helper_path, CLOUDFLARED_BYTES)
            .map_err(|error| TunnelError::TempDir(error.to_string()))?;
        fs::write(temp_dir.path().join("LICENSE.txt"), CLOUDFLARED_LICENSE)
            .map_err(|error| TunnelError::TempDir(error.to_string()))?;

        let job = create_job_object()
            .map_err(|error| TunnelError::Spawn(format!("Job Object: {error}")))?;

        let mut command = Command::new(&helper_path);
        command
            .arg("tunnel")
            .arg("--no-autoupdate")
            .arg("--url")
            .arg(format!("http://127.0.0.1:{local_port}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW.0);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                close_raw_handle(handle_to_isize(job));
                return Err(TunnelError::Spawn(error.to_string()));
            }
        };

        let process = match unsafe {
            OpenProcess(
                PROCESS_SET_QUOTA
                    | PROCESS_TERMINATE
                    | PROCESS_SYNCHRONIZE
                    | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                child.id(),
            )
        } {
            Ok(handle) => handle,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                close_raw_handle(handle_to_isize(job));
                return Err(TunnelError::Spawn(error.to_string()));
            }
        };

        if let Err(error) = unsafe { AssignProcessToJobObject(job, process) } {
            unsafe {
                let _ = TerminateJobObject(job, 1);
                let _ = WaitForSingleObject(process, PROCESS_WAIT_MILLIS);
                let _ = CloseHandle(process);
                let _ = CloseHandle(job);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(TunnelError::Spawn(format!(
                "Không gắn được tiến trình vào Job Object: {error}"
            )));
        }

        let (state_tx, state_rx) = watch::channel(TunnelState::Starting);
        spawn_output_reader(child.stdout.take(), state_tx.clone());
        spawn_output_reader(child.stderr.take(), state_tx.clone());

        let wait_tx = state_tx.clone();
        thread::spawn(move || {
            let exit_code = child.wait().ok().and_then(|status| status.code());
            wait_tx.send_if_modified(|state| {
                if matches!(state, TunnelState::Exited(_)) {
                    false
                } else {
                    *state = TunnelState::Exited(exit_code);
                    true
                }
            });
        });

        Ok(Self {
            _state_tx: state_tx,
            state_rx,
            job: Some(handle_to_isize(job)),
            process: Some(handle_to_isize(process)),
            temp_dir: Some(temp_dir),
        })
    }

    /// Wait for the tunnel URL. The caller applies `TUNNEL_STARTUP_TIMEOUT`.
    pub async fn wait_ready(&mut self) -> Result<QuickTunnelLink, TunnelError> {
        loop {
            let state = self.state_rx.borrow().clone();
            match state {
                TunnelState::Starting => {}
                TunnelState::Ready(link) => return Ok(link),
                TunnelState::Exited(code) => return Err(TunnelError::ExitedBeforeReady { code }),
            }
            if self.state_rx.changed().await.is_err() {
                return Err(TunnelError::ExitedBeforeReady { code: None });
            }
        }
    }

    /// Resolve once cloudflared exits; returns its exit code if available.
    pub async fn wait_exit(&mut self) -> Option<i32> {
        loop {
            {
                let state = self.state_rx.borrow().clone();
                if let TunnelState::Exited(code) = state {
                    return code;
                }
            }
            if self.state_rx.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Stop this tunnel's process tree and remove its temporary files.
    pub fn shutdown(&mut self) {
        if let Some(job) = self.job.take() {
            unsafe {
                let _ = TerminateJobObject(raw_handle(job), 1);
            }
            if let Some(process) = self.process.take() {
                unsafe {
                    let _ = WaitForSingleObject(raw_handle(process), PROCESS_WAIT_MILLIS);
                    let _ = CloseHandle(raw_handle(process));
                }
            }
            close_raw_handle(job);
        } else if let Some(process) = self.process.take() {
            unsafe {
                let _ = WaitForSingleObject(raw_handle(process), PROCESS_WAIT_MILLIS);
                let _ = CloseHandle(raw_handle(process));
            }
        }
        let _ = self.temp_dir.take();
    }
}

impl Drop for TunnelProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn spawn_output_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    state_tx: watch::Sender<TunnelState>,
) {
    thread::spawn(move || {
        let Some(pipe) = pipe else {
            return;
        };
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            let Some(link) = extract_quick_tunnel_link(&line) else {
                continue;
            };
            state_tx.send_if_modified(|state| {
                if matches!(state, TunnelState::Starting) {
                    *state = TunnelState::Ready(link);
                    true
                } else {
                    false
                }
            });
        }
    });
}

fn create_job_object() -> windows::core::Result<HANDLE> {
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }?;
    let mut information: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    information.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if let Err(error) = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &information as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } {
        unsafe {
            let _ = CloseHandle(job);
        }
        return Err(error);
    }
    Ok(job)
}

fn raw_handle(value: isize) -> HANDLE {
    HANDLE(value as *mut core::ffi::c_void)
}

fn handle_to_isize(handle: HANDLE) -> isize {
    handle.0 as isize
}

fn close_raw_handle(value: isize) {
    unsafe {
        let _ = CloseHandle(raw_handle(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_canonical_quick_tunnel_links() {
        assert_eq!(
            normalize_quick_tunnel_link("  https://AbC-123.trycloudflare.com/ ").unwrap(),
            QuickTunnelLink {
                url: "https://abc-123.trycloudflare.com".to_owned(),
                hostname: "abc-123.trycloudflare.com".to_owned(),
            }
        );
        assert_eq!(
            normalize_quick_tunnel_link("https://a1.trycloudflare.com")
                .unwrap()
                .url,
            "https://a1.trycloudflare.com"
        );
    }

    #[test]
    fn rejects_fake_or_unsafe_links() {
        let bad_links = [
            "",
            "http://abc.trycloudflare.com",
            "abc.trycloudflare.com",
            "https://user@abc.trycloudflare.com",
            "https://abc.trycloudflare.com:8443",
            "https://abc.trycloudflare.com/path",
            "https://abc.trycloudflare.com/?x=1",
            "https://abc.trycloudflare.com?x=1",
            "https://abc.trycloudflare.com#frag",
            "https://abc.trycloudflare.com//",
            "https://a.b.trycloudflare.com",
            "https://trycloudflare.com",
            "https://api.trycloudflare.com",
            "https://abc.trycloudflare.com.evil.example",
            "https://abc.trycloudflare.com.",
            "https://-abc.trycloudflare.com",
            "https://abc-.trycloudflare.com",
            "https://abc_def.trycloudflare.com",
            "https://abc.trycloudflare.com.evil",
            "https://abc.trycloudflare.com:443",
            "https://abc.trycloudflare.com extra",
            "ftp://abc.trycloudflare.com",
        ];
        for link in bad_links {
            assert!(
                normalize_quick_tunnel_link(link).is_err(),
                "expected rejection for {link:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires network access to Cloudflare Quick Tunnel"]
    async fn real_cloudflared_produces_link_and_stops() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut tunnel = TunnelProcess::start(port).expect("start embedded cloudflared");
        let link = tokio::time::timeout(TUNNEL_STARTUP_TIMEOUT, tunnel.wait_ready())
            .await
            .expect("cloudflared startup timed out")
            .expect("cloudflared exited before producing a link");
        assert!(link.url.starts_with("https://"));
        assert!(link.hostname.ends_with(".trycloudflare.com"));
        println!("Quick Tunnel ready: {}", link.url);
        tunnel.shutdown();
        let exit_code = tokio::time::timeout(Duration::from_secs(3), tunnel.wait_exit())
            .await
            .expect("cloudflared did not exit after shutdown");
        assert!(
            exit_code.is_some(),
            "cloudflared should report an exit code"
        );
    }

    #[test]
    fn extracts_url_from_cloudflared_output() {
        let line = "|  https://sample-words-1234.trycloudflare.com  |";
        let link = extract_quick_tunnel_link(line).expect("tunnel url");
        assert_eq!(link.url, "https://sample-words-1234.trycloudflare.com");
        assert!(
            extract_quick_tunnel_link(
                "Visit https://developers.cloudflare.com/cloudflare-one/ for docs"
            )
            .is_none()
        );
        assert!(extract_quick_tunnel_link("http://sample.trycloudflare.com").is_none());
        assert!(extract_quick_tunnel_link("https://api.trycloudflare.com/tunnel").is_none());
    }
}
