use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, time::Duration};

pub const MAX_WIRE_RECORD: usize = 65_535;
pub const VIDEO_CHUNK_SIZE: usize = 60_000;
pub const MAX_VIDEO_SIZE: usize = 16 * 1024 * 1024;
pub const MAX_CLIPBOARD_BYTES: usize = 8 * 1024;
pub const ROOM_TTL_SECS: u64 = 300;
pub const MAX_SIGNAL_MESSAGE_BYTES: usize = 128 * 1024;
pub const INPUT_STATUS_RECORD: u8 = 0x03;
pub const VIDEO_HEARTBEAT_RECORD: u8 = 0x04;
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
pub const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SignalRequest {
    Publish {
        room: String,
        #[serde(default)]
        address: Option<SocketAddr>,
        #[serde(default)]
        port: Option<u16>,
    },
    Lookup {
        room: String,
    },
    PublishOffer {
        room: String,
        offer: String,
    },
    LookupOffer {
        room: String,
    },
    PublishAnswer {
        room: String,
        answer: String,
    },
    LookupAnswer {
        room: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SignalResponse {
    Published,
    PublishedEndpoint { address: SocketAddr },
    Endpoint { address: SocketAddr },
    Offer { offer: String },
    Answer { answer: String },
    Pending,
    Missing,
    Error { message: String },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputEvent {
    Heartbeat,
    MouseMove { x: i32, y: i32 },
    MouseButton { button: String, down: bool },
    MouseScroll { x: i32, y: i32 },
    Key { code: String, down: bool },
    ClipboardText { text: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClipboardMessage {
    pub text: String,
}
