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
