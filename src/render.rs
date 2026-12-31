//! Drawing a YSM model in a `render_player_pre` frame: bone hierarchy, cube faces,
//! animation controllers, parallel animation layers, spring physics and animation
//! cue sampling.

use crate::anim::{AnimFile, Animation};
use crate::controller::{self, ControllerFile};
use crate::geo::{Bone, Model};
use crate::math::Affine;
use crate::molang::{self, Vars};
use crate::physics::PhysicsBank;
use mod_api::BlockEntityDrawContext;
use std::collections::HashMap;

/// What the frame tells about the player (from `MobRender` and the client's
/// entity queries).
#[derive(Clone, Debug)]
pub struct PoseInput {
    pub age: f64,
    pub head_yaw: f32,
    pub pitch: f32,
    pub body_yaw: f32,
    pub walk_speed: f32,
    pub walk_position: f32,
    pub hurt_time: i32,
    pub death_time: i32,
    pub on_ground: bool,
    /// `Entity.getPose()` name (`standing`, `crouching`, `swimming`, `fall_flying`, ...).
    pub pose: &'static str,
    pub sprinting: bool,
    pub crouching: bool,
    pub in_water: bool,
    pub gliding: bool,
    pub sleeping: bool,
    pub sitting: bool,
    pub climbing: bool,
    pub jumping: bool,
    pub riding: bool,
    pub riding_boat: bool,
    pub riding_pig: bool,
    pub health: f32,
    pub has_helmet: bool,
    pub has_chest_plate: bool,
    pub has_leggings: bool,
    pub has_boots: bool,
    pub using_item: bool,
    pub using_offhand: bool,
    /// YSM main-hand hold category (`empty`, `sword`, `axe`, `bow`, ...), used to
    /// pick the model's `hold_mainhand:<kind>` arm animation and `v.hold_sword`.
    pub hold_kind: String,
    /// Off-hand hold category, for `hold_offhand:<kind>`.
    pub offhand_kind: String,
    /// Short swing flag (main-hand sword) driving `v.swing_sword` and `swing:sword`.
    pub swing_sword: bool,
    /// Custom Molang variables driven by the roulette's configuration forms.
    pub extra_vars: Vec<(String, f64)>,
}

impl Default for PoseInput {
    fn default() -> Self {
        Self {
            age: 0.0,
            head_yaw: 0.0,
            pitch: 0.0,
            body_yaw: 0.0,
            walk_speed: 0.0,
            walk_position: 0.0,
            hurt_time: 0,
            death_time: 0,
            on_ground: true,
            pose: "standing",
            sprinting: false,
            crouching: false,
            in_water: false,
            gliding: false,
            sleeping: false,
            sitting: false,
            climbing: false,
            jumping: false,
            riding: false,
            riding_boat: false,
            riding_pig: false,
            health: 20.0,
            has_helmet: false,
            has_chest_plate: false,
            has_leggings: false,
            has_boots: false,
            using_item: false,
            using_offhand: false,
            hold_kind: String::new(),
            offhand_kind: String::new(),
            swing_sword: false,
            extra_vars: Vec::new(),
        }
    }
}

/// Applies the model configuration form values to a Molang variable table.
pub fn apply_extra_vars(vars: &mut Vars<'_>, pose: &PoseInput) {
    for (name, value) in &pose.extra_vars {
        if name.is_empty() {
            continue;
        }
        vars.set(name, *value);
    }
}

/// One player's running animation, controller state and physics springs.
#[derive(Default)]
pub struct AnimMemory {
    /// Main state animation name (also shown in the debug overlay).
    pub name: String,
    /// Start age of the main state animation.
    pub start: f64,
    /// Start age per active animation layer (parallel layers keep their own clock).
    pub layers: Vec<(String, f64)>,
    /// Last extra animation played via the roulette/action picker and when it
    /// started, kept separate from the base animation's `name`/`start` so the
    /// base idle/controller layers keep running underneath it.
    pub override_name: String,
    pub override_start: f64,
    /// Running state machines for every controller in the model.
    pub controllers: Vec<controller::Runtime>,
    pub physics: PhysicsBank,
    pub last_tick: f64,
    /// Last world render used to evict state for players who are no longer visible.
    pub last_used_millis: u64,
    /// Last emitted local cue tick for each currently playing animation.
    cue_ticks: HashMap<String, f64>,
    /// Rising-edge latch for `v.swing_sword` (one attack = one controller trigger).
    pub swing_active: bool,
}

/// One animation playing in this frame at its own local tick.
#[derive(Clone, Copy)]
pub struct ActiveLayer<'a> {
    pub animation: &'a Animation,
    pub tick: f64,
}

/// `(kind, effect)` where kind is `sound` or `particle`.
pub type Cue = (String, String);

