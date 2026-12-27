//! Cross-mod event bus for model ports, built on the append-only `mod_event`
//! hook and `ClientHost::emit_mod_event` call. Other mods can request a model
//! change, listen for cues and model switches, or cancel an overlay.

use mod_api::ClientHost;
use std::sync::{Mutex, OnceLock};

/// Payload: `{"model":"<id>","texture":<index>}`.
pub const SELECTION_REQUEST: &str = "ysm:selection_request";
/// Payload: `{"model":"<id>","texture":<index>}`.
pub const MODEL_CHANGED: &str = "ysm:model_changed";
/// Payload: `{"kind":"sound"|"particle","effect":"<name>","model":"<id>"}`.
pub const CUE: &str = "ysm:cue";
/// Payload: `{"effect":"<name>"}`; asks YSM to play an animation sound cue.
pub const PLAY_SOUND: &str = "ysm:play_sound";
/// Payload: `{"animation":"<name>"}` (`null` to return to controller).
pub const SET_ANIMATION: &str = "ysm:set_animation";
/// Response: `{"model":<id|null>,"animation":<name|null>,"cache":{"hot":n,"cold":n,"swept":n}}`.
pub const STATUS: &str = "ysm:status";
/// Payload: `{"model":"<id>","status":"Unsigned|Untrusted|Verified|Malformed"}`.
pub const SIGNATURE: &str = "ysm:signature";

static REQUESTS: OnceLock<Mutex<Vec<(String, usize)>>> = OnceLock::new();

fn requests() -> &'static Mutex<Vec<(String, usize)>> {
    REQUESTS.get_or_init(Default::default)
}

pub fn emit(host: &dyn ClientHost, name: &str, payload: &str) {
    let _ = host.emit_mod_event(name, payload);
}

pub fn take_selection_request() -> Option<(String, usize)> {
    let mut list = requests().lock().unwrap_or_else(|e| e.into_inner());
    if list.is_empty() {
        None
    } else {
        Some(list.remove(0))
    }
}

/// Handles incoming `mod_event` calls from other mods. Sets `response` to a
/// small JSON object that the host merges with other listeners' answers.
pub fn on_event(host: &dyn ClientHost, name: &str, payload: &str, response: &mut String) {
    if name == SELECTION_REQUEST {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(payload)
            && let Some(model) = value.get("model").and_then(serde_json::Value::as_str)
        {
            let texture = value
                .get("texture")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as usize;
            requests()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((model.to_owned(), texture));
            *response = "{\"cancel\":false}".into();
        } else {
            *response = "{\"cancel\":true}".into();
        }
        return;
    }
    if name == CUE {
        // Re-emitting a cue from inside a mod_event listener would recurse;
        // the host suppresses nested dispatch, so just acknowledge it.
        let _ = host;
        *response = "{\"cancel\":false}".into();
    }
}
