//! Versioned preferences and a two-pool 72 h cache maintainer.
//!
//! `selection.json` is kept as the preference file for compatibility with
//! existing installs; schema 1 adds settings, an animation override and a
//! schema marker while still reading the original `{model,texture,stars}`
//! layout. Schema 2 drops the stale cross-session animation override. Schema
//! 3 migrates the old alphabetically-sorted texture index to the model's real
//! default texture. The `cache/` folder holds access stamps for loaded model sources;
//! entries are swept in bounded pages so a tick never walks the whole folder.

use mod_api::{ClientHost, ConfigPath};
use serde_json::{Value, json};
use std::collections::HashMap;

pub const PREF_FILE: &str = "selection.json";
pub const CACHE_FOLDER: &str = "cache";
pub const SCHEMA: u32 = 4;
/// Hot pool: 24 h. Cold pool: 24-72 h. Older than 72 h is swept.
pub const HOT_MS: u64 = 24 * 3600 * 1000;
pub const COLD_MS: u64 = 72 * 3600 * 1000;
/// Bounded number of cache entries inspected per maintenance pass.
const SWEEP_BATCH: u32 = 8;

#[derive(Clone, Debug, Default)]
pub struct Preferences {
    pub model: Option<String>,
    pub texture: usize,
    pub stars: Vec<String>,
    pub settings: HashMap<String, bool>,
    /// Per-model optional extra parts the player enabled; absent means only the
    /// main character is shown.
    pub parts_enabled: HashMap<String, Vec<String>>,
    pub anim_override: Option<String>,
    /// True when loaded from schema < 3, where the texture index followed the
    /// old alphabetical order (auxiliary `arrow` icon at slot 0).
    pub legacy_texture: bool,
}

