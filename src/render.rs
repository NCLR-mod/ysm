//! Drawing a YSM model in a `render_player_pre` frame: bone hierarchy, cube faces and the
//! animation state machine.
use crate::anim::{AnimFile, Animation};
use crate::geo::{Bone, Model};
use crate::math::Affine;
use crate::molang::Vars;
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

/// One player's running animation: which animation and when it started (in `age` ticks).
#[derive(Default)]
pub struct AnimMemory {
    pub name: String,
    pub start: f64,
}

/// Picks the animation for this frame from the player's state (YSM's main controller priority)
/// and returns it with its local tick.
pub fn choose<'a>(
    anims: &'a AnimFile,
    pose: &PoseInput,
    memory: &mut AnimMemory,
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
    let name = if anims.get(desired).is_some() {
        desired.to_owned()
    } else if anims.get("idle").is_some() {
        "idle".to_owned()
    } else {
        let mut names: Vec<&String> = anims.animations.keys().collect();
        names.sort();
        (*names.first()?).clone()
    };
    if memory.name != name {
        memory.name = name.clone();
        memory.start = pose.age;
    }
    let animation = anims.get(&name)?;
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

/// Draws the model with the chosen texture sprites (normal and, for mirrored faces, the
/// horizontally flipped copy) into `draw`'s entity frame.
pub fn draw(
    model: &Model,
    animation: Option<(&Animation, f64)>,
    pose: &PoseInput,
    sprite: &str,
    mirror_sprite: Option<&str>,
    draw: &mut dyn BlockEntityDrawContext,
) {
    let tick = animation.map_or(0.0, |(_, tick)| tick);
    let clamped_yaw = -pose.head_yaw.clamp(-85.0, 85.0);
    let values: [(&str, f64); 14] = [
        ("query.anim_time", tick / 20.0),
        ("query.life_time", pose.age / 20.0),
        ("query.modified_distance_moved", f64::from(pose.walk_position)),
        ("query.walk_distance", f64::from(pose.walk_position)),
        ("query.ground_speed", f64::from(pose.walk_speed)),
        ("query.is_on_ground", if pose.on_ground { 1.0 } else { 0.0 }),
        ("query.is_moving", if pose.walk_speed > 0.05 { 1.0 } else { 0.0 }),
        ("query.hurt_time", f64::from(pose.hurt_time)),
        ("query.head_x_rotation", f64::from(clamped_yaw)),
        ("query.head_y_rotation", f64::from(-pose.pitch)),
        ("query.body_y_rotation", f64::from(pose.body_yaw)),
        ("ysm.head_yaw", f64::from(clamped_yaw)),
        ("ysm.head_pitch", f64::from(-pose.pitch)),
        ("ysm.hurt_time", f64::from(pose.hurt_time)),
    ];
    let bone_anims: HashMap<&str, &crate::anim::BoneAnim> = animation
        .map(|(animation, _)| {
            animation
                .bones
                .iter()
                .map(|bone| (bone.bone.as_str(), bone))
                .collect()
        })
        .unwrap_or_default();

    // Local and world transforms per bone.
    let mut world = vec![Affine::IDENTITY; model.bones.len()];
    let mut stack: Vec<usize> = model.roots.clone();
    while let Some(index) = stack.pop() {
        let bone = &model.bones[index];
        let mut rot = bone.rotation;
        let mut pos = [0.0f32; 3];
        let mut scale = [1.0f32; 3];
        if let Some(bone_anim) = bone_anims.get(bone.name.as_str()) {
            let mut vars = Vars::new(&values);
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
        // `CustomPlayerModel.codeAnimation`: the head follows the look direction.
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

    let (ws, hs) = (model.width_scale, model.height_scale);
    // YSM model space (blocks) to the hook's frame: +z the way the entity faces, +x its left.
    let to_frame = |p: [f32; 3]| -> [f32; 3] {
        let x = p[0] * ws;
        let y = p[1] * hs + 0.01;
        let z = p[2] * ws;
        [-x, y, -z]
    };
    for (index, bone) in model.bones.iter().enumerate() {
        if bone.never_render {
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
                let corners = quad.corners.map(|corner| to_frame(matrix.point(corner)));
                // YSM's GeoQuad order is [TR, TL, BL, BR]; the hook wants [TL, BL, BR, TR].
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
