use crate::{
    transport::{
        HANDSHAKE_VERSION, SessionHello, initiator_handshake_state, responder_handshake_state,
    },
    tunnel::QuickTunnelLink,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use snow::{HandshakeState, TransportState};
use std::{
    collections::HashMap,
    fmt,
    net::SocketAddr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, duplex},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, accept_hdr_async_with_config, connect_async_with_config,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
        protocol::WebSocketConfig,
    },
};
use uuid::Uuid;

pub const WS_MAX_MESSAGE_BYTES: usize = 128 * 1024;
const MAX_HANDSHAKE_MESSAGE_BYTES: usize = 4 * 1024;
const WS_BRIDGE_CHUNK_BYTES: usize = 16 * 1024;
const DUPLEX_BUFFER_BYTES: usize = 512 * 1024;
const WS_WRITE_BUFFER_BYTES: usize = 64 * 1024;
const WS_MAX_WRITE_BUFFER_BYTES: usize = 512 * 1024;

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_PAIR_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_MAX_PENDING_CONNECTIONS: usize = 8;
pub const DEFAULT_MAX_PENDING_CHANNELS: usize = 8;
pub const DEFAULT_MAX_AUTH_FAILURES: u32 = 8;

#[derive(Debug, Clone)]
pub struct TransportConfig {
    pub connect_timeout: Duration,
    pub handshake_timeout: Duration,
    pub pair_timeout: Duration,
    pub max_pending_connections: usize,
    pub max_pending_channels: usize,
    pub max_auth_failures: u32,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            pair_timeout: DEFAULT_PAIR_TIMEOUT,
            max_pending_connections: DEFAULT_MAX_PENDING_CONNECTIONS,
            max_pending_channels: DEFAULT_MAX_PENDING_CHANNELS,
            max_auth_failures: DEFAULT_MAX_AUTH_FAILURES,
        }
    }
}

#[derive(Debug)]
pub enum ServerError {
    TooManyAuthFailures,
    Closed,
}

impl fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyAuthFailures => formatter.write_str(
                "Có quá nhiều lần xác thực thất bại. Đã dừng chia sẻ; hãy bắt đầu lại để tạo link mới.",
            ),
            Self::Closed => formatter.write_str("Phiên chờ kết nối đã đóng."),
        }
    }
}

impl std::error::Error for ServerError {}

pub struct SessionStreams {
    pub video: DuplexStream,
    pub video_transport: TransportState,
    pub input: DuplexStream,
    pub input_transport: TransportState,
    pub connection: SessionConnection,
}

pub struct SessionConnection {
    stop: watch::Sender<bool>,
    tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl SessionConnection {
    pub async fn close(&self) {
        self.stop.send_replace(true);
        let handles = {
            let mut guard = self
                .tasks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = timeout(Duration::from_secs(2), handle).await;
        }
    }
}

impl Drop for SessionConnection {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(WS_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(WS_MAX_MESSAGE_BYTES))
        .write_buffer_size(WS_WRITE_BUFFER_BYTES)
        .max_write_buffer_size(WS_MAX_WRITE_BUFFER_BYTES)
}

async fn wait_stop(stop: &mut watch::Receiver<bool>) {
    if *stop.borrow() {
        return;
    }
    loop {
        if stop.changed().await.is_err() || *stop.borrow() {
            return;
        }
    }
}

fn spawn_bridge<S>(
    ws: WebSocketStream<S>,
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
) -> (DuplexStream, Vec<JoinHandle<()>>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (app_stream, network_stream) = duplex(DUPLEX_BUFFER_BYTES);
    let (mut app_reader, mut app_writer) = tokio::io::split(network_stream);
    let (mut ws_sink, mut ws_read) = ws.split();
    let (control_tx, mut control_rx) = mpsc::channel::<Message>(8);

    let mut read_stop = stop_rx.clone();
    let read_stop_tx = stop_tx.clone();
    let read_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = wait_stop(&mut read_stop) => break,
                message = ws_read.next() => match message {
                    Some(Ok(Message::Binary(data))) => {
                        if data.len() > WS_MAX_MESSAGE_BYTES
                            || app_writer.write_all(&data).await.is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if control_tx.try_send(Message::Pong(payload)).is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => break,
                    Some(Err(_)) => break,
                },
            }
        }
        let _ = app_writer.shutdown().await;
        read_stop_tx.send_replace(true);
    });

    let mut write_stop = stop_rx;
    let write_stop_tx = stop_tx;
    let write_task = tokio::spawn(async move {
        let mut buffer = vec![0_u8; WS_BRIDGE_CHUNK_BYTES];
        loop {
            tokio::select! {
                _ = wait_stop(&mut write_stop) => break,
                control = control_rx.recv() => match control {
                    Some(message) => {
                        if ws_sink.send(message).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                read = app_reader.read(&mut buffer) => match read {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let payload = Bytes::copy_from_slice(&buffer[..count]);
                        if ws_sink.send(Message::Binary(payload)).await.is_err() {
                            break;
                        }
                    }
                },
            }
        }
        write_stop_tx.send_replace(true);
        let _ = timeout(Duration::from_millis(500), ws_sink.close()).await;
    });

    (app_stream, vec![read_task, write_task])
}

