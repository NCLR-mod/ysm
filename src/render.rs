//! Drawing a YSM model in a `render_player_pre` frame: bone hierarchy, cube faces,
//! animation controllers, spring physics and animation cue sampling.

use crate::anim::{AnimFile, Animation};
use crate::controller::{self, ControllerFile};
use crate::geo::{Bone, Model};
use crate::math::Affine;
use crate::molang::{self, Vars};
use crate::physics::PhysicsBank;
use mod_api::BlockEntityDrawContext;
use std::collections::HashMap;

/// What the frame tells about the player (from `MobRender`).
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
}

/// One player's running animation, controller state and physics springs.
#[derive(Default)]
pub struct AnimMemory {
    pub name: String,
    pub start: f64,
    pub controller: Option<controller::Runtime>,
    pub physics: PhysicsBank,
    pub last_tick: f64,
}

/// `(kind, effect)` where kind is `sound` or `particle`.
pub type Cue = (String, String);

/// The Molang query variables every frame exposes to controllers and channels.
pub fn base_vars(pose: &PoseInput, tick: f64) -> Vec<(&'static str, f64)> {
    let clamped_yaw = -pose.head_yaw.clamp(-85.0, 85.0);
    vec![
        ("query.anim_time", tick / 20.0),
        ("query.life_time", pose.age / 20.0),
        ("query.modified_distance_moved", f64::from(pose.walk_position)),
        ("query.walk_distance", f64::from(pose.walk_position)),
        ("query.ground_speed", f64::from(pose.walk_speed)),
        ("query.is_on_ground", f64::from(pose.on_ground)),
        ("query.is_moving", f64::from(pose.walk_speed > 0.05)),
        ("query.hurt_time", f64::from(pose.hurt_time)),
        ("query.head_x_rotation", f64::from(clamped_yaw)),
        ("query.head_y_rotation", f64::from(-pose.pitch)),
        ("query.body_y_rotation", f64::from(pose.body_yaw)),
        ("ysm.head_yaw", f64::from(clamped_yaw)),
        ("ysm.head_pitch", f64::from(-pose.pitch)),
        ("ysm.hurt_time", f64::from(pose.hurt_time)),
    ]
}

/// Picks the animation for this frame from the player's state and controller
/// state machine, and returns it with its local tick.
pub fn choose<'a>(
    anims: &'a AnimFile,
    controllers: &ControllerFile,
    memory: &mut AnimMemory,
    pose: &PoseInput,
    vars: &mut Vars<'_>,
    now: f64,
) -> Option<(&'a Animation, f64)> {
    let desired = if pose.death_time > 0 {
        "death"
    } else if pose.hurt_time > 0 {
        "attacked"
    } else if !pose.on_ground {
        "jump"
    } else if pose.walk_speed > 0.05 {
        "walk"
    } else {
        "idle"
    };

    let controller_anim = controllers
        .get("player.post_main")
        .or_else(|| controllers.controllers.first())
        .and_then(|controller| {
            let runtime = memory
                .controller
                .get_or_insert_with(|| controller::Runtime::new(controller, now));
            let (names, _) = runtime.update(controllers, vars, pose.age, pose.walk_speed > 0.05);
            names.iter().find_map(|name| anims.get(name).map(|a| (name.clone(), a)))
        });

    let (name, animation) = if let Some((name, animation)) = controller_anim {
        (name, animation)
    } else {
        let name = if anims.get(desired).is_some() {
            desired.to_owned()
        } else if anims.get("idle").is_some() {
            "idle".to_owned()
        } else {
            let mut names: Vec<&String> = anims.animations.keys().collect();
            names.sort();
            (*names.first()?).clone()
        };
        let animation = anims.get(&name)?;
        (name, animation)
    };
    if memory.name != name {
        memory.name = name;
        memory.start = pose.age;
    }
    let mut tick = (pose.age - memory.start).max(0.0);
    if animation.looping && animation.length > 0.0 {
        tick %= animation.length;
    } else if tick > animation.length {
        tick = animation.length;
    }
    Some((animation, tick))
}

fn bone_matrix(bone: &Bone, rot: [f32; 3], pos: [f32; 3], scale: [f32; 3]) -> Affine {
    let pivot = bone.pivot;
    let mut m = Affine::translate(-pos[0] / 16.0, pos[1] / 16.0, pos[2] / 16.0);
    m = m.mul(&Affine::translate(pivot[0], pivot[1], pivot[2]));
    m = m.mul(&Affine::rotate_z(rot[2]));
    m = m.mul(&Affine::rotate_y(rot[1]));
    m = m.mul(&Affine::rotate_x(rot[0]));
    m = m.mul(&Affine::scale(scale[0], scale[1], scale[2]));
    m = m.mul(&Affine::translate(-pivot[0], -pivot[1], -pivot[2]));
    m
}

fn collect_cues(
    animation: &Animation,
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
        if *at >= previous && *at <= tick {
            out.push((kind.to_owned(), effect.clone()));
        }
    }
}

/// Top-level bones whose name matches `names` (lowercase; substring when
/// `contains` is true, exact otherwise). YSM's `Background`, `LeftArm` and
/// `RightArm` special bones are top-level bones.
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

/// Maps a model-space point into the entity frame used by `draw`'s quad calls.
pub fn frame_point(model: &Model, p: [f32; 3]) -> [f32; 3] {
    let (ws, hs) = (model.width_scale, model.height_scale);
    [-p[0] * ws, p[1] * hs + 0.01, -p[2] * ws]
}

