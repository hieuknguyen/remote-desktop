use crate::protocol::{MAX_SIGNAL_MESSAGE_BYTES, ROOM_TTL_SECS, SignalRequest, SignalResponse};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Mutex,
    time::timeout,
};

#[derive(Debug, Serialize, Deserialize)]
struct RoomRegistration {
    address: SocketAddr,
    registered_at: u64,
    #[serde(default)]
    offer: Option<String>,
    #[serde(default)]
    answer: Option<String>,
}

type Rooms = Arc<Mutex<HashMap<String, RoomRegistration>>>;

pub async fn serve(bind: SocketAddr) -> Result<()> {
    let listener = TcpListener::bind(bind)
        .await
        .with_context(|| format!("Could not bind rendezvous service to {bind}"))?;
    let state_file = default_state_file();
    let mut stored_rooms = load_rooms(&state_file)
        .with_context(|| format!("Could not load room state from {}", state_file.display()))?;
    prune_expired(&mut stored_rooms);
    persist_rooms(&state_file, &stored_rooms)
        .with_context(|| format!("Could not save room state to {}", state_file.display()))?;
    let rooms: Rooms = Arc::new(Mutex::new(stored_rooms));
    println!(
        "Rendezvous service listening on {bind}; signaling only, no video/input relay. Room state: {}",
        state_file.display()
    );

    loop {
        let (stream, peer) = listener.accept().await?;
        let rooms = Arc::clone(&rooms);
        let state_file = state_file.clone();
        tokio::spawn(async move {
            if let Err(error) = handle(stream, peer, rooms, state_file).await {
                eprintln!("Signal request from {peer} failed: {error:#}");
            }
        });
    }
}

