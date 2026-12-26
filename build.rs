use sha2::{Digest, Sha256};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

const CLOUDFLARED_VERSION: &str = "2026.12.2";
const CLOUDFLARED_SHA256: &str = "6957105ACAF646BD45A85F651057BDE93738A7124DC41D6324F8ABFE530A7264";

fn sha256_hex(path: &Path) -> Result<String, std::io::Error> {
    let bytes = fs::read(path)?;
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02X}");
    }
    Ok(hex)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    // Only the Windows application embeds and runs the tunnel helper.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let helper = manifest_dir
        .join("assets")
        .join("cloudflared-windows-amd64.exe");
    let license = manifest_dir.join("licenses").join("cloudflared.txt");

    println!("cargo:rerun-if-changed={}", helper.display());
    println!("cargo:rerun-if-changed={}", license.display());

    if !helper.is_file() {
        panic!(
            "Missing embedded Cloudflare helper: {}\nRun the pinned preparation step first:\n  pwsh -File scripts/prepare-cloudflared.ps1",
            helper.display()
        );
    }

    let actual_hash = sha256_hex(&helper).unwrap_or_else(|error| {
        panic!("Could not read {}: {error}", helper.display());
    });
    if actual_hash != CLOUDFLARED_SHA256 {
        panic!(
            "Embedded Cloudflare helper failed integrity check.\nExpected cloudflared {CLOUDFLARED_VERSION} SHA-256 {CLOUDFLARED_SHA256}\nActual SHA-256 {actual_hash}\nRe-run: pwsh -File scripts/prepare-cloudflared.ps1 -Force"
        );
    }

    let license_bytes = fs::read(&license).unwrap_or_else(|error| {
        panic!(
            "Missing or unreadable cloudflared license {}: {error}",
            license.display()
        );
    });
    if license_bytes.is_empty() {
        panic!("cloudflared license {} is empty", license.display());
    }
}
