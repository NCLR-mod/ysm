//! The client-side `/ysm` command family (NeoForge's `RegisterClientCommandsEvent`
//! / `ClientChatEvent` equivalents), plus per-UUID model preferences.

use mod_api::{ClientHost, Command, RegisterClientCommandsEvent, Text};
use serde_json::json;

use crate::events;
use crate::model::ModelEntry;
use crate::render::{self, PoseInput};
/// The subset of the mod's state the command handler needs.
pub trait CommandState {
    fn models(&self) -> &[ModelEntry];
    fn selected(&self) -> Option<&str>;
    fn texture_index(&self) -> usize;
    fn select_model(&mut self, model: &str, texture: usize);
    fn mark_reload(&mut self);
    fn reset_physics(&mut self);
    fn debug(&self) -> bool;
    fn set_debug(&mut self, value: bool);
    fn physics_frames(&self) -> &[String];
}

pub fn register(event: &mut RegisterClientCommandsEvent<'_>) {
    for usage in [
        "ysm <mode:word>",
        "ysm export <model:word>",
        "ysm select <model:word>",
        "ysm molang <expr:text>",
        "ysm physics",
    ] {
        event.commands.push(Command::new(usage));
    }
}

fn say(host: &mut dyn ClientHost, line: impl AsRef<str>) {
    let _ = host.chat_line(Text::literal(format!("[YSM] {}", line.as_ref())));
}

/// Runs a slash command typed by the local player. Returns true when handled.
pub fn run(host: &mut dyn ClientHost, state: &mut dyn CommandState, line: &str) -> bool {
    let line = line.trim().trim_start_matches('/');
    let mut parts = line.splitn(3, ' ');
    let Some(root) = parts.next() else { return false };
    if !root.eq_ignore_ascii_case("ysm") {
        return false;
    }
    let mode = parts.next().unwrap_or("info").to_ascii_lowercase();
    let arg = parts.next().unwrap_or("").trim();
    match mode.as_str() {
        "physics" => {
            let frames = state.physics_frames();
            if frames.is_empty() {
                say(host, "no physics frames; enable 'Physics record' in the model menu (S tab)");
                return true;
            }
            if let Ok(path) = mod_api::ConfigPath::new("physics/latest.jsonl") {
                let content = frames.join("\n") + "\n";
                if host.data_files().write(&path, content.as_bytes()).is_ok() {
                    say(host, format!("exported {} physics frames -> physics/latest.jsonl", frames.len()));
                } else {
                    say(host, "cannot write physics/latest.jsonl");
                }
            }
            return true;
        }
        "export" => {
            if arg.is_empty() {
                say(host, "usage: /ysm export <model>");
                return true;
            }
            let Some(entry) = state.models().iter().find(|m| m.id == arg || m.display == arg) else {
                say(host, format!("unknown model: {arg}"));
                return true;
            };
            let path = match mod_api::ConfigPath::new(&format!("export/{}.json", crate::sources::safe_file_name(&entry.id))) {
                Ok(p) => p,
                Err(_) => return true,
            };
            let info = json!({
                "id": entry.id,
                "display": entry.display,
                "bones": entry.geo.bones.len(),
                "animations": entry.anims.animations.len(),
                "textures": entry.textures.len(),
                "controllers": entry.controllers.controllers.len(),
                "physics": !entry.physics.is_empty(),
            });
            let _ = host.data_files().write(&path, info.to_string().as_bytes());
            say(host, format!("exported {} -> export/", entry.id));
        }
        "export-all" => {
            let mut count = 0;
            for entry in state.models() {
                let Ok(path) = mod_api::ConfigPath::new(&format!(
                    "export/{}.json",
                    crate::sources::safe_file_name(&entry.id)
                )) else { continue };
                let info = json!({
                    "id": entry.id,
                    "display": entry.display,
                    "bones": entry.geo.bones.len(),
                    "animations": entry.anims.animations.len(),
                    "textures": entry.textures.len(),
                    "controllers": entry.controllers.controllers.len(),
                    "physics": !entry.physics.is_empty(),
                });
                if host.data_files().write(&path, info.to_string().as_bytes()).is_ok() {
                    count += 1;
                }
            }
            say(host, format!("exported {count} model summaries"));
        }
        "select" => {
            if !state.models().iter().any(|m| m.id == arg) {
                say(host, format!("unknown model: {arg}"));
                return true;
            }
            let tex = state.texture_index();
            select(host, state, arg, tex);
        }
        "info" => {
            let Some(entry) = state.models().iter().find(|m| Some(m.id.as_str()) == state.selected()) else {
                say(host, "no model selected");
                return true;
            };
            say(host, format!(
                "{} | {} bones, {} animations, {} textures, {} controllers, physics={}",
                entry.display,
                entry.geo.bones.len(),
                entry.anims.animations.len(),
                entry.textures.len(),
                entry.controllers.controllers.len(),
                !entry.physics.is_empty()
            ));
        }
        "reload" => {
            state.mark_reload();
            say(host, "rescanning model directories");
        }
        "physics" => {
            if arg == "reset" {
                state.reset_physics();
                say(host, "physics reset");
            } else {
                say(host, "physics: use /ysm physics reset");
            }
        }
        "molang" => {
            if arg.is_empty() {
                say(host, "usage: /ysm molang <expr>");
                return true;
            }
            let pose = PoseInput {
                age: 0.0, head_yaw: 0.0, pitch: 0.0, body_yaw: 0.0, walk_speed: 0.0,
                walk_position: 0.0, hurt_time: 0, death_time: 0, on_ground: true,
            };
            say(host, format!("{arg} = {}", f64::from(render::eval_condition(arg, &pose, 0.0))));
        }
        "debug" => {
            let debug = state.debug();
            state.set_debug(!debug);
            say(host, format!("debug = {}", !debug));
        }
        _ => say(host, "commands: export, export-all, select, info, reload, physics, molang, debug"),
    }
    true
}

pub fn select(host: &mut dyn ClientHost, state: &mut dyn CommandState, model: &str, texture: usize) {
    state.select_model(model, texture);
    events::emit(
        host,
        events::MODEL_CHANGED,
        &json!({"model": model, "texture": texture}).to_string(),
    );
}
