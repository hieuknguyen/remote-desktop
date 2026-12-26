use crate::protocol::MAX_WIRE_RECORD;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use snow::{Builder, HandshakeState, TransportState, params::NoiseParams};
use std::str::FromStr;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const NOISE_PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
pub const HANDSHAKE_VERSION: u8 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHello {
    pub version: u8,
    pub role: String,
    pub session: String,
}

fn noise_builder(key: &[u8; 32]) -> Result<Builder<'_>> {
    let params = NoiseParams::from_str(NOISE_PATTERN).context("Invalid Noise protocol name")?;
    Builder::new(params)
        .psk(0, key)
        .context("Could not configure pairing-key authentication")
}

pub fn initiator_handshake_state(key: &[u8; 32]) -> Result<HandshakeState> {
    noise_builder(key)?
        .build_initiator()
        .context("Could not start secure handshake")
}

pub fn responder_handshake_state(key: &[u8; 32]) -> Result<HandshakeState> {
    noise_builder(key)?
        .build_responder()
        .context("Could not start secure handshake")
}

pub async fn write_encrypted<W>(
    writer: &mut W,
    transport: &mut TransportState,
    plaintext: &[u8],
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut ciphertext = vec![0; plaintext.len() + 32];
    let length = transport
        .write_message(plaintext, &mut ciphertext)
        .context("Could not encrypt session record")?;
    write_wire(writer, &ciphertext[..length]).await
}

pub async fn read_encrypted<R>(reader: &mut R, transport: &mut TransportState) -> Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let ciphertext = read_wire(reader).await?;
    let mut plaintext = vec![0; MAX_WIRE_RECORD];
    let length = transport
        .read_message(&ciphertext, &mut plaintext)
        .context("Encrypted session record failed authentication")?;
    plaintext.truncate(length);
    Ok(plaintext)
}

async fn write_wire<W>(writer: &mut W, bytes: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    ensure!(
        bytes.len() <= MAX_WIRE_RECORD,
        "Session record is too large"
    );
    let length = u32::try_from(bytes.len()).context("Session record length overflow")?;
    writer.write_u32(length).await?;
    writer.write_all(bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) async fn read_wire<R>(reader: &mut R) -> Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let length = reader.read_u32().await? as usize;
    if length == 0 || length > MAX_WIRE_RECORD {
        bail!("Invalid session record length: {length}");
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(bytes)
}
