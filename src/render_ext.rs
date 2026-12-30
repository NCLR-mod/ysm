//! Extra client render stages: the animated top-left `Background` model,
//! first-person arms/body, worn equipment layers and entity outlines.
//!
//! The `Background` and arm stages follow YesSteveModel's own Forge handlers
//! (`RenderFirstPlayerBackground` and `ReplacePlayerHandRenderEvent`): YSM's
//! special `Background`, `LeftArm` and `RightArm` bones are found anywhere in
//! the hierarchy (their descendants inherit the same render mask) and drawn in
//! the first-person hand view space with the same bob/view transforms, driven
//! by the model's animation controllers so they move with the player.

use mod_api::{
    ClientHost, EntityOutlineEvent, EquipmentRenderPart, EquipmentRenderSlot, Hand,
    RenderArmEvent, RenderFirstPersonBodyEvent, RenderHandEvent, RenderWornEquipmentEvent,
};

use crate::model::ModelEntry;
use crate::molang;
use crate::physics::PhysicsBank;
use crate::render::{self, PoseInput};

/// The active model entry, borrowing only `models` and `active` so callers can
/// also borrow `state.anims` mutably for overlay animations.
fn active<'a>(models: &'a [ModelEntry], active: &Option<crate::ActiveTextures>) -> Option<&'a ModelEntry> {
    let id = active.as_ref()?.model.as_str();
    models.iter().find(|m| m.id == id)
}

/// The local player's pose for overlay animation selection. `PlayerRef` is only
/// a handle, so the pose comes from the world render's latest diagnostics when
/// available and otherwise falls back to a clock-driven idle.
pub fn player_pose(host: &dyn ClientHost, state: &crate::State) -> PoseInput {
    let mut pose = if let Some(pose) = state.preview_pose.as_ref() {
        pose.clone()
    } else {
        let (age, walk_speed, on_ground) = state
            .pose_debug
            .as_ref()
            .map_or((host.millis() as f64 / 50.0, 0.0, true), |&(age, speed, ground, ..)| {
                (age, speed, ground)
            });
        PoseInput {
            age,
            walk_speed,
            walk_position: (age * f64::from(walk_speed)) as f32,
            on_ground,
            ..PoseInput::default()
        }
    };
    pose.extra_vars = crate::extra_vars_for_state(state);
    pose
}

/// Picks the animation layers for an overlay using the same controller,
/// parallel-layer and interpolation logic as the world player render.
fn choose_animation<'a>(
    entry: &'a ModelEntry,
    memory: &mut render::AnimMemory,
    pose: &PoseInput,
    now: f64,
    override_name: Option<&str>,
) -> Vec<render::ActiveLayer<'a>> {
    if let Some(name) = override_name {
        if let Some(layers) = render::choose_override(&entry.anims, memory, pose, name) {
            return layers;
        }
    }
    let values = render::base_vars(pose, pose.age - memory.start);
    let mut vars = molang::Vars::new(&values);
    render::apply_extra_vars(&mut vars, pose);
    render::choose(&entry.anims, &entry.controllers, memory, pose, &mut vars, now)
}

/// The animated top-left model (`RenderFirstPlayerBackground`).
///
/// Only YSM models that actually carry a bone named `Background` draw that
/// subtree in the hand view space at `(0, -1.5, 0)`, following view bob. Like
/// the original handler (`hasCustomLimbs`), models without one draw nothing
/// here; falling back to the whole model made every frame render the entire
/// character a second time and was a major source of lag.
/// Drawn once per frame, on the main hand only.
pub fn background(
    host: &dyn ClientHost,
    event: &mut RenderHandEvent<'_, '_>,
    state: &mut crate::State,
) {
    if !crate::enabled(state, host)
        || !crate::pref_bool(state, host, "hud", true)
        || event.render.hand != Hand::Main
    {
        return;
    }
    let Some(entry) = active(&state.models, &state.active) else { return };
    let Some(active) = state.active.as_ref() else { return };
    // YSMClientMapper marks the exact bone `Background` and recursively gives
    // its descendants partMask 3; nested bones below the single model root
    // must be found too.
    let mut bg = render::find_bones(&entry.geo, &["background"]);
    if bg.is_empty() {
        return;
    }
    let hidden = crate::hidden_part_roots(state, entry);
    if !hidden.is_empty() {
        let blocked = render::subtree_mask(&entry.geo, &hidden);
        bg.retain(|&index| !blocked.get(index).copied().unwrap_or(false));
        if bg.is_empty() {
            return;
        }
    }
    let pose = player_pose(host, state);
    let now = host.millis() as f64;
    let memory = state.anims.entry(0).or_default();
    let animation = choose_animation(entry, memory, &pose, now, state.anim_override.as_deref());
    let mut physics = PhysicsBank::default();

    let draw = &mut *event.draw;
    draw.push();
    // YSM's bobView: the model's Background bone already carries the
    // top-left offset; -1.5 blocks lowers it into the corner, and a small
    // walk bob keeps it alive while moving.
    let speed = (event.render.velocity[0].powi(2) + event.render.velocity[2].powi(2)).sqrt();
    let phase = host.millis() as f32 * 0.014;
    let bob = (speed * 0.04).min(0.06) as f32;
    draw.translate([-phase.sin() * bob * 0.5, phase.cos().abs() * bob, 0.0]);
    draw.translate([0.0, -1.5, 0.0]);
    render::draw_bones(
        &entry.geo,
        &animation,
        &pose,
        &active.sprite,
        active.mirror.as_deref(),
        &mut physics,
        draw,
        Some(&bg),
    );
    draw.pop();
}