/// The Molang query variables every frame exposes to controllers and channels.
pub fn base_vars(pose: &PoseInput, tick: f64) -> Vec<(&'static str, f64)> {
    let clamped_yaw = -pose.head_yaw.clamp(-85.0, 85.0);
    let moving = pose.walk_speed > 0.05;
    let pose_lower = pose.pose;
    let in_water = pose.in_water || pose_lower.eq_ignore_ascii_case("swimming");
    let gliding = pose.gliding || pose_lower.eq_ignore_ascii_case("fall_flying");
    let sleeping = pose.sleeping || pose_lower.eq_ignore_ascii_case("sleeping");
    let dead = pose.death_time > 0 || pose_lower.eq_ignore_ascii_case("dying");
    let swimming = pose_lower.eq_ignore_ascii_case("swimming") || pose.in_water;
    let crouching = pose.crouching || pose_lower.eq_ignore_ascii_case("crouching");
    let using = pose.using_item;
    // Vanilla armour layers are hidden while a custom model is active, so the
    // model's own outfit must stay complete: feeding real armour flags makes
    // models like 金色之暗 hide their clothes pieces and leave a bare body.
    let armor = 0.0;
    let flag = |value: bool| if value { 1.0 } else { 0.0 };
    vec![
        ("query.anim_time", tick / 20.0),
        ("query.state_time", tick / 20.0),
        ("query.life_time", pose.age / 20.0),
        ("query.modified_distance_moved", f64::from(pose.walk_position)),
        ("query.walk_distance", f64::from(pose.walk_position)),
        ("query.ground_speed", f64::from(pose.walk_speed)),
        ("query.modified_move_speed", f64::from(pose.walk_speed)),
        ("query.is_on_ground", flag(pose.on_ground)),
        ("query.is_moving", flag(moving)),
        ("query.is_sneaking", flag(crouching)),
        ("query.is_crouching", flag(crouching)),
        ("query.is_sprinting", flag(pose.sprinting)),
        ("query.is_swimming", flag(swimming)),
        ("query.is_in_water", flag(in_water)),
        ("query.is_gliding", flag(gliding)),
        ("query.is_sleeping", flag(sleeping)),
        ("query.is_sitting", flag(pose.sitting)),
        ("query.is_riding", flag(pose.riding)),
        ("query.is_climbing", flag(pose.climbing)),
        ("query.is_using_item", flag(using)),
        ("query.is_alive", flag(!dead)),
        ("query.health", f64::from(pose.health)),
        ("query.max_health", 20.0),
        ("query.hurt_time", f64::from(pose.hurt_time)),
        ("query.head_x_rotation", f64::from(clamped_yaw)),
        ("query.head_y_rotation", f64::from(-pose.pitch)),
        ("query.body_y_rotation", f64::from(pose.body_yaw)),
        ("ysm.head_yaw", f64::from(clamped_yaw)),
        ("ysm.head_pitch", f64::from(-pose.pitch)),
        ("ysm.hurt_time", f64::from(pose.hurt_time)),
        ("ysm.has_helmet", 0.0),
        ("ysm.has_chest_plate", 0.0),
        ("ysm.has_leggings", 0.0),
        ("ysm.has_boots", 0.0),
        ("ysm.armor_value", armor * 2.0),
        ("ysm.is_sneaking", flag(crouching)),
        ("ysm.is_sprinting", flag(pose.sprinting)),
        ("ysm.is_swimming", flag(swimming)),
        ("ysm.is_in_water", flag(in_water)),
        ("ysm.is_gliding", flag(gliding)),
        ("ysm.is_sleeping", flag(sleeping)),
        ("ysm.is_sitting", flag(pose.sitting)),
        ("ysm.is_riding", flag(pose.riding)),
        ("ysm.is_climbing", flag(pose.climbing)),
        ("ysm.is_on_ground", flag(pose.on_ground)),
        ("ysm.is_moving", flag(moving)),
        ("ysm.is_alive", flag(!dead)),
        ("ctrl.death", flag(dead)),
        ("ctrl.sleep", flag(sleeping)),
        ("ctrl.swim", flag(swimming)),
        ("ctrl.elytra_fly", flag(gliding)),
        ("ctrl.riptide", flag(pose_lower.eq_ignore_ascii_case("spin_attack"))),
        ("ctrl.attacked", flag(pose.hurt_time > 0 && !dead)),
        ("ctrl.jump", flag(!pose.on_ground || pose.jumping)),
        ("ctrl.sneak", flag(crouching && moving)),
        ("ctrl.sneaking", flag(crouching && !moving)),
        ("ctrl.walk", flag(moving && !crouching && !pose.sprinting && !dead && !in_water)),
        ("ctrl.run", flag(pose.sprinting && moving && !crouching && !dead && !in_water)),
        ("ctrl.idle", flag(!moving && !dead && pose.on_ground)),
        ("ctrl.climb", flag(pose.climbing && moving)),
        ("ctrl.climbing", flag(pose.climbing && !moving)),
        ("ctrl.sit", flag(pose.sitting)),
        ("ctrl.ride", flag(pose.riding)),
        ("ctrl.use", flag(using)),
        ("variable.yifu", 0.0),
        ("variable.neiku", 0.0),
        // YSM's built-in MainHandHold/Swing predicates expose these to model
        // controllers through `arm.animation.json` timelines; feed them straight
        // from the player's actual hand so weapon controllers (千咲's
        // player.parallel_7 etc.) work even without running every arm pose.
        ("variable.hold_sword", flag(pose.hold_kind == "sword")),
        // Set as a one-tick rising edge in `choose` so a controller's on_exit
        // can clear it (otherwise every frame would re-trigger the combo).
        ("variable.swing_sword", 0.0),
    ]
}

fn is_parallel_name(name: &str, pre: bool) -> Option<u32> {
    let trimmed = name.trim();
    // Animation keys are normally already lowercase; only allocate when an
    // uppercase variant actually shows up.
    let lower;
    let lower = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        lower = trimmed.to_ascii_lowercase();
        lower.as_str()
    } else {
        trimmed
    };
    let rest = if pre {
        if let Some(rest) = lower.strip_prefix("pre_parallel") {
            rest
        } else if let Some(rest) = lower.strip_prefix("preparallel") {
            rest
        } else {
            return None;
        }
    } else if let Some(rest) = lower.strip_prefix("parallel") {
        rest
    } else {
        return None;
    };
    let rest = rest.trim_start_matches(|c: char| !c.is_ascii_digit());
    if rest.is_empty() {
        Some(0)
    } else {
        rest.parse::<u32>().ok()
    }
}

