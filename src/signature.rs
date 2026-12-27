//! Ed25519 verification for YSM V4 / Asset Container signatures.
//!
//! The verification input is `[0, chunkDataOffset)` — magic, summary,
//! header, schema properties and the entire chunk table. The signature is
//! the opaque `sign` bytes in the `verification` chunk payload
//! (`hash[32] + signLength(u16 LE) + sign[signLength]`).
//!
//! Trusted 32-byte public keys are read from `ed25519_keys.txt` in the mod's
//! data folder (hex, one key per line, `#` comments allowed). By default a
//! signed container is never rejected just because no trust list is
//! configured; enabling `strict_signature` in preferences rejects untrusted
//! or malformed signatures.

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use mod_api::{ClientHost, ConfigPath};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Unsigned,
    Untrusted,
    Verified,
    Malformed,
}

static KEYS: OnceLock<Mutex<Vec<[u8; 32]>>> = OnceLock::new();
static LAST: OnceLock<Mutex<Option<Status>>> = OnceLock::new();
static STRICT: AtomicBool = AtomicBool::new(false);

fn keys() -> &'static Mutex<Vec<[u8; 32]>> {
    KEYS.get_or_init(Default::default)
}

fn last() -> &'static Mutex<Option<Status>> {
    LAST.get_or_init(Default::default)
}

pub fn strict() -> bool {
    STRICT.load(Ordering::Relaxed)
}

pub fn set_strict(value: bool) {
    STRICT.store(value, Ordering::Relaxed);
}

/// Loads trusted hex public keys from `ed25519_keys.txt`. Returns the count.
pub fn load_trusted_keys(host: &dyn ClientHost) -> usize {
    let mut loaded = Vec::new();
    if let Ok(path) = ConfigPath::new("ed25519_keys.txt")
        && let Ok(bytes) = host.data_files().read(&path)
        && let Ok(text) = std::str::from_utf8(&bytes)
    {
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(key) = parse_hex_key(line) {
                loaded.push(key);
            }
        }
    }
    let count = loaded.len();
    *keys().lock().unwrap_or_else(|e| e.into_inner()) = loaded;
    count
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn parse_hex_key(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut key = [0u8; 32];
    for (index, pair) in bytes.chunks_exact(2).enumerate() {
        key[index] = (hex_val(pair[0])? << 4) | hex_val(pair[1])?;
    }
    Some(key)
}

/// Verifies a 64-byte Ed25519 signature over `input`. Returns the status and
/// records it as the last verification result for diagnostics.
pub fn verify(input: &[u8], signature: &[u8]) -> Status {
    let status = if signature.is_empty() {
        Status::Unsigned
    } else if signature.len() != 64 || Signature::from_slice(signature).is_err() {
        Status::Malformed
    } else {
        match Signature::from_slice(signature) {
            Err(_) => Status::Malformed,
            Ok(sig) => {
                let trusted = keys().lock().unwrap_or_else(|e| e.into_inner()).clone();
                if trusted.is_empty() {
                    // Open trust: no trust list configured, so keep the container
                    // loadable while still reporting the signature status.
                    Status::Untrusted
                } else if trusted.iter().any(|bytes| {
                    VerifyingKey::from_bytes(bytes).is_ok_and(|key| key.verify(input, &sig).is_ok())
                }) {
                    Status::Verified
                } else {
                    Status::Untrusted
                }
            }
        }
    };
    *last().lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
    status
}

pub fn last_status() -> Option<Status> {
    *last().lock().unwrap_or_else(|e| e.into_inner())
}

pub fn clear_last() {
    *last().lock().unwrap_or_else(|e| e.into_inner()) = None;
}