/// First-person arm: draw only the model's `LeftArm` / `RightArm` subtree
/// (they are nested under `Arm`, not top-level roots) using YesSteveModel's
/// transforms, and cancel vanilla's arm. If a model has no custom arm bone,
/// leave the vanilla arm untouched instead of falling back to the whole model.
pub fn arm(
    host: &dyn ClientHost,
    event: &mut RenderArmEvent<'_>,
    state: &mut crate::State,
) {
    if !crate::enabled(state, host) || !crate::pref_bool(state, host, "arms", true) {
        return;
    }
    let Some(entry) = active(&state.models, &state.active) else { return };
    let Some(active) = state.active.as_ref() else { return };
    let names: &[&str] = if event.left {
        &["leftarm", "left_arm", "armleft"]
    } else {
        &["rightarm", "right_arm", "armright"]
    };
    let mut roots = render::find_bones(&entry.geo, names);
    if roots.is_empty() {
        roots = render::find_bones(&entry.geo, &["arm"]);
    }
    if roots.is_empty() {
        return;
    }
    let pose = player_pose(host, state);
    let now = host.millis() as f64;
    let memory = state.anims.entry(1).or_default();
    let animation = choose_animation(entry, memory, &pose, now, state.anim_override.as_deref());
    let mut physics = PhysicsBank::default();

    let draw = &mut *event.draw;
    draw.push();
    // ReplacePlayerHandRenderEvent: translate(±0.25, 1.8, 0), scale(-1,-1,1).
    draw.translate([if event.left { 0.25 } else { -0.25 }, 1.8, 0.0]);
    draw.scale([-1.0, -1.0, 1.0]);
    render::draw_bones(
        &entry.geo,
        &animation,
        &pose,
        &active.sprite,
        active.mirror.as_deref(),
        &mut physics,
        draw,
        Some(&roots),
    );
    draw.pop();
    event.cancelled = true;
}

/// Hide vanilla armour / elytra layers that would cover the custom model.
pub fn worn_equipment(host: &dyn ClientHost, event: &mut RenderWornEquipmentEvent<'_>, state: &crate::State) {
    if !crate::enabled(state, host) || active(&state.models, &state.active).is_none() {
        return;
    }
    for slot in [
        EquipmentRenderSlot::Head,
        EquipmentRenderSlot::Chest,
        EquipmentRenderSlot::Legs,
        EquipmentRenderSlot::Feet,
        EquipmentRenderSlot::Elytra,
    ] {
        event.equipment.hide(slot, EquipmentRenderPart::Base);
    }
}

/// First-person body: opt into the custom model's body when looking down.
/// Off by default like standard YSM (which hides the world model in first
/// person unless a first-person-body mod is in use).
pub fn first_person_body(
    host: &dyn ClientHost,
    event: &mut RenderFirstPersonBodyEvent<'_>,
    state: &crate::State,
) {
    if crate::enabled(state, host)
        && crate::pref_bool(state, host, "body", false)
        && active(&state.models, &state.active).is_some()
    {
        event.body.show = true;
    }
}

/// Outline colour for custom-model players (subtle cyan, like YSM's selection glow).
pub fn outline(host: &dyn ClientHost, event: &mut EntityOutlineEvent<'_>, state: &crate::State) {
    if !crate::enabled(state, host)
        || event.kind != "minecraft:player"
        || active(&state.models, &state.active).is_none()
    {
        return;
    }
    if event.outline.is_none() {
        *event.outline = Some(0xFF_66DDFF);
    }
}
