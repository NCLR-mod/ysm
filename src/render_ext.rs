//! Extra client render stages: first-person arms/body, worn equipment layers
//! and entity outlines, so a custom YSM model is not covered by vanilla layers.

use mod_api::{
    ClientHost, EntityOutlineEvent, EquipmentRenderPart, EquipmentRenderSlot,
    RenderArmEvent, RenderFirstPersonBodyEvent, RenderWornEquipmentEvent,
};

use crate::model::ModelEntry;
use crate::physics::PhysicsBank;
use crate::render::{self, PoseInput};

fn active(state: &crate::State) -> Option<&ModelEntry> {
    let id = state.selected.as_deref()?;
    let entry = state.models.iter().find(|m| m.id == id)?;
    if state.active.as_ref().is_some_and(|a| a.model == id) {
        Some(entry)
    } else {
        None
    }
}

/// First-person arm: draw the model's arm geometry (or the main model scaled
/// to arm size) and cancel vanilla's arm.
pub fn arm(host: &dyn ClientHost, event: &mut RenderArmEvent<'_>, state: &crate::State) {
    if !crate::enabled(host) {
        return;
    }
    let Some(entry) = active(state) else { return };
    let Some(active) = state.active.as_ref() else { return };
    // `arm` bones, when present, live in the same model; otherwise draw the whole
    // model at a reduced scale so the first-person hand matches the body skin.
    let has_arm = entry.geo.bones.iter().any(|b| {
        let n = b.name.to_ascii_lowercase();
        n.contains("arm") || n.contains("hand")
    });
    if !has_arm {
        return;
    }
    let pose = PoseInput {
        age: 0.0,
        head_yaw: 0.0,
        pitch: 0.0,
        body_yaw: 0.0,
        walk_speed: 0.0,
        walk_position: 0.0,
        hurt_time: 0,
        death_time: 0,
        on_ground: true,
    };
    let mut physics = PhysicsBank::default();
    render::draw(
        &entry.geo,
        None,
        &pose,
        &active.sprite,
        active.mirror.as_deref(),
        &mut physics,
        event.draw,
    );
    event.cancelled = true;
}

/// Hide vanilla armour / elytra layers that would cover the custom model.
pub fn worn_equipment(_host: &dyn ClientHost, event: &mut RenderWornEquipmentEvent<'_>, state: &crate::State) {
    if active(state).is_none() {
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
pub fn first_person_body(
    host: &dyn ClientHost,
    event: &mut RenderFirstPersonBodyEvent<'_>,
    state: &crate::State,
) {
    if crate::enabled(host) && active(state).is_some() {
        event.body.show = true;
    }
}

/// Outline colour for custom-model players (subtle cyan, like YSM's selection glow).
pub fn outline(_host: &dyn ClientHost, event: &mut EntityOutlineEvent<'_>, state: &crate::State) {
    if event.kind != "minecraft:player" || active(state).is_none() {
        return;
    }
    if event.outline.is_none() {
        *event.outline = Some(0xFF_66DDFF);
    }
}
