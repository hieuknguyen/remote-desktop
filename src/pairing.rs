use anyhow::{Result, anyhow, ensure};
use argon2::Argon2;
use rand::Rng;

const MIN_KEY_CHARACTERS: usize = 8;
const MAX_KEY_BYTES: usize = 256;
const GENERATED_KEY_CHARACTERS: usize = 20;
const KEY_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$";

pub fn generate_pairing_key() -> String {
    let mut rng = rand::rng();
    (0..GENERATED_KEY_CHARACTERS)
        .map(|_| KEY_ALPHABET[rng.random_range(0..KEY_ALPHABET.len())] as char)
        .collect()
}

/// Derive the Noise PSK from the canonical Quick Tunnel hostname and password.
pub fn derive_pairing_key(hostname: &str, pairing_key: &str) -> Result<[u8; 32]> {
    let pairing_key = pairing_key.trim();
    ensure!(!hostname.is_empty(), "Missing Cloudflare hostname");
    ensure!(
        pairing_key.chars().count() >= MIN_KEY_CHARACTERS,
        "Pairing key must contain at least {MIN_KEY_CHARACTERS} characters"
    );
    ensure!(
        pairing_key.len() <= MAX_KEY_BYTES,
        "Pairing key must be at most {MAX_KEY_BYTES} UTF-8 bytes"
    );

    let salt = format!("rust-kvm-pairing-v2:{hostname}");
    let mut derived = [0_u8; 32];
    Argon2::default()
        .hash_password_into(pairing_key.as_bytes(), salt.as_bytes(), &mut derived)
        .map_err(|error| anyhow!("Could not derive the pairing key: {error}"))?;
    Ok(derived)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_key_depends_on_hostname_and_password() {
        let host = "demo-123.trycloudflare.com";
        let key = derive_pairing_key(host, "correct horse battery").unwrap();
        assert_eq!(
            key,
            derive_pairing_key(host, "  correct horse battery  ").unwrap()
        );
        assert_ne!(
            key,
            derive_pairing_key("other-123.trycloudflare.com", "correct horse battery").unwrap()
        );
        assert_ne!(key, derive_pairing_key(host, "different password").unwrap());
        assert!(derive_pairing_key(host, "short").is_err());
    }

    #[test]
    fn generated_key_is_strong_and_allowed() {
        let first = generate_pairing_key();
        let second = generate_pairing_key();
        assert_eq!(first.chars().count(), GENERATED_KEY_CHARACTERS);
        assert_ne!(first, second);
        derive_pairing_key("demo-123.trycloudflare.com", &first).unwrap();
    }
}