struct PendingChannel {
    ws: WebSocketStream<TcpStream>,
    transport: TransportState,
    ready_frame: Bytes,
}

enum PendingSlot {
    Reserved,
    Ready(PendingChannel),
}

struct PendingGroup {
    created: Instant,
    video: Option<PendingSlot>,
    input: Option<PendingSlot>,
}

struct ServerState {
    active: Option<watch::Receiver<bool>>,
    pending: HashMap<String, PendingGroup>,
    failures: u32,
    locked_out: bool,
}

struct ServerShared {
    key: [u8; 32],
    config: TransportConfig,
    state: StdMutex<ServerState>,
    events_tx: mpsc::UnboundedSender<Result<SessionStreams, ServerError>>,
    closed: AtomicBool,
}

pub struct SessionServer {
    shared: Arc<ServerShared>,
    events_rx: mpsc::UnboundedReceiver<Result<SessionStreams, ServerError>>,
    accept_task: JoinHandle<()>,
    cleanup_task: JoinHandle<()>,
}

impl SessionServer {
    pub fn start(listener: TcpListener, key: [u8; 32]) -> Self {
        Self::start_with_config(listener, key, TransportConfig::default())
    }

    pub(crate) fn start_with_config(
        listener: TcpListener,
        key: [u8; 32],
        config: TransportConfig,
    ) -> Self {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(ServerShared {
            key,
            config,
            state: StdMutex::new(ServerState {
                active: None,
                pending: HashMap::new(),
                failures: 0,
                locked_out: false,
            }),
            events_tx,
            closed: AtomicBool::new(false),
        });
        let accept_task = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        let cleanup_task = tokio::spawn(cleanup_loop(Arc::clone(&shared)));
        Self {
            shared,
            events_rx,
            accept_task,
            cleanup_task,
        }
    }

    pub async fn accept_session(&mut self) -> Result<SessionStreams, ServerError> {
        match self.events_rx.recv().await {
            Some(Ok(streams)) => Ok(streams),
            Some(Err(error)) => Err(error),
            None => Err(ServerError::Closed),
        }
    }
}

impl Drop for SessionServer {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        self.accept_task.abort();
        self.cleanup_task.abort();
        let mut state = lock_state(&self.shared);
        state.pending.clear();
        state.active = None;
    }
}

fn lock_state(shared: &ServerShared) -> std::sync::MutexGuard<'_, ServerState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn cleanup_active(state: &mut ServerState) {
    let finished = state
        .active
        .as_ref()
        .is_some_and(|receiver| *receiver.borrow());
    if finished {
        state.active = None;
    }
}

fn prune_pending(state: &mut ServerState, now: Instant, pair_timeout: Duration) {
    state
        .pending
        .retain(|_, group| now.duration_since(group.created) < pair_timeout);
}

fn record_auth_failure(shared: &ServerShared) {
    let mut state = lock_state(shared);
    if state.locked_out {
        return;
    }
    state.failures = state.failures.saturating_add(1);
    if state.failures >= shared.config.max_auth_failures.max(1) {
        state.locked_out = true;
        state.pending.clear();
        let _ = shared.events_tx.send(Err(ServerError::TooManyAuthFailures));
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<ServerShared>) {
    let semaphore = Arc::new(Semaphore::new(shared.config.max_pending_connections.max(1)));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(value) => value,
            Err(error) => {
                if shared.closed.load(Ordering::SeqCst) {
                    break;
                }
                eprintln!("WebSocket accept failed: {error}");
                sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if shared.closed.load(Ordering::SeqCst) {
            break;
        }
        if lock_state(&shared).locked_out {
            drop(stream);
            break;
        }
        let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let connection_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let _permit = permit;
            handle_connection(stream, peer, connection_shared).await;
        });
    }
}

async fn cleanup_loop(shared: Arc<ServerShared>) {
    let tick =
        (shared.config.pair_timeout / 2).clamp(Duration::from_millis(20), Duration::from_secs(1));
    loop {
        sleep(tick).await;
        if shared.closed.load(Ordering::SeqCst) {
            break;
        }
        let mut state = lock_state(&shared);
        prune_pending(&mut state, Instant::now(), shared.config.pair_timeout);
    }
}

enum ConnectionError {
    Auth(anyhow::Error),
    Other(anyhow::Error),
}

struct Admitted {
    ws: WebSocketStream<TcpStream>,
    transport: TransportState,
    role: String,
    session: String,
    ready_frame: Bytes,
}

async fn handle_connection(stream: TcpStream, _peer: SocketAddr, shared: Arc<ServerShared>) {
    let handshake_timeout = shared.config.handshake_timeout;
    let handshake = timeout(handshake_timeout, accept_and_reserve(stream, &shared)).await;
    let admitted = match handshake {
        Ok(Ok(admitted)) => admitted,
        Ok(Err(ConnectionError::Auth(error))) => {
            eprintln!("WebSocket authentication failed: {error:#}");
            record_auth_failure(&shared);
            return;
        }
        Ok(Err(ConnectionError::Other(error))) => {
            eprintln!("WebSocket connection rejected: {error:#}");
            return;
        }
        Err(_) => {
            eprintln!("WebSocket handshake timed out");
            return;
        }
    };
    complete_or_store(&shared, admitted).await;
}