/// Parallel layers in ascending priority order (`pre_parallel0..7`, `parallel0..7`;
/// also accepts `pre_parallel_0`, `parallel_3`, etc.).
fn parallel_layers<'a>(anims: &'a AnimFile, pre: bool) -> Vec<&'a Animation> {
    let mut found: Vec<(u32, &str, &'a Animation)> = anims
        .animations
        .iter()
        .filter_map(|(name, animation)| {
            let index = is_parallel_name(name, pre)?;
            (!animation.bones.is_empty() || !animation.timeline.is_empty())
                .then_some((index, name.as_str(), animation))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    found.into_iter().map(|(_, _, animation)| animation).collect()
}

fn anim_lookup<'a>(anims: &'a AnimFile, name: &str) -> Option<&'a Animation> {
    anims.get(name).or_else(|| {
        anims
            .animations
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, animation)| animation)
    })
}

fn pick_first<'a>(anims: &'a AnimFile, names: &[&str]) -> Option<&'a Animation> {
    names.iter().find_map(|name| anim_lookup(anims, name))
}

fn tick_for(animation: &Animation, elapsed: f64) -> f64 {
    let mut tick = elapsed.max(0.0);
    if animation.looping && animation.length > 0.0 {
        tick %= animation.length;
    } else if animation.length > 0.0 && tick > animation.length {
        tick = animation.length;
    }
    tick
}

fn state_animation<'a>(anims: &'a AnimFile, pose: &PoseInput) -> Option<&'a Animation> {
    let moving = pose.walk_speed > 0.05;
    let pose_name = pose.pose;
    let dead = pose.death_time > 0 || pose_name.eq_ignore_ascii_case("dying");
    let sleeping = pose.sleeping || pose_name.eq_ignore_ascii_case("sleeping");
    let gliding = pose.gliding || pose_name.eq_ignore_ascii_case("fall_flying");
    let riptide = pose_name.eq_ignore_ascii_case("spin_attack");
    let swimming = pose.in_water || pose_name.eq_ignore_ascii_case("swimming");
    let crouching = pose.crouching || pose_name.eq_ignore_ascii_case("crouching");
    let climbing = pose.climbing;

    if dead {
        return pick_first(anims, &["death"]);
    }
    if sleeping {
        return pick_first(anims, &["sleep"]);
    }
    if gliding {
        return pick_first(anims, &["elytra_fly"]);
    }
    if riptide {
        return pick_first(anims, &["riptide"]);
    }
    if climbing {
        return pick_first(
            anims,
            if moving {
                &["climb", "climbing"]
            } else {
                &["climbing", "climb"]
            },
        );
    }
    if pose.riding {
        if pose.riding_boat {
            if let Some(animation) = pick_first(anims, &["boat", "ride"]) {
                return Some(animation);
            }
        }
        if pose.riding_pig {
            if let Some(animation) = pick_first(anims, &["ride_pig", "ride"]) {
                return Some(animation);
            }
        }
        if let Some(animation) = pick_first(anims, &["ride", "boat"]) {
            return Some(animation);
        }
    }
    if pose.sitting {
        if let Some(animation) = pick_first(anims, &["sit"]) {
            return Some(animation);
        }
    }
    if swimming {
        return pick_first(
            anims,
            if moving || pose_name.eq_ignore_ascii_case("swimming") {
                &["swim", "swim_stand"]
            } else {
                &["swim_stand", "swim"]
            },
        );
    }
    if pose.hurt_time > 0 {
        if let Some(animation) = pick_first(anims, &["attacked"]) {
            return Some(animation);
        }
    }
    if crouching {
        return pick_first(
            anims,
            if moving {
                &["sneak", "sneaking"]
            } else {
                &["sneaking", "sneak"]
            },
        );
    }
    if pose.sprinting && moving {
        if let Some(animation) = pick_first(anims, &["run", "walk"]) {
            return Some(animation);
        }
    }
    if moving {
        if let Some(animation) = pick_first(anims, &["walk", "run"]) {
            return Some(animation);
        }
    }
    if !pose.on_ground || pose.jumping {
        if let Some(animation) = pick_first(anims, &["jump", "idle"]) {
            return Some(animation);
        }
    }
    pick_first(anims, &["idle", "empty"]).or_else(|| {
        let mut names: Vec<&String> = anims.animations.keys().collect();
        names.sort();
        names.first().map(|name| &anims.animations[*name])
    })
}

/// GeckoLib's `query.all_animations_finished` for one controller runtime: true
/// once the non-looping animation(s) of its current state have reached their
/// declared length. `Runtime::entered` and `PoseInput::age` are both in ticks.
fn controller_animations_finished(
    anims: &AnimFile,
    controller: &controller::Controller,
    runtime: &controller::Runtime,
    age: f64,
) -> f64 {
    let Some(state) = controller.states.iter().find(|state| state.name == runtime.state) else {
        return 0.0;
    };
    let elapsed = (age - runtime.entered).max(0.0);
    let mut tracked = false;
    let mut all_finished = true;
    for entry in &state.animations {
        let Some(animation) = anim_lookup(anims, &entry.name) else {
            continue;
        };
        if animation.looping {
            continue;
        }
        tracked = true;
        if animation.length > 0.0 && elapsed + 0.01 < animation.length {
            all_finished = false;
        }
    }
    if tracked && all_finished { 1.0 } else { 0.0 }
}

