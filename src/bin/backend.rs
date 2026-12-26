use anyhow::Result;
use clap::{Parser, Subcommand};
use rand::{Rng, RngCore};
use rust_kvm::signaling;
use std::net::SocketAddr;

#[derive(Parser)]
#[command(
    name = "rust-kvm-backend",
    version,
    about = "Rust KVM rendezvous service"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the small rendezvous service. It exchanges WebRTC handshake data only.
    SignalServer {
        #[arg(long, default_value = "0.0.0.0:47991")]
        bind: SocketAddr,
    },
    /// Generate a new room ID and a 256-bit pairing key.
    NewSession,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::SignalServer { bind } => signaling::serve(bind).await,
        Command::NewSession => new_session(),
    }
}

fn new_session() -> Result<()> {
    let mut key = [0u8; 32];
    rand::rng().fill_bytes(&mut key);
    println!("Room ID: {:05}", rand::rng().random_range(0..100_000));
    println!("Pairing key (share privately): {}", hex::encode(key));
    Ok(())
}