async fn accept_websocket(stream: TcpStream) -> Result<(WebSocketStream<TcpStream>, String)> {
    let path_slot = Arc::new(StdMutex::new(String::new()));
    let callback_path = Arc::clone(&path_slot);
    let ws = accept_hdr_async_with_config(
        stream,
        move |request: &Request, response: Response| {
            let path = request.uri().path().to_owned();
            *callback_path
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = path;
            Ok(response)
        },
        Some(websocket_config()),
    )
    .await
    .context("WebSocket upgrade failed")?;
    let path = {
        let guard = path_slot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.clone()
    };
    let role = match path.as_str() {
        "/video" => "video",
        "/input" => "input",
        _ => bail!("Unknown WebSocket path"),
    };
    Ok((ws, role.to_owned()))
}

async fn read_ws_message<S>(ws: &mut WebSocketStream<S>) -> Result<Vec<u8>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        match ws.next().await {
            Some(Ok(Message::Binary(data))) => {
                ensure!(
                    !data.is_empty() && data.len() <= MAX_HANDSHAKE_MESSAGE_BYTES,
                    "Invalid handshake message size"
                );
                return Ok(data.to_vec());
            }
            Some(Ok(Message::Ping(payload))) => {
                let _ = ws.send(Message::Pong(payload)).await;
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(_))) | None => {
                bail!("Connection closed during secure handshake")
            }
            Some(Ok(_)) => bail!("Unexpected message during secure handshake"),
            Some(Err(error)) => return Err(error).context("WebSocket read failed"),
        }
    }
}

async fn read_hello(
    ws: &mut WebSocketStream<TcpStream>,
    key: &[u8; 32],
) -> Result<(SessionHello, HandshakeState), ConnectionError> {
    let mut handshake_state = responder_handshake_state(key).map_err(ConnectionError::Other)?;
    let incoming = read_ws_message(ws).await.map_err(ConnectionError::Other)?;
    let mut payload = vec![0_u8; MAX_HANDSHAKE_MESSAGE_BYTES];
    let length = handshake_state
        .read_message(&incoming, &mut payload)
        .map_err(|error| {
            ConnectionError::Auth(anyhow!("Pairing-key authentication failed: {error}"))
        })?;
    let hello: SessionHello = serde_json::from_slice(&payload[..length])
        .map_err(|error| ConnectionError::Auth(anyhow!("Invalid session hello: {error}")))?;
    Ok((hello, handshake_state))
}

fn reserve_channel(shared: &ServerShared, hello: &SessionHello) -> Result<(), ConnectionError> {
    let mut state = lock_state(shared);
    if shared.closed.load(Ordering::SeqCst) || state.locked_out {
        return Err(ConnectionError::Other(anyhow!("Server is closed")));
    }
    cleanup_active(&mut state);
    prune_pending(&mut state, Instant::now(), shared.config.pair_timeout);
    if state.active.is_some() {
        return Err(ConnectionError::Other(anyhow!(
            "Another viewer is already connected"
        )));
    }
    let channels: usize = state
        .pending
        .values()
        .map(|group| group.video.is_some() as usize + group.input.is_some() as usize)
        .sum();
    if channels >= shared.config.max_pending_channels.max(1) {
        return Err(ConnectionError::Other(anyhow!("Too many pending channels")));
    }
    let group = state
        .pending
        .entry(hello.session.clone())
        .or_insert_with(|| PendingGroup {
            created: Instant::now(),
            video: None,
            input: None,
        });
    let slot = if hello.role == "video" {
        &mut group.video
    } else {
        &mut group.input
    };
    if slot.is_some() {
        return Err(ConnectionError::Other(anyhow!(
            "Duplicate channel for session"
        )));
    }
    *slot = Some(PendingSlot::Reserved);
    Ok(())
}

fn remove_reservation(shared: &ServerShared, session: &str, role: &str) {
    let mut state = lock_state(shared);
    let mut remove_group = false;
    if let Some(group) = state.pending.get_mut(session) {
        let slot = if role == "video" {
            &mut group.video
        } else {
            &mut group.input
        };
        if matches!(slot, Some(PendingSlot::Reserved)) {
            *slot = None;
        }
        remove_group = group.video.is_none() && group.input.is_none();
    }
    if remove_group {
        state.pending.remove(session);
    }
}