fn update_controllers<'a>(
    anims: &'a AnimFile,
    controllers: &ControllerFile,
    memory: &mut AnimMemory,
    vars: &mut Vars<'_>,
    pose: &PoseInput,
) -> Vec<&'a Animation> {
    let mut out: Vec<&'a Animation> = Vec::new();
    if controllers.controllers.is_empty() {
        return out;
    }
    for controller in &controllers.controllers {
        let position = memory
            .controllers
            .iter()
            .position(|runtime| runtime.controller == controller.name);
        let index = match position {
            Some(index) => index,
            None => {
                memory
                    .controllers
                    .push(controller::Runtime::new(controller, pose.age));
                memory.controllers.len() - 1
            }
        };
        let (names, _blend) = {
            let runtime = &mut memory.controllers[index];
            let finished = controller_animations_finished(anims, controller, runtime, pose.age);
            vars.set("query.all_animations_finished", finished);
            runtime.update(controllers, vars, pose.age, pose.walk_speed > 0.05)
        };
        for name in names {
            if let Some(animation) = anim_lookup(anims, &name) {
                if !out.iter().any(|existing| existing.name == animation.name) {
                    out.push(animation);
                }
            }
        }
    }
    out
}

/// Picks the frame's animation layers: the parallel `pre_parallel*` layers, the
/// controller/state-chosen main animation(s), and the parallel `parallel*` layers.
/// Higher layers override lower ones per bone and channel when sampled.
pub fn choose<'a>(
    anims: &'a AnimFile,
    controllers: &ControllerFile,
    memory: &mut AnimMemory,
    pose: &PoseInput,
    vars: &mut Vars<'_>,
    _now: f64,
) -> Vec<ActiveLayer<'a>> {
    let swing_edge = pose.swing_sword && !memory.swing_active;
    memory.swing_active = pose.swing_sword;
    if swing_edge {
        vars.set("variable.swing_sword", 1.0);
    }
    let mut main: Vec<&'a Animation> = update_controllers(anims, controllers, memory, vars, pose);
    if main.is_empty() {
        if let Some(animation) = state_animation(anims, pose) {
            main.push(animation);
        }
    }

    let mut ordered: Vec<&'a Animation> = Vec::new();
    for animation in parallel_layers(anims, true) {
        ordered.push(animation);
    }
    for animation in &main {
        if !ordered.iter().any(|existing| existing.name == animation.name) {
            ordered.push(animation);
        }
    }
    for animation in parallel_layers(anims, false) {
        if !ordered.iter().any(|existing| existing.name == animation.name) {
            ordered.push(animation);
        }
    }
    // YSM's built-in hand predicates add `arm.animation.json` layers on top of
    // the base/controller layers: `hold_mainhand:<kind>` selects the item-hold
    // pose (and its timeline writes variables like `v.hold_sword`),
    // `hold_offhand:<kind>` mirrors it for the second hand, and `swing:sword`
    // plays briefly for a sword swing.
    for (prefix, kind) in [
        ("hold_mainhand", pose.hold_kind.as_str()),
        ("hold_offhand", pose.offhand_kind.as_str()),
    ] {
        if kind.is_empty() {
            continue;
        }
        let key = format!("{prefix}:{kind}");
        if let Some(animation) = anim_lookup(anims, &key) {
            if !ordered.iter().any(|existing| existing.name == animation.name) {
                ordered.push(animation);
            }
        }
    }
    if pose.swing_sword {
        if let Some(animation) = anim_lookup(anims, "swing:sword") {
            if !ordered.iter().any(|existing| existing.name == animation.name) {
                ordered.push(animation);
            }
        }
    }
    if pose.using_item {
        let (prefix, kind) = if pose.using_offhand {
            ("use_offhand", pose.offhand_kind.as_str())
        } else {
            ("use_mainhand", pose.hold_kind.as_str())
        };
        let keyed = format!("{prefix}:{kind}");
        let animation = if !kind.is_empty() {
            anim_lookup(anims, &keyed)
        } else {
            None
        }
        .or_else(|| pick_first(anims, &[prefix, "use_mainhand"]));
        if let Some(animation) = animation {
            if !ordered.iter().any(|existing| existing.name == animation.name) {
                ordered.push(animation);
            }
        }
    }

    // Keep existing layer storage across frames; only newly activated layers
    // allocate their animation names. Ordering remains in `ordered` below.
    memory.layers.retain(|(name, _)| ordered.iter().any(|a| &a.name == name));
    for animation in &ordered {
        if !memory.layers.iter().any(|(name, _)| name == &animation.name) {
            memory.layers.push((animation.name.clone(), pose.age));
        }
    }
    if let Some(first) = main.first() {
        if memory.name != first.name {
            memory.name = first.name.clone();
            memory.start = pose.age;
        }
    }
    ordered
        .into_iter()
        .map(|animation| {
            let start = memory
                .layers
                .iter()
                .find(|(name, _)| name == &animation.name)
                .map_or(pose.age, |(_, start)| *start);
            let tick = tick_for(animation, (pose.age - start).max(0.0));
            ActiveLayer { animation, tick }
        })
        .collect()
}