impl Preferences {
    /// Reads versioned preferences, migrating an unversioned selection file.
    pub fn load(host: &dyn ClientHost) -> Self {
        let Ok(path) = ConfigPath::new(PREF_FILE) else {
            return Self::default();
        };
        let Ok(bytes) = host.data_files().read(&path) else {
            return Self::default();
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return Self::default();
        };
        let model = value
            .get("model")
            .and_then(Value::as_str)
            .map(|id| {
                if id.contains('/') {
                    id.to_owned()
                } else {
                    format!("local/{id}")
                }
            });
        let texture = value
            .get("texture")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let stars = value
            .get("stars")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let settings = value
            .get("settings")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_bool().map(|b| (k.clone(), b)))
                    .collect()
            })
            .unwrap_or_default();
        let parts_enabled = value
            .get("parts_enabled")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(model, list)| {
                        let keys = list
                            .as_array()?
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>();
                        Some((model.clone(), keys))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Schema 1 persisted the debug animation override across launches; a
        // stale value (e.g. "idle") froze both the preview and the world model
        // in one animation. Drop it once when migrating to schema 2.
        let schema = value.get("schema").and_then(Value::as_u64).unwrap_or(1);
        let anim_override = if schema >= 2 {
            value
                .get("anim_override")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        Self {
            model,
            texture,
            stars,
            settings,
            parts_enabled,
            anim_override,
            legacy_texture: schema < 3,
        }
    }

    /// Writes schema-3 preferences atomically enough for a single-client file.
    pub fn save(&self, host: &dyn ClientHost) {
        let Ok(path) = ConfigPath::new(PREF_FILE) else {
            return;
        };
        let settings: serde_json::Map<String, Value> = self
            .settings
            .iter()
            .map(|(k, v)| (k.clone(), Value::Bool(*v)))
            .collect();
        let value = json!({
            "schema": SCHEMA,
            "model": self.model,
            "texture": self.texture,
            "stars": self.stars,
            "settings": settings,
            "parts_enabled": self.parts_enabled,
            "anim_override": self.anim_override,
        });
        if let Ok(bytes) = serde_json::to_vec_pretty(&value) {
            let _ = host.data_files().write(&path, &bytes);
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheStats {
    pub hot: u32,
    pub cold: u32,
    pub swept: u32,
}

/// Records that `key` was used at `now`, so it stays in the hot pool.
pub fn touch(host: &dyn ClientHost, key: &str, now: u64) {
    let safe: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .take(96)
        .collect();
    if safe.is_empty() {
        return;
    }
    let Ok(path) = ConfigPath::new(&format!("{CACHE_FOLDER}/{safe}.stamp")) else {
        return;
    };
    let _ = host.data_files().write(&path, key.as_bytes());
    let _ = now;
}

/// Sweeps at most `SWEEP_BATCH` expired entries from `cache/` and reports the
/// two-pool occupancy. Expired means older than 72 h by `modified_millis`.
pub fn maintain(host: &dyn ClientHost, now: u64) -> CacheStats {
    let Ok(folder) = ConfigPath::new(CACHE_FOLDER) else {
        return CacheStats::default();
    };
    let mut stats = CacheStats::default();
    let mut after: Option<String> = None;
    for _ in 0..8 {
        let Ok(page) = host.data_files().list(&folder, after.as_deref(), 64) else {
            break;
        };
        if page.is_empty() {
            break;
        }
        let last_name = page.last().map(|entry| entry.name.clone());
        for entry in page {
            let age = now.saturating_sub(entry.stat.modified_millis);
            if age > COLD_MS && entry.name.ends_with(".stamp") {
                if let Ok(path) = ConfigPath::new(&format!("{CACHE_FOLDER}/{}", entry.name)) {
                    if host.data_files().delete(&path).is_ok() {
                        stats.swept += 1;
                    }
                }
            } else if age <= HOT_MS {
                stats.hot += 1;
            } else {
                stats.cold += 1;
            }
            if stats.hot + stats.cold + stats.swept >= SWEEP_BATCH {
                return stats;
            }
        }
        after = last_name;
    }
    stats
}


// Real decoded-container disk cache. Uses only the mod-owned data directory,
// never exports model files or changes the original .ysm. A source path has
// one versioned packet; full source digest invalidates stale data even if
// size/mtime are unchanged. Digest also detects partial or corrupt writes.
const DECODED_FOLDER: &str = "decoded-cache-v1";
const DECODED_MAGIC: &[u8;8] = b"YSMDC001";
const MAX_CACHE_FILE: usize = 32 << 20;
const MAX_CACHE_POOL: u64 = 256 << 20;
const MAX_CACHE_ENTRIES: usize = 128;
const MAX_CACHE_FILES: usize = 4096;

pub struct DecodedCache;
impl DecodedCache {
    fn path(key: &str) -> ConfigPath {
        ConfigPath::new(&format!("{DECODED_FOLDER}/{}.bin", blake3::hash(key.as_bytes()).to_hex())).unwrap()
    }

    pub(crate) fn encode(source: &[u8;32], container: &crate::crypto::Container) -> Option<Vec<u8>> {
        if !(1..=4).contains(&container.version) || container.files.len() > MAX_CACHE_FILES { return None; }
        let mut len = 8usize + 32 + 4 + 4 + 32;
        for (name, bytes) in &container.files {
            if name.len() > 4096 { return None; }
            len = len.checked_add(8)?.checked_add(name.len())?.checked_add(bytes.len())?;
        }
        if len > MAX_CACHE_FILE { return None; }
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(DECODED_MAGIC);
        out.extend_from_slice(source);
        out.extend_from_slice(&container.version.to_le_bytes());
        out.extend_from_slice(&(container.files.len() as u32).to_le_bytes());
        for (name, bytes) in &container.files {
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(bytes);
        }
        let check = blake3::hash(&out);
        out.extend_from_slice(check.as_bytes());
        Some(out)
    }

    pub(crate) fn decode(source: &[u8;32], bytes: &[u8]) -> Option<crate::crypto::Container> {
        if !(80..=MAX_CACHE_FILE).contains(&bytes.len()) || bytes.get(..8)? != DECODED_MAGIC || bytes.get(8..40)? != source { return None; }
        let end = bytes.len().checked_sub(32)?;
        if blake3::hash(bytes.get(..end)?).as_bytes() != bytes.get(end..)? { return None; }
        let version = u32::from_le_bytes(bytes.get(40..44)?.try_into().ok()?);
        let count = u32::from_le_bytes(bytes.get(44..48)?.try_into().ok()?) as usize;
        if !(1..=4).contains(&version) || count > MAX_CACHE_FILES { return None; }
        let mut at = 48usize;
        let mut files = Vec::with_capacity(count);
        for _ in 0..count {
            let name_len = u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?) as usize;
            at = at.checked_add(4)?;
            let file_len = u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?) as usize;
            at = at.checked_add(4)?;
            if name_len > 4096 || at.checked_add(name_len)?.checked_add(file_len)? > end { return None; }
            let name = std::str::from_utf8(bytes.get(at..at+name_len)?).ok()?.to_owned();
            at += name_len;
            let file = bytes.get(at..at+file_len)?.to_vec();
            at += file_len;
            files.push((name,file));
        }
        if at != end { return None; }
        Some(crate::crypto::Container { version, files })
    }

    pub fn get(files: &dyn mod_api::ConfigFiles, key: &str, source: &[u8;32]) -> Option<crate::crypto::Container> {
        let path = Self::path(key);
        let stat = files.stat(&path).ok()??;
        if stat.kind != mod_api::ConfigEntryKind::File || stat.len > MAX_CACHE_FILE as u64 { return None; }
        let bytes = files.read(&path).ok()?;
        Self::decode(source, &bytes)
    }

    fn generated_name(name: &str) -> bool {
        name.strip_suffix(".bin").is_some_and(|s| s.len()==64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    pub fn put(files: &dyn mod_api::ConfigFiles, key: &str, packet: &[u8]) {
        if packet.len() > MAX_CACHE_FILE { return; }
        let path = Self::path(key);
        let folder = ConfigPath::new(DECODED_FOLDER).unwrap();
        let mut after = None::<String>;
        let mut entries = Vec::new();
        // Only prune the generated cache itself, not model packs or settings.
        loop {
            let Ok(page) = files.list(&folder, after.as_deref(), 128) else { break; };
            if page.is_empty() { break; }
            after = page.last().map(|e|e.name.clone());
            for entry in page {
                if entry.stat.kind == mod_api::ConfigEntryKind::File && Self::generated_name(&entry.name) {
                    let candidate = ConfigPath::new(&format!("{DECODED_FOLDER}/{}", entry.name)).unwrap();
                    if candidate != path { entries.push((entry.stat.modified_millis, entry.stat.len, candidate)); }
                }
            }
            if entries.len() > 1024 { return; }
        }
        entries.sort_by_key(|e|e.0);
        let mut total = entries.iter().fold(0u64, |n,e| n.saturating_add(e.1));
        let mut count = entries.len();
        for (_, len, old) in entries {
            if total.saturating_add(packet.len() as u64) <= MAX_CACHE_POOL && count < MAX_CACHE_ENTRIES { break; }
            if files.delete(&old).is_ok() { total = total.saturating_sub(len); count -= 1; }
        }
        if total.saturating_add(packet.len() as u64) > MAX_CACHE_POOL || count >= MAX_CACHE_ENTRIES { return; }
        if let Err(error) = files.write(&path, packet) {
            log::warn!("ysm decoded-cache write skipped: {error}");
        }
    }
}

#[test]
fn decoded_cache_matches_bytes_and_rejects_changes_corruption_and_truncation() {
    let source = *blake3::hash(b"encrypted sample").as_bytes();
    let container = crate::crypto::Container { version:3, files:vec![("decompressed".into(), vec![0,255,1,4,0,9])] };
    let packet = DecodedCache::encode(&source,&container).unwrap();
    let decoded = DecodedCache::decode(&source,&packet).unwrap();
    assert_eq!(decoded.version,3);
    assert_eq!(decoded.files,container.files);
    assert!(DecodedCache::decode(blake3::hash(b"changed sample").as_bytes(),&packet).is_none());
    let mut damaged = packet.clone(); damaged[57] ^= 1;
    assert!(DecodedCache::decode(&source,&damaged).is_none());
    assert!((0..packet.len()).all(|i|DecodedCache::decode(&source,&packet[..i]).is_none()));
    assert_ne!(DecodedCache::path("local/a:b.ysm"),DecodedCache::path("local/a_b.ysm"));
}