async fn accept_and_reserve(
    stream: TcpStream,
    shared: &Arc<ServerShared>,
) -> Result<Admitted, ConnectionError> {
    let (mut ws, path_role) = accept_websocket(stream)
        .await
        .map_err(ConnectionError::Other)?;
    let (hello, mut handshake_state) = read_hello(&mut ws, &shared.key).await?;
    if hello.version != HANDSHAKE_VERSION {
        return Err(ConnectionError::Other(anyhow!(
            "Incompatible partner app version"
        )));
    }
    if hello.role != path_role || (hello.role != "video" && hello.role != "input") {
        return Err(ConnectionError::Other(anyhow!(
            "Channel role does not match its WebSocket path"
        )));
    }
    if Uuid::parse_str(&hello.session).is_err() {
        return Err(ConnectionError::Auth(anyhow!("Invalid session identifier")));
    }
    reserve_channel(shared, &hello)?;

    let mut outgoing = vec![0_u8; MAX_HANDSHAKE_MESSAGE_BYTES];
    let length = match handshake_state.write_message(b"ready", &mut outgoing) {
        Ok(length) => length,
        Err(error) => {
            remove_reservation(shared, &hello.session, &hello.role);
            return Err(ConnectionError::Other(
                anyhow!(error).context("Could not finish secure handshake"),
            ));
        }
    };
    let transport = match handshake_state.into_transport_mode() {
        Ok(transport) => transport,
        Err(error) => {
            remove_reservation(shared, &hello.session, &hello.role);
            return Err(ConnectionError::Other(
                anyhow!(error).context("Secure handshake did not complete"),
            ));
        }
    };

    Ok(Admitted {
        ws,
        transport,
        role: hello.role,
        session: hello.session,
        ready_frame: Bytes::copy_from_slice(&outgoing[..length]),
    })
}

async fn complete_or_store(shared: &Arc<ServerShared>, admitted: Admitted) {
    let Admitted {
        ws,
        transport,
        role,
        session,
        ready_frame,
    } = admitted;
    let mut ready_pair = None;
    {
        let mut state = lock_state(shared);
        if shared.closed.load(Ordering::SeqCst) || state.locked_out {
            return;
        }
        cleanup_active(&mut state);
        prune_pending(&mut state, Instant::now(), shared.config.pair_timeout);
        if state.active.is_some() {
            return;
        }
        let Some(group) = state.pending.get_mut(&session) else {
            return;
        };
        let slot = if role == "video" {
            &mut group.video
        } else {
            &mut group.input
        };
        if !matches!(slot, Some(PendingSlot::Reserved)) {
            return;
        }
        *slot = Some(PendingSlot::Ready(PendingChannel {
            ws,
            transport,
            ready_frame,
        }));
        let both_ready = matches!(group.video, Some(PendingSlot::Ready(_)))
            && matches!(group.input, Some(PendingSlot::Ready(_)));
        if both_ready {
            let Some(group) = state.pending.remove(&session) else {
                return;
            };
            let (Some(PendingSlot::Ready(video)), Some(PendingSlot::Ready(input))) =
                (group.video, group.input)
            else {
                return;
            };
            let (stop_tx, stop_rx) = watch::channel(false);
            state.active = Some(stop_rx.clone());
            state.failures = 0;
            state.pending.clear();
            ready_pair = Some((video, input, stop_rx, stop_tx));
        }
    }

    if let Some((mut video, mut input, stop_rx, stop_tx)) = ready_pair {
        // Only answer both Noise handshakes after the two authenticated channels
        // are paired, so a competing or mixed connection never sees "ready".
        let sent = timeout(shared.config.handshake_timeout, async {
            video
                .ws
                .send(Message::Binary(video.ready_frame))
                .await
                .context("Could not send video handshake response")?;
            input
                .ws
                .send(Message::Binary(input.ready_frame))
                .await
                .context("Could not send input handshake response")?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            stop_tx.send_replace(true);
            return;
        }
        let (video_stream, mut tasks) = spawn_bridge(video.ws, stop_tx.clone(), stop_rx.clone());
        let (input_stream, input_tasks) = spawn_bridge(input.ws, stop_tx.clone(), stop_rx);
        tasks.extend(input_tasks);
        let connection = SessionConnection {
            stop: stop_tx,
            tasks: StdMutex::new(tasks),
        };
        let streams = SessionStreams {
            video: video_stream,
            video_transport: video.transport,
            input: input_stream,
            input_transport: input.transport,
            connection,
        };
        let _ = shared.events_tx.send(Ok(streams));
    }
}

async fn handshake_channel<S>(
    mut ws: WebSocketStream<S>,
    role: &str,
    session: &str,
    key: &[u8; 32],
) -> Result<(WebSocketStream<S>, TransportState)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut handshake_state = initiator_handshake_state(key)?;
    let hello = SessionHello {
        version: HANDSHAKE_VERSION,
        role: role.to_owned(),
        session: session.to_owned(),
    };
    let hello_bytes = serde_json::to_vec(&hello)?;
    let mut outgoing = vec![0_u8; MAX_HANDSHAKE_MESSAGE_BYTES];
    let length = handshake_state
        .write_message(&hello_bytes, &mut outgoing)
        .context("Could not create secure handshake message")?;
    ws.send(Message::Binary(Bytes::copy_from_slice(&outgoing[..length])))
        .await
        .context("Could not send secure handshake")?;

    let response = read_ws_message(&mut ws)
        .await
        .map_err(|_| anyhow!("Host rejected the session"))?;
    let mut payload = vec![0_u8; MAX_HANDSHAKE_MESSAGE_BYTES];
    let length = handshake_state
        .read_message(&response, &mut payload)
        .map_err(|_| anyhow!("Host rejected the pairing key"))?;
    ensure!(&payload[..length] == b"ready", "Host rejected the session");
    let transport = handshake_state
        .into_transport_mode()
        .context("Secure handshake did not complete")?;
    Ok((ws, transport))
}