/// Picks the frame's layers with an optional manual animation override (the
/// picker's action list / roulette wheel). YSM's extra animations play on a
/// dedicated controller layer on top of the normal base/parallel layers; that
/// matters for models with several outfits, whose base idle/parallel layers
/// contain the scale-zero channels hiding every outfit except the selected
/// one. An override layer is therefore appended to the normal layers rather
/// than replacing them, so it overrides only the bones/channels it animates.
#[allow(clippy::too_many_arguments)]
pub fn choose_with_override<'a>(
    anims: &'a AnimFile,
    controllers: &ControllerFile,
    memory: &mut AnimMemory,
    pose: &PoseInput,
    vars: &mut Vars<'_>,
    now: f64,
    override_name: Option<&str>,
) -> Vec<ActiveLayer<'a>> {
    let mut layers = choose(anims, controllers, memory, pose, vars, now);
    let Some(name) = override_name else {
        memory.override_name.clear();
        return layers;
    };
    let Some(animation) = anim_lookup(anims, name) else {
        memory.override_name.clear();
        return layers;
    };
    if memory.override_name != animation.name {
        memory.override_name = animation.name.clone();
        memory.override_start = pose.age;
    }
    let tick = tick_for(animation, (pose.age - memory.override_start).max(0.0));
    layers.push(ActiveLayer { animation, tick });
    layers
}

fn bone_matrix(bone: &Bone, rot: [f32; 3], pos: [f32; 3], scale: [f32; 3]) -> Affine {
    let mut m = Affine::translate(-pos[0] / 16.0, pos[1] / 16.0, pos[2] / 16.0);
    // Most helper/attachment bones have no rotation or scale. Pivot
    // translations cancel exactly in that case; avoid all matrix products.
    if rot == [0.0; 3] && scale == [1.0; 3] {
        return m;
    }
    let pivot = bone.pivot;
    m = m.mul(&Affine::translate(pivot[0], pivot[1], pivot[2]));
    m = m.mul(&Affine::rotate_z(rot[2]));
    m = m.mul(&Affine::rotate_y(rot[1]));
    m = m.mul(&Affine::rotate_x(rot[0]));
    m = m.mul(&Affine::scale(scale[0], scale[1], scale[2]));
    m = m.mul(&Affine::translate(-pivot[0], -pivot[1], -pivot[2]));
    m
}

fn collect_cues(
    kind: &str,
    cues: &[(f64, String)],
    previous: f64,
    tick: f64,
    out: &mut Vec<Cue>,
) {
    if tick < previous {
        return;
    }
    for (at, effect) in cues {
        if *at > previous && *at <= tick {
            out.push((kind.to_owned(), effect.clone()));
        }
    }
}