async fn handle(
    stream: TcpStream,
    peer: SocketAddr,
    rooms: Rooms,
    state_file: PathBuf,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    timeout(Duration::from_secs(10), reader.read_line(&mut line))
        .await
        .context("Timed out waiting for signal request")??;
    if line.len() > MAX_SIGNAL_MESSAGE_BYTES {
        bail!("Signal request is too large");
    }
    let request: SignalRequest = serde_json::from_str(&line).context("Invalid signal request")?;
    let response = match request {
        SignalRequest::Publish {
            room,
            address: requested_address,
            port,
        } => {
            validate_room(&room)?;
            let detected_endpoint = port.is_some();
            let Some(public_port) = port
                .or_else(|| requested_address.map(|address| address.port()))
                .filter(|port| *port != 0)
            else {
                let mut bytes = serde_json::to_vec(&SignalResponse::Error {
                    message: "Publish request must include a nonzero public port".to_owned(),
                })?;
                bytes.push(b'\n');
                write_half.write_all(&bytes).await?;
                write_half.shutdown().await?;
                return Ok(());
            };
            let address = SocketAddr::new(normalize_ip(peer.ip()), public_port);
            let mut table = rooms.lock().await;
            prune_expired(&mut table);
            table.insert(
                room.clone(),
                RoomRegistration {
                    address,
                    registered_at: unix_time_secs(),
                    offer: None,
                    answer: None,
                },
            );
            match persist_rooms(&state_file, &table) {
                Ok(()) => {
                    println!("Registered room {room} at {address} (source {peer}).");
                    if detected_endpoint {
                        SignalResponse::PublishedEndpoint { address }
                    } else {
                        SignalResponse::Published
                    }
                }
                Err(error) => SignalResponse::Error {
                    message: format!("Could not persist room registration: {error:#}"),
                },
            }
        }
        SignalRequest::Lookup { room } => {
            validate_room(&room)?;
            let mut table = rooms.lock().await;
            prune_expired(&mut table);
            let result = match table.get(&room).map(|registration| registration.address) {
                Some(address) => SignalResponse::Endpoint { address },
                None => SignalResponse::Missing,
            };
            match persist_rooms(&state_file, &table) {
                Ok(()) => result,
                Err(error) => SignalResponse::Error {
                    message: format!("Could not persist room lookup: {error:#}"),
                },
            }
        }
        SignalRequest::PublishOffer { room, offer } => {
            validate_room(&room)?;
            if offer.len() > MAX_SIGNAL_MESSAGE_BYTES / 2 {
                SignalResponse::Error {
                    message: "WebRTC offer is too large".to_owned(),
                }
            } else {
                let mut table = rooms.lock().await;
                prune_expired(&mut table);
                let publisher_ip = normalize_ip(peer.ip());
                let address = SocketAddr::new(publisher_ip, 0);
                let room_in_use = table.get(&room).is_some_and(|registration| {
                    registration.address.ip() != publisher_ip
                        && registration.offer.as_deref() != Some(offer.as_str())
                });
                if room_in_use {
                    SignalResponse::Error {
                        message: "Room ID is already in use; generate a new code".to_owned(),
                    }
                } else {
                    if let Some(registration) = table.get_mut(&room) {
                        registration.offer = Some(offer);
                        registration.answer = None;
                        registration.address = address;
                        registration.registered_at = unix_time_secs();
                    } else {
                        table.insert(
                            room,
                            RoomRegistration {
                                address,
                                registered_at: unix_time_secs(),
                                offer: Some(offer),
                                answer: None,
                            },
                        );
                    }
                    match persist_rooms(&state_file, &table) {
                        Ok(()) => SignalResponse::Published,
                        Err(error) => SignalResponse::Error {
                            message: format!("Could not persist WebRTC offer: {error:#}"),
                        },
                    }
                }
            }
        }
        SignalRequest::LookupOffer { room } => {
            validate_room(&room)?;
            let mut table = rooms.lock().await;
            prune_expired(&mut table);
            let response = table
                .get(&room)
                .and_then(|registration| registration.offer.clone())
                .map(|offer| SignalResponse::Offer { offer })
                .unwrap_or(SignalResponse::Missing);
            match persist_rooms(&state_file, &table) {
                Ok(()) => response,
                Err(error) => SignalResponse::Error {
                    message: format!("Could not persist WebRTC lookup: {error:#}"),
                },
            }
        }
        SignalRequest::PublishAnswer { room, answer } => {
            validate_room(&room)?;
            if answer.len() > MAX_SIGNAL_MESSAGE_BYTES / 2 {
                SignalResponse::Error {
                    message: "WebRTC answer is too large".to_owned(),
                }
            } else {
                let mut table = rooms.lock().await;
                prune_expired(&mut table);
                let response = match table.get_mut(&room) {
                    Some(registration) if registration.offer.is_some() => {
                        registration.answer = Some(answer);
                        SignalResponse::Published
                    }
                    _ => SignalResponse::Missing,
                };
                match persist_rooms(&state_file, &table) {
                    Ok(()) => response,
                    Err(error) => SignalResponse::Error {
                        message: format!("Could not persist WebRTC answer: {error:#}"),
                    },
                }
            }
        }
        SignalRequest::LookupAnswer { room } => {
            validate_room(&room)?;
            let mut table = rooms.lock().await;
            prune_expired(&mut table);
            let response = match table.get(&room) {
                Some(registration) => registration
                    .answer
                    .clone()
                    .map(|answer| SignalResponse::Answer { answer })
                    .unwrap_or(SignalResponse::Pending),
                None => SignalResponse::Missing,
            };
            match persist_rooms(&state_file, &table) {
                Ok(()) => response,
                Err(error) => SignalResponse::Error {
                    message: format!("Could not persist WebRTC answer lookup: {error:#}"),
                },
            }
        }
    };
    let mut bytes = serde_json::to_vec(&response)?;
    bytes.push(b'\n');
    write_half.write_all(&bytes).await?;
    write_half.shutdown().await?;
    Ok(())
}

fn default_state_file() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from("/var/lib/rust-kvm-signal/rooms.json")
    }
    #[cfg(not(target_os = "linux"))]
    {
        PathBuf::from("rust-kvm-rooms.json")
    }
}

fn load_rooms(path: &Path) -> Result<HashMap<String, RoomRegistration>> {
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let bytes = fs::read(path).with_context(|| format!("Could not read {}", path.display()))?;
    serde_json::from_slice(&bytes).context("Room state file contains invalid JSON")
}

fn persist_rooms(path: &Path, rooms: &HashMap<String, RoomRegistration>) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("Could not create state directory {}", parent.display()))?;
    }
    let temporary_path = path.with_extension("tmp");
    let bytes = serde_json::to_vec(rooms).context("Could not encode room state")?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary_path)
        .with_context(|| format!("Could not open {}", temporary_path.display()))?;
    file.write_all(&bytes)
        .with_context(|| format!("Could not write {}", temporary_path.display()))?;
    file.sync_all()
        .with_context(|| format!("Could not flush {}", temporary_path.display()))?;
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path).with_context(|| format!("Could not replace {}", path.display()))?;
    }
    fs::rename(&temporary_path, path)
        .with_context(|| format!("Could not install state file {}", path.display()))?;
    Ok(())
}

fn validate_room(room: &str) -> Result<()> {
    if room.len() != 5 || !room.bytes().all(|b| b.is_ascii_digit()) {
        bail!("Room ID must contain exactly 5 ASCII digits");
    }
    Ok(())
}