async fn connect_channel(
    base_url: &str,
    role: &str,
    session: &str,
    key: &[u8; 32],
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, TransportState)> {
    let url = format!("{}/{}", base_url.trim_end_matches('/'), role);
    let (ws, _response) = connect_async_with_config(url.as_str(), Some(websocket_config()), true)
        .await
        .with_context(|| format!("Could not reach the partner through Cloudflare ({role})"))?;
    handshake_channel(ws, role, session, key).await
}

/// Connect both authenticated WebSocket channels to the partner's Quick Tunnel.
pub async fn connect_viewer(
    link: &QuickTunnelLink,
    key: &[u8; 32],
    status: Option<&mpsc::UnboundedSender<String>>,
) -> Result<SessionStreams> {
    let base_url = format!("wss://{}", link.hostname);
    connect_viewer_with_config(&base_url, key, &TransportConfig::default(), status).await
}

pub(crate) async fn connect_viewer_with_config(
    base_url: &str,
    key: &[u8; 32],
    config: &TransportConfig,
    status: Option<&mpsc::UnboundedSender<String>>,
) -> Result<SessionStreams> {
    report(status, "Đang kết nối tới Cloudflare…");
    let session = Uuid::new_v4().to_string();
    let (video_ws, video_transport, input_ws, input_transport) =
        timeout(config.connect_timeout, async {
            let (video, input) = tokio::try_join!(
                connect_channel(base_url, "video", &session, key),
                connect_channel(base_url, "input", &session, key),
            )?;
            Ok::<_, anyhow::Error>((video.0, video.1, input.0, input.1))
        })
        .await
        .map_err(|_| anyhow!("Timed out connecting to the partner through Cloudflare"))??;

    let (stop_tx, stop_rx) = watch::channel(false);
    let (video_stream, mut tasks) = spawn_bridge(video_ws, stop_tx.clone(), stop_rx.clone());
    let (input_stream, input_tasks) = spawn_bridge(input_ws, stop_tx.clone(), stop_rx);
    tasks.extend(input_tasks);
    Ok(SessionStreams {
        video: video_stream,
        video_transport,
        input: input_stream,
        input_transport,
        connection: SessionConnection {
            stop: stop_tx,
            tasks: StdMutex::new(tasks),
        },
    })
}