/// Consume animation cues once in the world render, independent of how many
/// render passes sample the pose. The lower boundary is exclusive, so a held
/// frame does not replay an event. A loop wrap includes the new time-zero cue.
pub fn frame_cues(memory: &mut AnimMemory, layers: &[ActiveLayer<'_>]) -> Vec<Cue> {
    memory.cue_ticks.retain(|name, _| layers.iter().any(|layer| layer.animation.name == *name));
    let mut out = Vec::new();
    for (index, layer) in layers.iter().enumerate() {
        let animation = layer.animation;
        // The override layer can also be active in the base controller.
        // Its latest layer wins; using both would alternate clocks and replay cues.
        if layers[index + 1..].iter().any(|later| later.animation.name == animation.name) {
            continue;
        }
        if animation.sound_effects.is_empty() && animation.particle_effects.is_empty() {
            continue;
        }
        let previous = match memory.cue_ticks.get_mut(&animation.name) {
            Some(last) => {
                let previous = *last;
                *last = layer.tick;
                previous
            }
            None => {
                memory.cue_ticks.insert(animation.name.clone(), layer.tick);
                -1.0
            }
        };
        if previous == layer.tick {
            continue;
        }
        for (kind, events) in [
            ("sound", &animation.sound_effects),
            ("particle", &animation.particle_effects),
        ] {
            if layer.tick < previous {
                if animation.looping {
                    collect_cues(kind, events, previous, animation.length, &mut out);
                }
                collect_cues(kind, events, -1.0, layer.tick, &mut out);
            } else {
                collect_cues(kind, events, previous, layer.tick, &mut out);
            }
        }
    }
    out
}

/// Top-level bones whose name matches `names` (lowercase; substring when
/// `contains` is true, exact otherwise). Kept for callers that really want
/// roots only; YSM's special part bones (`LeftArm`, `RightArm`, `Background`,
/// `AllHead`) are usually nested under a single `Root`, so use `find_bones`.
pub fn root_indices(model: &Model, names: &[&str], contains: bool) -> Vec<usize> {
    model
        .roots
        .iter()
        .copied()
        .filter(|&index| {
            let name = model.bones[index].name.to_ascii_lowercase();
            names
                .iter()
                .any(|want| if contains { name.contains(want) } else { name == *want })
        })
        .collect()
}

/// All bones anywhere in the hierarchy whose name equals one of `names`
/// (ASCII case-insensitive). YSM marks special render parts by bone name and
/// recursively propagates the mask to every descendant, regardless of depth.
pub fn find_bones(model: &Model, names: &[&str]) -> Vec<usize> {
    model
        .bones
        .iter()
        .enumerate()
        .filter(|(_, bone)| names.iter().any(|want| bone.name.eq_ignore_ascii_case(want)))
        .map(|(index, _)| index)
        .collect()
}

/// First-person camera height from the model, matching YSM's
/// `PlayerCapability`: the `ViewLocator` bone's pivot scaled by the model's
/// width scale, falling back to the `Head` / `AllHead` pivot and finally the
/// vanilla 24 px (1.5 blocks). Geometry pivots are already in blocks, so the
/// pixel-space YSM value divided by 16 is `pivot_y * width_scale`.
pub fn view_eye_height(model: &Model) -> f32 {
    let scale = if model.width_scale > 0.0 { model.width_scale } else { 1.0 };
    for name in ["viewlocator", "head", "allhead"] {
        if let Some(bone) = model
            .bones
            .iter()
            .find(|bone| bone.name.eq_ignore_ascii_case(name))
        {
            let height = bone.pivot[1] * scale;
            if height.is_finite() && height > 0.1 {
                return height;
            }
        }
    }
    24.0 / 16.0
}

/// Maps a model-space point into the entity frame used by `draw`'s quad calls.
pub fn frame_point(model: &Model, p: [f32; 3]) -> [f32; 3] {
    // YSM's IGeoRenderer.renderEarly scales x/z by heightScale and y by
    // widthScale (its local variables are swapped), so mirror that order here.
    let (ws, hs) = (model.width_scale, model.height_scale);
    [-p[0] * hs, p[1] * ws + 0.01, -p[2] * hs]
}

fn is_molang_bone(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("molang")
}

/// `parallel0..7` are the additive post layers in YSM's ParallelProcessor;
/// `pre_parallel*` use normal replace semantics.
fn is_additive_parallel(name: &str) -> bool {
    let short = name.rsplit(['/', ':']).next().unwrap_or(name);
    short.to_ascii_lowercase().starts_with("parallel")
}

fn strip_trailing_digits(text: &str) -> &str {
    text.trim_end_matches(|c: char| c.is_ascii_digit() || c == '_' || c == '-' || c == ' ')
}

fn insert_unique(map: &mut HashMap<String, Option<usize>>, key: String, index: usize) {
    if key.is_empty() {
        return;
    }
    match map.get_mut(&key) {
        Some(slot) => *slot = None,
        None => {
            map.insert(key, Some(index));
        }
    }
}

/// Resolves animation bone names to model bone indices: exact name, then
/// case-insensitive, punctuation-insensitive, and finally a unique match after
/// dropping a trailing digit suffix (`LeftFoot` -> `LeftFoot2`). This is what
/// lets models written with one naming convention still drive another's bones.
/// Built once per model and cached in `Model::bone_lookup`.
#[derive(Clone, Debug)]
pub(crate) struct BoneLookup {
    exact: HashMap<String, usize>,
    lower: HashMap<String, Option<usize>>,
    compact: HashMap<String, Option<usize>>,
    stripped: HashMap<String, Option<usize>>,
}

impl BoneLookup {
    fn new(model: &Model) -> Self {
        let mut lookup = Self {
            exact: HashMap::with_capacity(model.bones.len()),
            lower: HashMap::with_capacity(model.bones.len()),
            compact: HashMap::with_capacity(model.bones.len()),
            stripped: HashMap::with_capacity(model.bones.len()),
        };
        for (index, bone) in model.bones.iter().enumerate() {
            lookup.exact.insert(bone.name.clone(), index);
            let lower = bone.name.to_ascii_lowercase();
            let compact: String = lower.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
            let stripped = strip_trailing_digits(&lower).to_owned();
            insert_unique(&mut lookup.lower, lower, index);
            insert_unique(&mut lookup.compact, compact, index);
            insert_unique(&mut lookup.stripped, stripped, index);
        }
        lookup
    }

    fn resolve(&self, name: &str) -> Option<usize> {
        if let Some(&index) = self.exact.get(name) {
            return Some(index);
        }
        let lower = name.to_ascii_lowercase();
        if let Some(index) = self.lookup_lower(&lower) {
            return Some(index);
        }
        let compact: String = lower.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if let Some(Some(index)) = self.compact.get(&compact) {
            return Some(*index);
        }
        let stripped = strip_trailing_digits(&lower);
        if let Some(index) = self.lookup_stripped(stripped) {
            return Some(index);
        }
        // YSM's helper bones often carry an `M`/`F` prefix (`MHead`, `MAllBody`).
        if let Some(rest) = lower.strip_prefix('m') {
            if !rest.is_empty() {
                if let Some(index) = self.lookup_lower(rest) {
                    return Some(index);
                }
                let compact: String = rest.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
                if let Some(Some(index)) = self.compact.get(&compact) {
                    return Some(*index);
                }
                if let Some(index) = self.lookup_stripped(strip_trailing_digits(rest)) {
                    return Some(index);
                }
            }
        }
        None
    }

    fn lookup_lower(&self, lower: &str) -> Option<usize> {
        match self.lower.get(lower) {
            Some(Some(index)) => Some(*index),
            _ => None,
        }
    }

    fn lookup_stripped(&self, stripped: &str) -> Option<usize> {
        match self.stripped.get(stripped) {
            Some(Some(index)) => Some(*index),
            _ => None,
        }
    }
}

/// Runs a layer's Bedrock `timeline` statements up to its local tick. Applying
/// events from time 0 in order makes variable assignments (v.hold_sword,
/// v.time, hair physics inputs, ...) deterministic for a frame-sampled pose.
fn eval_timeline(animation: &Animation, tick: f64, vars: &mut Vars<'_>) {
    for (at, events) in &animation.timeline {
        if *at > tick + 1.0e-4 {
            break;
        }
        for expr in events {
            if let Ok(program) = molang::parse_cached(expr) {
                let _ = program.eval(vars);
            }
        }
    }
}

/// Computes every bone's world matrix for the active animation layers, their
/// visibility (scale-zero bones and their descendants are hidden), and the
/// primary tick. Shared by world rendering, first-person overlays and the
/// animated menu preview.
pub fn bone_matrices(
    model: &Model,
    layers: &[ActiveLayer],
    pose: &PoseInput,
    physics: &mut PhysicsBank,
) -> (Vec<Affine>, Vec<bool>, f64) {
    let primary_tick = layers.first().map_or(0.0, |layer| layer.tick);
    let values = base_vars(pose, primary_tick);
    let mut vars = Vars::new(&values);
    apply_extra_vars(&mut vars, pose);
    // Timelines run before physics so model-authored physics variables (千咲's
    // parallel1/2/3 hair Molang, etc.) are visible to the spring solver.
    for layer in layers {
        vars.set("query.anim_time", layer.tick / 20.0);
        vars.set("query.state_time", layer.tick / 20.0);
        eval_timeline(layer.animation, layer.tick, &mut vars);
    }
    if !physics.is_empty() {
        let stepped = physics.step_at_age(&|name| vars.get(name), pose.age);
        for (name, value) in stepped {
            vars.set(&format!("variable.{name}"), value);
            vars.set(&name, value);
        }
    }

    let count = model.bones.len();
    let mut rotations = vec![[0.0f32; 3]; count];
    let mut positions = vec![[0.0f32; 3]; count];
    let mut scales = vec![[1.0f32; 3]; count];
    let mut has_rotation = vec![false; count];

    // First evaluate every layer's `molang` pseudo-bone: its channels are
    // global variable assignments (v.bv, v.gv, ...) shared by every layer.
    for layer in layers {
        vars.set("query.anim_time", layer.tick / 20.0);
        vars.set("query.state_time", layer.tick / 20.0);
        for bone in &layer.animation.bones {
            if !is_molang_bone(&bone.bone) {
                continue;
            }
            if !bone.rotation.is_empty() {
                let _ = bone.rotation.sample(layer.tick, true, &mut vars);
            }
            if !bone.position.is_empty() {
                let _ = bone.position.sample(layer.tick, false, &mut vars);
            }
            if !bone.scale.is_empty() {
                let _ = bone.scale.sample(layer.tick, false, &mut vars);
            }
        }
    }

    // Then sample real bone channels from lowest to highest priority. Earlier
    // layers replace only the channels they set, except YSM's post-`parallel*`
    // layers whose rotations are additive on top of the base animation.
    // Config-form variables override defaults assigned by the model itself.
    apply_extra_vars(&mut vars, pose);
    let lookup = model.bone_lookup.get_or_init(|| BoneLookup::new(model));
    for layer in layers {
        let additive_rotation = is_additive_parallel(&layer.animation.name);
        vars.set("query.anim_time", layer.tick / 20.0);
        vars.set("query.state_time", layer.tick / 20.0);
        for bone_anim in &layer.animation.bones {
            if is_molang_bone(&bone_anim.bone) {
                continue;
            }
            let Some(index) = lookup.resolve(&bone_anim.bone) else {
                continue;
            };
            if !bone_anim.rotation.is_empty() {
                let sample = bone_anim.rotation.sample(layer.tick, true, &mut vars);
                if additive_rotation && has_rotation[index] {
                    rotations[index] = [
                        rotations[index][0] + sample[0],
                        rotations[index][1] + sample[1],
                        rotations[index][2] + sample[2],
                    ];
                } else {
                    rotations[index] = sample;
                }
                has_rotation[index] = true;
            }
            if !bone_anim.position.is_empty() {
                positions[index] = bone_anim.position.sample(layer.tick, false, &mut vars);
            }
            if !bone_anim.scale.is_empty() {
                scales[index] = bone_anim.scale.sample(layer.tick, false, &mut vars);
            }
        }
    }

    let mut world = vec![Affine::IDENTITY; count];
    let mut visible = vec![true; count];
    let mut stack: Vec<usize> = model.roots.clone();
    while let Some(index) = stack.pop() {
        let bone = &model.bones[index];
        let mut rot = bone.rotation;
        if has_rotation[index] {
            rot = [
                rot[0] + rotations[index][0],
                rot[1] + rotations[index][1],
                rot[2] + rotations[index][2],
            ];
        }
        let pos = positions[index];
        let scale = scales[index];
        // GeckoLib collapses a bone only when all three scale axes are zero;
        // single-axis flattening still renders as a flat sheet.
        let collapsed = scale.iter().all(|component| component.abs() < 1.0e-4);
        let parent_visible = bone.parent.map_or(true, |parent| visible[parent]);
        visible[index] = parent_visible && !collapsed;
        let local = bone_matrix(bone, rot, pos, scale);
        world[index] = match bone.parent {
            Some(parent) => world[parent].mul(&local),
            None => local,
        };
        for &child in &bone.children {
            stack.push(child);
        }
    }
    (world, visible, primary_tick)
}

/// Marks the given bones and all of their descendants.
pub fn subtree_mask(model: &Model, roots: &[usize]) -> Vec<bool> {
    let mut marked = vec![false; model.bones.len()];
    let mut stack = roots.to_vec();
    while let Some(index) = stack.pop() {
        if index < marked.len() && !marked[index] {
            marked[index] = true;
            stack.extend_from_slice(&model.bones[index].children);
        }
    }
    marked
}

/// Draws the model's quads using precomputed `world` matrices. `subtree`
/// restricts drawing to the given bones and all their descendants; `hidden`
/// removes the given bones and their descendants.
pub fn draw_world(
    model: &Model,
    world: &[Affine],
    visible: &[bool],
    sprite: &str,
    mirror_sprite: Option<&str>,
    draw: &mut dyn BlockEntityDrawContext,
    subtree: Option<&[usize]>,
    hidden: Option<&[usize]>,
) {
    let allowed = subtree.map(|roots| subtree_mask(model, roots));
    let blocked = hidden.map(|roots| subtree_mask(model, roots));
    for (index, bone) in model.bones.iter().enumerate() {
        if bone.never_render
            || !visible.get(index).copied().unwrap_or(true)
            || allowed.as_ref().is_some_and(|a| !a[index])
            || blocked.as_ref().is_some_and(|b| b[index])
        {
            continue;
        }
        for cube in &bone.cubes {
            let matrix = world[index].mul(&cube.matrix());
            for quad in &cube.quads {
                let corners = quad
                    .corners
                    .map(|corner| frame_point(model, matrix.point(corner)));
                let ordered = [corners[1], corners[2], corners[3], corners[0]];
                let uv = [
                    quad.uv[0] * 16.0,
                    quad.uv[1] * 16.0,
                    quad.uv[2] * 16.0,
                    quad.uv[3] * 16.0,
                ];
                let texture = if quad.mirror {
                    mirror_sprite.unwrap_or(sprite)
                } else {
                    sprite
                };
                draw.quad(texture, ordered, uv, 0x00FF_FFFF);
            }
        }
    }
}

/// Draws the model (or a subtree of it). Cues are sampled separately by frame_cues.
pub fn draw_bones(
    model: &Model,
    layers: &[ActiveLayer],
    pose: &PoseInput,
    sprite: &str,
    mirror_sprite: Option<&str>,
    physics: &mut PhysicsBank,
    draw: &mut dyn BlockEntityDrawContext,
    subtree: Option<&[usize]>,
) {
    draw_bones_impl(model, layers, pose, sprite, mirror_sprite, physics, draw, subtree, None)
}

/// Draws the whole model except the subtrees rooted at `hidden` bones.
pub fn draw_bones_hiding(
    model: &Model,
    layers: &[ActiveLayer],
    pose: &PoseInput,
    sprite: &str,
    mirror_sprite: Option<&str>,
    physics: &mut PhysicsBank,
    draw: &mut dyn BlockEntityDrawContext,
    hidden: &[usize],
) {
    draw_bones_impl(model, layers, pose, sprite, mirror_sprite, physics, draw, None, Some(hidden))
}

fn draw_bones_impl(
    model: &Model,
    layers: &[ActiveLayer],
    pose: &PoseInput,
    sprite: &str,
    mirror_sprite: Option<&str>,
    physics: &mut PhysicsBank,
    draw: &mut dyn BlockEntityDrawContext,
    subtree: Option<&[usize]>,
    hidden: Option<&[usize]>,
) {
    let (world, visible, _) = bone_matrices(model, layers, pose, physics);
    draw_world(model, &world, &visible, sprite, mirror_sprite, draw, subtree, hidden);
}

/// Draws the whole model with the chosen texture sprites (normal and, for
/// mirrored faces, the horizontally flipped copy) into `draw`'s entity frame,
/// without replaying animation cues.
pub fn draw(
    model: &Model,
    layers: &[ActiveLayer],
    pose: &PoseInput,
    sprite: &str,
    mirror_sprite: Option<&str>,
    physics: &mut PhysicsBank,
    draw: &mut dyn BlockEntityDrawContext,
) {
    draw_bones(model, layers, pose, sprite, mirror_sprite, physics, draw, None)
}

/// Evaluates a Molang condition against a frame's base variables.
pub fn eval_condition(expr: &str, pose: &PoseInput, tick: f64) -> bool {
    let values = base_vars(pose, tick);
    let mut vars = Vars::new(&values);
    apply_extra_vars(&mut vars, pose);
    let normalized = expr
        .replace("q.", "query.")
        .replace("v.", "variable.")
        .replace("c.", "ctrl.");
    molang::parse_cached(&normalized).is_ok_and(|p| p.eval(&mut vars) != 0.0)
}


#[cfg(test)]
mod cue_tests {
    use super::*;

    #[test]
    fn cues_fire_once_and_restart_at_loop_boundary() {
        let animation = Animation {
            name: "test".into(),
            sound_effects: vec![(0.0, "start".into()), (5.0, "step".into()), (9.0, "end".into())],
            particle_effects: vec![],
            timeline: vec![],
            length: 10.0,
            looping: true,
            hold: false,
            bones: vec![],
        };
        let mut memory = AnimMemory::default();
        let layer = |tick| ActiveLayer { animation: &animation, tick };
        assert_eq!(frame_cues(&mut memory, &[layer(0.0)]).len(), 1);
        assert!(frame_cues(&mut memory, &[layer(0.0)]).is_empty());
        assert_eq!(frame_cues(&mut memory, &[layer(5.0)]).len(), 1);
        assert!(frame_cues(&mut memory, &[layer(8.0)]).is_empty());
        assert_eq!(frame_cues(&mut memory, &[layer(1.0)]).len(), 2);
        assert!(frame_cues(&mut memory, &[layer(1.0)]).is_empty());
        assert!(frame_cues(&mut memory, &[layer(8.0), layer(1.0)]).is_empty());
        frame_cues(&mut memory, &[]);
        assert_eq!(frame_cues(&mut memory, &[layer(0.0)]).len(), 1);
    }
}