fn prune_expired(table: &mut HashMap<String, RoomRegistration>) {
    let now = unix_time_secs();
    table.retain(|_, registration| now.saturating_sub(registration.registered_at) < ROOM_TTL_SECS);
}

fn unix_time_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ipv6) => ipv6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(ipv6)),
        IpAddr::V4(ipv4) => IpAddr::V4(ipv4),
    }
}

pub async fn publish(signal: SocketAddr, room: &str, port: u16) -> Result<SocketAddr> {
    let response = request(
        signal,
        SignalRequest::Publish {
            room: room.to_owned(),
            address: None,
            port: Some(port),
        },
    )
    .await?;
    match response {
        SignalResponse::PublishedEndpoint { address } => Ok(address),
        SignalResponse::Published => bail!("Rendezvous server does not support endpoint detection"),
        SignalResponse::Error { message } => bail!("Rendezvous rejected host: {message}"),
        other => bail!("Unexpected rendezvous response: {other:?}"),
    }
}

pub async fn lookup(signal: SocketAddr, room: &str) -> Result<SocketAddr> {
    let response = request(
        signal,
        SignalRequest::Lookup {
            room: room.to_owned(),
        },
    )
    .await?;
    match response {
        SignalResponse::Endpoint { address } => Ok(address),
        SignalResponse::Missing => bail!("Room not found or its 5-minute registration expired"),
        SignalResponse::Error { message } => bail!("Rendezvous rejected lookup: {message}"),
        other => bail!("Unexpected rendezvous response: {other:?}"),
    }
}

pub async fn publish_offer(signal: SocketAddr, room: &str, offer: String) -> Result<()> {
    match request(
        signal,
        SignalRequest::PublishOffer {
            room: room.to_owned(),
            offer,
        },
    )
    .await?
    {
        SignalResponse::Published => Ok(()),
        SignalResponse::Error { message } => bail!("Rendezvous rejected WebRTC offer: {message}"),
        other => bail!("Unexpected rendezvous response to WebRTC offer: {other:?}"),
    }
}

pub async fn lookup_offer(signal: SocketAddr, room: &str) -> Result<String> {
    match request(
        signal,
        SignalRequest::LookupOffer {
            room: room.to_owned(),
        },
    )
    .await?
    {
        SignalResponse::Offer { offer } => Ok(offer),
        SignalResponse::Missing => bail!("Room not found or its 5-minute registration expired"),
        SignalResponse::Error { message } => bail!("Rendezvous rejected offer lookup: {message}"),
        other => bail!("Unexpected rendezvous response to WebRTC offer lookup: {other:?}"),
    }
}

pub async fn publish_answer(signal: SocketAddr, room: &str, answer: String) -> Result<()> {
    match request(
        signal,
        SignalRequest::PublishAnswer {
            room: room.to_owned(),
            answer,
        },
    )
    .await?
    {
        SignalResponse::Published => Ok(()),
        SignalResponse::Missing => {
            bail!("Host session disappeared before the answer was published")
        }
        SignalResponse::Error { message } => bail!("Rendezvous rejected WebRTC answer: {message}"),
        other => bail!("Unexpected rendezvous response to WebRTC answer: {other:?}"),
    }
}

pub async fn lookup_answer(signal: SocketAddr, room: &str) -> Result<Option<String>> {
    match request(
        signal,
        SignalRequest::LookupAnswer {
            room: room.to_owned(),
        },
    )
    .await?
    {
        SignalResponse::Answer { answer } => Ok(Some(answer)),
        SignalResponse::Pending => Ok(None),
        SignalResponse::Missing => bail!("Host session disappeared before the answer arrived"),
        SignalResponse::Error { message } => bail!("Rendezvous rejected answer lookup: {message}"),
        other => bail!("Unexpected rendezvous response to WebRTC answer lookup: {other:?}"),
    }
}

async fn request(signal: SocketAddr, request: SignalRequest) -> Result<SignalResponse> {
    timeout(Duration::from_secs(8), exchange(signal, request))
        .await
        .with_context(|| format!("Timed out contacting rendezvous service at {signal}"))?
}

async fn exchange(signal: SocketAddr, request: SignalRequest) -> Result<SignalResponse> {
    let mut stream = TcpStream::connect(signal)
        .await
        .with_context(|| format!("Could not reach rendezvous service at {signal}"))?;
    let mut bytes = serde_json::to_vec(&request)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    stream.shutdown().await?;

    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).await?;
    serde_json::from_str(&line).context("Invalid response from rendezvous service")
}
