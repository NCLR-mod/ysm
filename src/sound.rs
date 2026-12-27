//! Animation sound cues mapped onto the engine's registered sound events.
//!
//! Horizon's wasm client cannot upload a model's own Opus/PCM audio, so cue
//! names are mapped to the closest vanilla sound event and played through
//! `ClientHost::play_local_sound`. The original cue is still emitted on
//! `ysm:cue` so another mod with a custom sound pack can play the exact audio.

use mod_api::{ClientHost, SoundPlay};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

static LAST_PLAYED: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();

fn last_played() -> &'static Mutex<HashMap<String, u64>> {
    LAST_PLAYED.get_or_init(Default::default)
}

/// Maps a model's animation sound-effect name to a registered sound event.
/// Matches explicit `ysm:<name>` / `<namespace>:<name>` cues first, then
/// common YSM effect keywords.
pub fn resolve(effect: &str) -> Option<&'static str> {
    let raw = effect.trim().trim_matches('/');
    let stem = raw
        .rsplit('/')
        .next()
        .unwrap_or(raw)
        .trim_end_matches(".ogg")
        .trim_end_matches(".wav")
        .to_ascii_lowercase();
    let name = stem.rsplit(':').next().unwrap_or(&stem);
    if name.starts_with("ysm.") || name.starts_with("ysm_") {
        let inner = &name[4..];
        if inner.contains("foot") || inner.contains("step") {
            return Some("minecraft:entity.player.footstep");
        }
        if inner.contains("cloth") || inner.contains("rustle") {
            return Some("minecraft:block.wool.step");
        }
        if inner.contains("metal") || inner.contains("clang") {
            return Some("minecraft:block.anvil.step");
        }
    }
    if name.contains("foot") || name.contains("step") || name.contains("walk") {
        Some("minecraft:entity.player.footstep")
    } else if name.contains("swing") || name.contains("attack") || name.contains("sweep") {
        Some("minecraft:entity.player.attack.sweep")
    } else if name.contains("hurt") || name.contains("damage") {
        Some("minecraft:entity.player.hurt")
    } else if name.contains("death") || name.contains("die") {
        Some("minecraft:entity.player.death")
    } else if name.contains("burp") || name.contains("eat") {
        Some("minecraft:entity.player.burp")
    } else if name.contains("splash") || name.contains("water") {
        Some("minecraft:entity.player.splash")
    } else if name.contains("cloth") || name.contains("rustle") || name.contains("wing") {
        Some("minecraft:block.wool.step")
    } else if name.contains("metal") || name.contains("clang") || name.contains("armor") {
        Some("minecraft:block.anvil.step")
    } else if name.contains("level") || name.contains("xp") {
        Some("minecraft:entity.player.levelup")
    } else {
        None
    }
}

/// Plays the mapped sound at the listener, throttled to at most once per
/// 120 ms per event id. Returns true when the engine accepted the play.
pub fn play(host: &dyn ClientHost, effect: &str, now: u64) -> bool {
    if !host.setting_bool("sound").unwrap_or(true) {
        return false;
    }
    let Some(id) = resolve(effect) else {
        return false;
    };
    {
        let mut last = last_played().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = last.get(id)
            && now.saturating_sub(*at) < 120
        {
            return false;
        }
        last.insert(id.to_owned(), now);
        // Keep the table bounded.
        if last.len() > 64 {
            let cutoff = now.saturating_sub(60_000);
            last.retain(|_, at| *at >= cutoff);
        }
    }
    let mut sound = SoundPlay::ui(id);
    sound.volume = 0.55;
    host.play_local_sound(&sound, 0).is_some()
}