/// Computes every bone's world matrix for `animation` at its tick, stepping
/// `physics` once for this frame. Shared by world rendering, first-person
/// overlays and the animated menu preview.
pub fn bone_matrices(
    model: &Model,
    animation: Option<(&Animation, f64)>,
    pose: &PoseInput,
    physics: &mut PhysicsBank,
) -> (Vec<Affine>, f64) {
    let tick = animation.map_or(0.0, |(_, tick)| tick);
    let values = base_vars(pose, tick);
    let mut vars = Vars::new(&values);
    if !physics.is_empty() {
        let dt = (pose.age / 20.0).min(0.1);
        let stepped = physics.step(&|name| vars.get(name), dt);
        for (name, value) in stepped {
            vars.set(&format!("variable.{name}"), value);
            vars.set(&name, value);
        }
    }

    let bone_anims: HashMap<&str, &crate::anim::BoneAnim> = animation
        .map(|(animation, _)| {
            animation
                .bones
                .iter()
                .map(|bone| (bone.bone.as_str(), bone))
                .collect()
        })
        .unwrap_or_default();

    let mut world = vec![Affine::IDENTITY; model.bones.len()];
    let mut stack: Vec<usize> = model.roots.clone();
    while let Some(index) = stack.pop() {
        let bone = &model.bones[index];
        let mut rot = bone.rotation;
        let mut pos = [0.0f32; 3];
        let mut scale = [1.0f32; 3];
        if let Some(bone_anim) = bone_anims.get(bone.name.as_str()) {
            if !bone_anim.rotation.is_empty() {
                let r = bone_anim.rotation.sample(tick, true, &mut vars);
                rot = [rot[0] + r[0], rot[1] + r[1], rot[2] + r[2]];
            }
            if !bone_anim.position.is_empty() {
                pos = bone_anim.position.sample(tick, false, &mut vars);
            }
            if !bone_anim.scale.is_empty() {
                scale = bone_anim.scale.sample(tick, false, &mut vars);
            }
        }
        if bone.name == "Head" {
            rot[0] += (-pose.pitch).to_radians();
            rot[1] += (-pose.head_yaw.clamp(-85.0, 85.0)).to_radians();
        }
        let local = bone_matrix(bone, rot, pos, scale);
        world[index] = match bone.parent {
            Some(parent) => world[parent].mul(&local),
            None => local,
        };
        for &child in &bone.children {
            stack.push(child);
        }
    }
    (world, tick)
}

/// Draws the model's quads using precomputed `world` matrices. `subtree`
/// restricts drawing to the given top-level bones and all their descendants.
pub fn draw_world(
    model: &Model,
    world: &[Affine],
    sprite: &str,
    mirror_sprite: Option<&str>,
    draw: &mut dyn BlockEntityDrawContext,
    subtree: Option<&[usize]>,
) {
    let allowed = subtree.map(|roots| {
        let mut allow = vec![false; model.bones.len()];
        let mut stack = roots.to_vec();
        while let Some(index) = stack.pop() {
            if index < allow.len() && !allow[index] {
                allow[index] = true;
                stack.extend_from_slice(&model.bones[index].children);
            }
        }
        allow
    });
    for (index, bone) in model.bones.iter().enumerate() {
        if bone.never_render || allowed.as_ref().is_some_and(|a| !a[index]) {
            continue;
        }
        for cube in &bone.cubes {
            let pivot = cube.pivot;
            let cube_matrix = Affine::translate(pivot[0], pivot[1], pivot[2])
                .mul(&Affine::rotate_z(cube.rotation[2]))
                .mul(&Affine::rotate_y(cube.rotation[1]))
                .mul(&Affine::rotate_x(cube.rotation[0]))
                .mul(&Affine::translate(-pivot[0], -pivot[1], -pivot[2]));
            let matrix = world[index].mul(&cube_matrix);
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

/// Draws the model (or a subtree of it) with the chosen sprites and returns
/// animation cues.
pub fn draw_bones(
    model: &Model,
    animation: Option<(&Animation, f64)>,
    pose: &PoseInput,
    sprite: &str,
    mirror_sprite: Option<&str>,
    physics: &mut PhysicsBank,
    draw: &mut dyn BlockEntityDrawContext,
    subtree: Option<&[usize]>,
) -> Vec<Cue> {
    let tick = animation.map_or(0.0, |(_, tick)| tick);
    let mut cues = Vec::new();
    if let Some((anim, _)) = animation {
        collect_cues(anim, "sound", &anim.sound_effects, 0.0, tick, &mut cues);
        collect_cues(anim, "particle", &anim.particle_effects, 0.0, tick, &mut cues);
    }
    let (world, _) = bone_matrices(model, animation, pose, physics);
    draw_world(model, &world, sprite, mirror_sprite, draw, subtree);
    cues
}

/// Draws the whole model with the chosen texture sprites (normal and, for
/// mirrored faces, the horizontally flipped copy) into `draw`'s entity frame,
/// and returns animation cues.
pub fn draw(
    model: &Model,
    animation: Option<(&Animation, f64)>,
    pose: &PoseInput,
    sprite: &str,
    mirror_sprite: Option<&str>,
    physics: &mut PhysicsBank,
    draw: &mut dyn BlockEntityDrawContext,
) -> Vec<Cue> {
    draw_bones(model, animation, pose, sprite, mirror_sprite, physics, draw, None)
}

/// Evaluates a Molang condition against a frame's base variables.
pub fn eval_condition(expr: &str, pose: &PoseInput, tick: f64) -> bool {
    let values = base_vars(pose, tick);
    let mut vars = Vars::new(&values);
    let normalized = expr
        .replace("q.", "query.")
        .replace("v.", "variable.")
        .replace("c.", "ctrl.");
    molang::parse_cached(&normalized).is_ok_and(|p| p.eval(&mut vars) != 0.0)
}