fn report(status: Option<&mpsc::UnboundedSender<String>>, message: &str) {
    if let Some(status) = status {
        let _ = status.send(message.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pairing::derive_pairing_key,
        transport::{read_encrypted, write_encrypted},
    };

    const TEST_HOST: &str = "host-test.trycloudflare.com";
    const TEST_PASSWORD: &str = "correct horse battery staple";

    fn test_key() -> [u8; 32] {
        derive_pairing_key(TEST_HOST, TEST_PASSWORD).unwrap()
    }

    fn test_config() -> TransportConfig {
        TransportConfig {
            connect_timeout: Duration::from_secs(3),
            handshake_timeout: Duration::from_millis(800),
            pair_timeout: Duration::from_millis(350),
            max_pending_connections: 8,
            max_pending_channels: 8,
            max_auth_failures: 8,
        }
    }

    async fn start_server(config: TransportConfig) -> (SessionServer, [u8; 32], String, u16) {
        let key = test_key();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = SessionServer::start_with_config(listener, key, config);
        (server, key, format!("ws://127.0.0.1:{port}"), port)
    }

    async fn open_channel_without_ready(
        base_url: &str,
        role: &str,
        session: &str,
        key: &[u8; 32],
    ) -> WebSocketStream<MaybeTlsStream<TcpStream>> {
        let url = format!("{base_url}/{role}");
        let (mut ws, _response) =
            connect_async_with_config(url.as_str(), Some(websocket_config()), true)
                .await
                .unwrap();
        let mut handshake = initiator_handshake_state(key).unwrap();
        let hello = SessionHello {
            version: HANDSHAKE_VERSION,
            role: role.to_owned(),
            session: session.to_owned(),
        };
        let hello_bytes = serde_json::to_vec(&hello).unwrap();
        let mut outgoing = vec![0_u8; MAX_HANDSHAKE_MESSAGE_BYTES];
        let length = handshake
            .write_message(&hello_bytes, &mut outgoing)
            .unwrap();
        ws.send(Message::Binary(Bytes::copy_from_slice(&outgoing[..length])))
            .await
            .unwrap();
        ws
    }

    async fn connect_raw_channels(
        base_url: &str,
        key: &[u8; 32],
        session: &str,
    ) -> (
        (WebSocketStream<MaybeTlsStream<TcpStream>>, TransportState),
        (WebSocketStream<MaybeTlsStream<TcpStream>>, TransportState),
    ) {
        tokio::try_join!(
            connect_channel(base_url, "video", session, key),
            connect_channel(base_url, "input", session, key),
        )
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn valid_session_round_trips_encrypted_records_and_closes() {
        let config = test_config();
        let (mut server, key, base_url, _) = start_server(config.clone()).await;

        let client_future = connect_viewer_with_config(&base_url, &key, &config, None);
        let (client, host) = tokio::join!(client_future, server.accept_session());
        let mut client = client.unwrap();
        let SessionStreams {
            mut video,
            mut video_transport,
            mut input,
            mut input_transport,
            connection,
        } = host.unwrap();

        write_encrypted(&mut video, &mut video_transport, b"video from host")
            .await
            .unwrap();
        let received = timeout(
            Duration::from_secs(2),
            read_encrypted(&mut client.video, &mut client.video_transport),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, b"video from host");

        write_encrypted(
            &mut client.input,
            &mut client.input_transport,
            b"input from viewer",
        )
        .await
        .unwrap();
        let received = timeout(
            Duration::from_secs(2),
            read_encrypted(&mut input, &mut input_transport),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, b"input from viewer");

        write_encrypted(&mut input, &mut input_transport, b"pong")
            .await
            .unwrap();
        let received = timeout(
            Duration::from_secs(2),
            read_encrypted(&mut client.input, &mut client.input_transport),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, b"pong");

        client.connection.close().await;
        let mut eof = [0_u8; 8];
        let closed = timeout(Duration::from_secs(2), video.read(&mut eof))
            .await
            .unwrap();
        assert!(matches!(closed, Ok(0) | Err(_)), "host video did not close");
        connection.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wrong_password_is_rejected_without_establishing_a_session() {
        let config = test_config();
        let (mut server, key, base_url, _) = start_server(config.clone()).await;
        let wrong_key = derive_pairing_key(TEST_HOST, "definitely wrong password").unwrap();

        let failed = timeout(
            Duration::from_secs(2),
            connect_viewer_with_config(&base_url, &wrong_key, &config, None),
        )
        .await
        .unwrap();
        assert!(failed.is_err(), "wrong password must be rejected");
        assert!(
            timeout(Duration::from_millis(250), server.accept_session())
                .await
                .is_err(),
            "host must not establish a session for a wrong password"
        );

        // A wrong attempt stays below the lockout threshold and a valid pair still works.
        let client_future = connect_viewer_with_config(&base_url, &key, &config, None);
        let (client, host) = tokio::join!(client_future, server.accept_session());
        assert!(client.is_ok());
        assert!(host.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mixed_session_ids_and_unpaired_channels_never_become_a_session() {
        let config = test_config();
        let (mut server, key, base_url, _) = start_server(config.clone()).await;
        let session_a = Uuid::new_v4().to_string();
        let session_b = Uuid::new_v4().to_string();

        let mut video_ws = open_channel_without_ready(&base_url, "video", &session_a, &key).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        let mut input_ws = open_channel_without_ready(&base_url, "input", &session_b, &key).await;

        // Neither channel may receive "ready" before its partner is authenticated.
        assert!(
            timeout(Duration::from_millis(140), video_ws.next())
                .await
                .is_err(),
            "unpaired video channel received data before authentication"
        );
        assert!(
            timeout(Duration::from_millis(140), input_ws.next())
                .await
                .is_err(),
            "unpaired input channel received data before authentication"
        );
        assert!(
            timeout(Duration::from_millis(120), server.accept_session())
                .await
                .is_err(),
            "channels with different session IDs must never be paired"
        );

        // Pending unpaired channels expire and are closed.
        let video_closed = timeout(Duration::from_secs(1), video_ws.next())
            .await
            .expect("unpaired video channel was not closed");
        assert!(
            matches!(
                video_closed,
                None | Some(Ok(Message::Close(_))) | Some(Err(_))
            ),
            "unexpected video message after expiry: {video_closed:?}"
        );
        let input_closed = timeout(Duration::from_secs(1), input_ws.next())
            .await
            .expect("unpaired input channel was not closed");
        assert!(
            matches!(
                input_closed,
                None | Some(Ok(Message::Close(_))) | Some(Err(_))
            ),
            "unexpected input message after expiry: {input_closed:?}"
        );
        assert!(
            timeout(Duration::from_millis(150), server.accept_session())
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn duplicate_channel_role_in_same_session_is_rejected() {
        let config = test_config();
        let (mut server, key, base_url, _) = start_server(config.clone()).await;
        let session = Uuid::new_v4().to_string();

        let mut first_video = open_channel_without_ready(&base_url, "video", &session, &key).await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        let duplicate = timeout(
            Duration::from_secs(2),
            connect_channel(&base_url, "video", &session, &key),
        )
        .await
        .unwrap();
        assert!(
            duplicate.is_err(),
            "duplicate video channel must be rejected"
        );
        assert!(
            timeout(Duration::from_millis(150), first_video.next())
                .await
                .is_err(),
            "first pending channel should still wait without a partner"
        );
        assert!(
            timeout(Duration::from_millis(100), server.accept_session())
                .await
                .is_err()
        );

        // A valid pair from another viewer takes over; the stale pending channel closes.
        let client_future = connect_viewer_with_config(&base_url, &key, &config, None);
        let (client, host) = tokio::join!(client_future, server.accept_session());
        assert!(client.is_ok());
        assert!(host.is_ok());
        let first_closed = timeout(Duration::from_secs(1), first_video.next())
            .await
            .expect("stale pending channel was not closed");
        assert!(
            matches!(
                first_closed,
                None | Some(Ok(Message::Close(_))) | Some(Err(_))
            ),
            "unexpected stale channel message: {first_closed:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_viewers_allow_only_one_active_session_at_a_time() {
        let mut config = test_config();
        config.pair_timeout = Duration::from_secs(2);
        let (mut server, key, base_url, _) = start_server(config.clone()).await;

        let (client_a, client_b) = tokio::join!(
            connect_viewer_with_config(&base_url, &key, &config, None),
            connect_viewer_with_config(&base_url, &key, &config, None),
        );
        let host = timeout(Duration::from_secs(2), server.accept_session())
            .await
            .unwrap()
            .unwrap();
        let winners: Vec<_> = [client_a, client_b]
            .into_iter()
            .filter(Result::is_ok)
            .collect();
        assert_eq!(
            winners.len(),
            1,
            "exactly one concurrent viewer may authenticate"
        );
        let mut client = winners.into_iter().next().unwrap().unwrap();
        let mut host = host;

        host.video.write_all(b"winner").await.unwrap();
        let mut received = [0_u8; 6];
        timeout(
            Duration::from_secs(2),
            client.video.read_exact(&mut received),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(&received, b"winner");

        // A third viewer cannot authenticate while the first session is active.
        let third = timeout(
            Duration::from_millis(500),
            connect_viewer_with_config(&base_url, &key, &config, None),
        )
        .await;
        match third {
            Err(_) => {}
            Ok(result) => assert!(result.is_err(), "active session must reject another viewer"),
        }
        assert!(
            timeout(Duration::from_millis(150), server.accept_session())
                .await
                .is_err()
        );

        // Closing the active session allows a new viewer to connect.
        host.connection.close().await;
        client.connection.close().await;
        drop(host);
        drop(client);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let client_future = connect_viewer_with_config(&base_url, &key, &config, None);
        let (next_client, next_host) = tokio::join!(client_future, server.accept_session());
        assert!(next_client.is_ok(), "reconnect after close failed");
        assert!(next_host.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversized_websocket_message_closes_both_channels() {
        let config = test_config();
        let (mut server, key, base_url, _) = start_server(config.clone()).await;
        let session = Uuid::new_v4().to_string();
        let ((mut video_ws, _video_transport), (mut input_ws, _input_transport)) =
            connect_raw_channels(&base_url, &key, &session).await;
        let mut host = timeout(Duration::from_secs(2), server.accept_session())
            .await
            .unwrap()
            .unwrap();

        let oversized = vec![7_u8; WS_MAX_MESSAGE_BYTES + 1];
        let _ = video_ws.send(Message::Binary(Bytes::from(oversized))).await;

        let mut buffer = [0_u8; 16];
        let video_closed = timeout(Duration::from_secs(2), host.video.read(&mut buffer))
            .await
            .unwrap();
        assert!(matches!(video_closed, Ok(0) | Err(_)));
        let input_closed = timeout(Duration::from_secs(2), host.input.read(&mut buffer))
            .await
            .unwrap();
        assert!(matches!(input_closed, Ok(0) | Err(_)));
        let peer_closed = timeout(Duration::from_secs(2), input_ws.next())
            .await
            .unwrap();
        assert!(
            matches!(
                peer_closed,
                None | Some(Ok(Message::Close(_))) | Some(Err(_))
            ),
            "input channel should close when video fails"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_one_channel_closes_the_other_channel() {
        let config = test_config();
        let (mut server, key, base_url, _) = start_server(config.clone()).await;
        let session = Uuid::new_v4().to_string();
        let ((video_ws, _video_transport), (mut input_ws, _input_transport)) =
            connect_raw_channels(&base_url, &key, &session).await;
        let mut host = timeout(Duration::from_secs(2), server.accept_session())
            .await
            .unwrap()
            .unwrap();

        drop(video_ws);
        let mut buffer = [0_u8; 16];
        let video_closed = timeout(Duration::from_secs(2), host.video.read(&mut buffer))
            .await
            .unwrap();
        assert!(matches!(video_closed, Ok(0) | Err(_)));
        let input_closed = timeout(Duration::from_secs(2), host.input.read(&mut buffer))
            .await
            .unwrap();
        assert!(matches!(input_closed, Ok(0) | Err(_)));
        let peer_closed = timeout(Duration::from_secs(2), input_ws.next())
            .await
            .unwrap();
        assert!(
            matches!(
                peer_closed,
                None | Some(Ok(Message::Close(_))) | Some(Err(_))
            ),
            "input channel should close when video disconnects"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handshake_timeout_frees_the_pending_connection_slot() {
        let mut config = test_config();
        config.handshake_timeout = Duration::from_millis(120);
        // A valid session needs both channels concurrently, so keep the pool at 2:
        // one silent connection must not permanently consume the only free slot.
        config.max_pending_connections = 2;
        config.pair_timeout = Duration::from_secs(2);
        let (mut server, key, base_url, port) = start_server(config.clone()).await;

        let silent = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        assert!(
            timeout(Duration::from_millis(80), server.accept_session())
                .await
                .is_err()
        );
        tokio::time::sleep(Duration::from_millis(180)).await;
        drop(silent);

        let client_future = connect_viewer_with_config(&base_url, &key, &config, None);
        let (client, host) = timeout(Duration::from_secs(3), async {
            tokio::join!(client_future, server.accept_session())
        })
        .await
        .expect("valid viewer did not complete after the handshake timeout");
        assert!(
            client.is_ok(),
            "connection slot was not released after handshake timeout"
        );
        assert!(host.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn viewer_connect_timeout_is_enforced() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => held.push(stream),
                    Err(_) => break,
                }
            }
        });
        let mut config = test_config();
        config.connect_timeout = Duration::from_millis(150);
        let key = test_key();
        let result = timeout(
            Duration::from_secs(2),
            connect_viewer_with_config(&format!("ws://{addr}"), &key, &config, None),
        )
        .await
        .unwrap();
        let error = result.err().expect("silent server must time out");
        assert!(
            format!("{error:#}").contains("Timed out connecting to the partner through Cloudflare"),
            "unexpected error: {error:#}"
        );
        hold.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires network access to Cloudflare Quick Tunnel"]
    async fn real_quick_tunnel_end_to_end() {
        use crate::tunnel::{TUNNEL_STARTUP_TIMEOUT, TunnelProcess};

        let key = test_key();
        let config = test_config();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut server = SessionServer::start_with_config(listener, key, config);
        let mut tunnel = TunnelProcess::start(port).expect("start cloudflared");
        let link = timeout(TUNNEL_STARTUP_TIMEOUT, tunnel.wait_ready())
            .await
            .expect("tunnel startup timed out")
            .expect("tunnel exited before ready");
        println!("Testing through {}", link.url);

        let mut attempt = 0;
        let (client, host) = loop {
            attempt += 1;
            let result = timeout(Duration::from_secs(25), async {
                let client = connect_viewer(&link, &key, None).await?;
                let host = server
                    .accept_session()
                    .await
                    .map_err(|error| anyhow!("{error}"))?;
                Ok::<_, anyhow::Error>((client, host))
            })
            .await;
            match result {
                Ok(Ok(pair)) => break pair,
                Ok(Err(error)) if attempt < 15 => {
                    println!("Tunnel not ready on attempt {attempt}: {error:#}");
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                Ok(Err(error)) => panic!("Quick Tunnel session failed: {error:#}"),
                Err(_) => panic!("Quick Tunnel session timed out"),
            }
        };

        let mut client = client;
        let SessionStreams {
            mut video,
            mut video_transport,
            mut input,
            mut input_transport,
            connection,
        } = host;
        write_encrypted(&mut video, &mut video_transport, b"via quick tunnel")
            .await
            .unwrap();
        let received = timeout(
            Duration::from_secs(5),
            read_encrypted(&mut client.video, &mut client.video_transport),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, b"via quick tunnel");
        write_encrypted(
            &mut client.input,
            &mut client.input_transport,
            b"input tunnel",
        )
        .await
        .unwrap();
        let received = timeout(
            Duration::from_secs(5),
            read_encrypted(&mut input, &mut input_transport),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, b"input tunnel");

        client.connection.close().await;
        connection.close().await;
        tunnel.shutdown();
        let exit_code = timeout(Duration::from_secs(3), tunnel.wait_exit())
            .await
            .expect("cloudflared did not exit");
        assert!(exit_code.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn too_many_auth_failures_lock_the_server() {
        let mut config = test_config();
        config.max_auth_failures = 1;
        let (mut server, key, base_url, _) = start_server(config.clone()).await;
        let wrong_key = derive_pairing_key(TEST_HOST, "another wrong password").unwrap();
        let failed = timeout(
            Duration::from_secs(2),
            connect_viewer_with_config(&base_url, &wrong_key, &config, None),
        )
        .await
        .unwrap();
        assert!(failed.is_err());

        let server_event = timeout(Duration::from_secs(1), server.accept_session())
            .await
            .expect("lockout event was not delivered");
        assert!(
            matches!(server_event, Err(ServerError::TooManyAuthFailures)),
            "expected lockout error"
        );

        let after_lockout = timeout(
            Duration::from_secs(2),
            connect_viewer_with_config(&base_url, &key, &config, None),
        )
        .await;
        match after_lockout {
            Err(_) => {}
            Ok(result) => assert!(
                result.is_err(),
                "locked-out server must not accept sessions"
            ),
        }
    }
}
