//! The legacy V3 binary model container (`<format> 32`, YSM 2.x): the decrypted payload is
//! a self-describing binary whose sections are read in the order `YSMParserV3::deserializeModern`
//! walks them. Bones/cubes are converted straight into render structures — the binary face
//! vertices already live in YSM model space (blocks, x mirrored) with the same corner order
//! `geo::Quad` uses, so no coordinate work is needed; per-vertex UVs are reassembled into a
//! texture rectangle that reproduces the exact per-corner sampling.

use crate::anim::{AnimFile, Animation, BoneAnim, Channel, Easing, Frame, ValueSource};
use crate::controller::{Controller, ControllerFile, State, StateAnimation, Transition};
use crate::geo::{Bone, Cube, Model, Quad};
use crate::molang;
use crate::model::{RouletteButton, RouletteClassify, RouletteData, RouletteEntry, RouletteForm, Texture};

/// One Molang value of a keyframe vector.
#[derive(Clone)]
enum Val {
    F(f32),
    S(String),
}

type Vec3Val = [Val; 3];

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn byte(&mut self) -> Result<u8, String> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| format!("V3 container ends unexpectedly at byte {0}", self.pos))?;
        self.pos += 1;
        Ok(b)
    }

    /// LEB128, as `BufferReader::readVarint`.
    fn varint(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = self.byte()?;
            // The tenth LEB128 byte may only carry one payload bit.
            if shift == 63 && byte & 0x7e != 0 {
                return Err(format!("V3 varint overflows at byte {}", self.pos));
            }
            value |= u64::from(byte & 0x7F) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            if shift > 63 {
                return Err(format!("V3 varint is too long near byte {}", self.pos));
            }
        }
    }

    fn u32(&mut self) -> Result<u32, String> {
        u32::try_from(self.varint()?).map_err(|_| format!("V3 u32 overflows at byte {}", self.pos))
    }

    /// Each counted record consumes at least one byte. Reject impossible
    /// counts before reserving memory, and avoid eager huge allocations even
    /// for a large but otherwise plausible input.
    fn count(&mut self) -> Result<u32, String> {
        let count = self.u32()?;
        if count as usize > self.data.len().saturating_sub(self.pos) {
            return Err(format!("V3 record count {count} exceeds remaining bytes at {}", self.pos));
        }
        Ok(count)
    }

    fn f32(&mut self) -> Result<f32, String> {
        let p = self.pos;
        let slice = self
            .data
            .get(p..p + 4)
            .ok_or_else(|| format!("V3 container ends unexpectedly at byte {0}", self.pos))?;
        self.pos += 4;
        Ok(f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn dword(&mut self) -> Result<u32, String> {
        let p = self.pos;
        let slice = self
            .data
            .get(p..p + 4)
            .ok_or_else(|| format!("V3 container ends unexpectedly at byte {0}", self.pos))?;
        self.pos += 4;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn string(&mut self) -> Result<String, String> {
        let len = self.u32()? as usize;
        if len == 0 {
            return Ok(String::new());
        }
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| format!("V3 string length overflows at byte {}", self.pos))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| format!("V3 container ends unexpectedly at byte {0}", self.pos))?;
        self.pos = end;
        Ok(String::from_utf8_lossy(slice).into_owned())
    }

    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let len = self.u32()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| format!("V3 byte length overflows at byte {}", self.pos))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| format!("V3 container ends unexpectedly at byte {0}", self.pos))?;
        self.pos = end;
        Ok(slice)
    }

    fn vec3(&mut self) -> Result<[f32; 3], String> {
        let x = self.f32()?;
        let y = self.f32()?;
        let z = self.f32()?;
        Ok([x, y, z])
    }

    fn flag(&mut self) -> Result<bool, String> {
        Ok(self.varint()? != 0)
    }
}

fn value_source(val: &Val) -> ValueSource {
    match val {
        Val::F(f) => ValueSource::Const(f64::from(*f)),
        Val::S(text) => {
            if let Ok(number) = text.trim().parse::<f64>() {
                ValueSource::Const(number)
            } else {
                match molang::parse(text) {
                    Ok(program) => ValueSource::Expr(program),
                    Err(_) => ValueSource::Const(0.0),
                }
            }
        }
    }
}

fn value_sources(pair: &Vec3Val) -> [ValueSource; 3] {
    [value_source(&pair[0]), value_source(&pair[1]), value_source(&pair[2])]
}

/// One animation keyframe as stored in the binary.
struct RawFrame {
    time: f64,
    easing: Easing,
    post: Vec3Val,
}

/// Reads one bone channel (`parseChannel`): `0` means the channel is absent.
fn parse_channel(reader: &mut Reader<'_>) -> Result<Vec<RawFrame>, String> {
    let count = reader.count()?;
    let mut frames = Vec::with_capacity((count as usize).min(4096));
    for _ in 0..count {
        let time = f64::from(reader.f32()?) / 20.0;
        let lerp_mode = reader.u32()?;
        let mut post: Vec3Val = [Val::F(0.0), Val::F(0.0), Val::F(0.0)];
        for slot in &mut post {
            let kind = reader.byte()?;
            *slot = match kind {
                0x01 => Val::F(reader.f32()?),
                0x02 => Val::S(reader.string()?),
                other => return Err(format!("V3 keyframe value type {other} is unknown")),
            };
        }
        let has_pre = reader.u32()?;
        if has_pre >= 2 {
            return Err("V3 keyframe pre flag is out of range".into());
        }
        if has_pre == 1 {
            // `pre` values are skipped: the render path interpolates from the previous
            // keyframe's `post`, exactly like the JSON loader does.
            for _ in 0..3 {
                match reader.byte()? {
                    0x01 => {
                        reader.f32()?;
                    }
                    0x02 => {
                        reader.string()?;
                    }
                    other => return Err(format!("V3 keyframe pre type {other} is unknown")),
                }
            }
        }
        let easing = if lerp_mode == 1 { Easing::Step } else { Easing::Linear };
        frames.push(RawFrame { time, easing, post });
    }
    Ok(frames)
}

fn build_channel(raw: Vec<RawFrame>) -> Channel {
    let mut frames: Vec<RawFrame> = raw;
    frames.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = Vec::with_capacity(frames.len());
    let mut previous_time = 0.0f64;
    let mut previous: Option<[ValueSource; 3]> = None;
    for frame in frames {
        let end = value_sources(&frame.post);
        let start = match &previous {
            Some(prev) => [prev[0].clone(), prev[1].clone(), prev[2].clone()],
            None => [end[0].clone(), end[1].clone(), end[2].clone()],
        };
        out.push(Frame {
            length: ((frame.time - previous_time) * 20.0).max(0.0),
            easing: frame.easing,
            easing_args: Vec::new(),
            start,
            end: end.clone(),
        });
        previous_time = frame.time;
        previous = Some(end);
    }
    let total: f64 = out.iter().map(|frame| frame.length).sum();
    Channel::new(out, total)
}

/// Reads the timeline section (`parseTimeLine`): Molang statements with their
/// timestamp in frames (the same 20 Hz ticks the rest of the animation uses).
fn parse_timeline(reader: &mut Reader<'_>) -> Result<Vec<(f64, Vec<String>)>, String> {
    let count = reader.u32()?;
    if count > 100_000 {
        return Err(format!("V3 timeline has an implausible group count {count}"));
    }
    let mut out = Vec::new();
    for _ in 0..count {
        let events = reader.u32()?;
        if events > 100_000 {
            return Err(format!("V3 timeline group has an implausible count {events}"));
        }
        let mut list = Vec::new();
        for _ in 0..events {
            list.push(reader.string()?);
        }
        let time = f64::from(reader.f32()?).max(0.0);
        out.push((time, list));
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(out)
}

/// Skips the sound effect section (`parseEffect`).
///
/// Matches the reference parser exactly: a varint count (0 = absent) followed
/// by one `string + f32` pair per effect, with no format-specific branching.
fn skip_effects(reader: &mut Reader<'_>) -> Result<(), String> {
    let count = reader.u32()?;
    for _ in 0..count {
        reader.string()?;
        reader.f32()?;
    }
    Ok(())
}

/// Reads one animation set (`ParseAnimations`) into the render structures.
fn parse_animations(reader: &mut Reader<'_>, format: u32) -> Result<AnimFile, String> {
    let mut file = AnimFile::default();
    if format > 15 {
        reader.string()?; // blob sha256 hash
    }
    let count = reader.u32()?;
    for _ in 0..count {
        let name = reader.string()?;
        let length_seconds = f64::from(reader.f32()?) / 20.0;
        let loop_mode = reader.u32()?;
        if format > 9 {
            for _ in 0..3 {
                let flag = reader.u32()?;
                if flag != 0 {
                    match reader.u32()? {
                        0 => {} // an empty value: the C++ reader accepts and ignores it
                        1 => {
                            reader.f32()?;
                        }
                        2 => {
                            reader.string()?;
                        }
                        other => {
                            return Err(format!(
                                "V3 animation molang type {other} is unknown near byte {}",
                                reader.pos
                            ))
                        }
                    }
                }
            }
            let override_flag = reader.u32()?;
            if override_flag != 0 {
                reader.u32()?; // override_previous_animation
            }
        }
        let bone_count = reader.count()?;
        if bone_count > 50_000 {
            return Err(format!("V3 animation {name} has an implausible bone count {bone_count}"));
        }
        let mut bones = Vec::with_capacity((bone_count as usize).min(4096));
        for _ in 0..bone_count {
            let bone = reader.string()?;
            let rotation = parse_channel(reader)?;
            let position = parse_channel(reader)?;
            let scale = parse_channel(reader)?;
            bones.push(BoneAnim {
                bone,
                rotation: build_channel(rotation),
                position: build_channel(position),
                scale: build_channel(scale),
            });
        }
        let timeline = parse_timeline(reader)?;
        if format > 9 {
            skip_effects(reader)?;
        }
        let longest = bones
            .iter()
            .map(|bone| {
                bone.rotation
                    .total
                    .max(bone.position.total)
                    .max(bone.scale.total)
            })
            .chain(timeline.iter().map(|(at, _)| *at))
            .fold(0.0f64, f64::max);
        let length = if length_seconds > 0.0 && length_seconds.is_finite() {
            length_seconds * 20.0
        } else if longest <= 0.0 {
            1.0e9
        } else {
            longest
        };
        file.animations.insert(
            name.clone(),
            Animation {
                name,
                sound_effects: Vec::new(),
                particle_effects: Vec::new(),
                timeline,
                length,
                looping: loop_mode == 1,
                hold: loop_mode == 3,
                bones,
            },
        );
    }
    Ok(file)
}

/// Reads one animation controller stream (`ParseAnimationControllers`).
fn parse_controllers(reader: &mut Reader<'_>, format: u32) -> Result<ControllerFile, String> {
    let mut file = ControllerFile::default();
    parse_controllers_body(reader, format, &mut file)?;
    Ok(file)
}

/// Keeps a stream aligned when the caller only needs to skip it.
fn skip_controllers(reader: &mut Reader<'_>, format: u32) -> Result<(), String> {
    parse_controllers(reader, format).map(|_| ())
}

/// Reads one embedded image (`ParseSpecialImage`).
fn parse_special_image<'a>(reader: &mut Reader<'a>) -> Result<&'a [u8], String> {
    reader.string()?; // hash
    reader.bytes()
}

/// Model metadata used by the selection screen and the geometry description.
#[derive(Default)]
pub struct Meta {
    pub name: String,
    pub tips: String,
    pub authors: String,
    pub width_scale: f32,
    pub height_scale: f32,
    pub free: bool,
    pub default_texture: String,
    pub roulette: RouletteData,
}

/// One parsed geometry: bones in render order plus the scales from the model header.
struct ParsedGeometry {
    model: Model,
    scale_x: f32,
    scale_y: f32,
    legacy_meta: Option<Meta>,
}

/// Reads one model (`ParseModels`) straight into `geo::Model`.
fn parse_models(reader: &mut Reader<'_>, format: u32) -> Result<ParsedGeometry, String> {
    if format > 15 {
        reader.string()?; // sha256
    }
    struct RawBone {
        parent: String,
        name: String,
        dont_render: bool,
        pivot: [f32; 3],
        rotation: [f32; 3],
        quads: Vec<Quad>,
    }
    let bone_count = reader.count()?;
    let mut raw_bones: Vec<RawBone> = Vec::with_capacity((bone_count as usize).min(4096));
    for _ in 0..bone_count {
        let parent = reader.string()?;
        let cube_count = reader.u32()?;
        let mut quads = Vec::new();
        for _ in 0..cube_count {
            let face_count = reader.u32()?;
            for _ in 0..face_count {
                reader.vec3()?; // face normal; render quads derive orientation from corners
                let mut corners = [[0.0f32; 3]; 4];
                let mut us = [0.0f32; 4];
                let mut vs = [0.0f32; 4];
                for corner in 0..4 {
                    corners[corner] = reader.vec3()?;
                    us[corner] = reader.f32()?;
                    vs[corner] = reader.f32()?;
                }
                // `GeoQuad` corner order is [TR, TL, BL, BR] and the hook maps
                // TL→(u0,v0) TR→(u1,v0) BL→(u0,v1) BR→(u1,v1); the binary stores one
                // normalized (u, v) per corner, so the rectangle follows from the
                // corner values themselves and samples exactly the same texels.
                let uv = [us[1], vs[1], us[0], vs[2]];
                let degenerate = |a: [f32; 3], b: [f32; 3], c: [f32; 3]| {
                    let (d, e) = ([a[0] - b[0], a[1] - b[1], a[2] - b[2]], [c[0] - b[0], c[1] - b[1], c[2] - b[2]]);
                    let n = [d[1] * e[2] - d[2] * e[1], d[2] * e[0] - d[0] * e[2], d[0] * e[1] - d[1] * e[0]];
                    n[0] * n[0] + n[1] * n[1] + n[2] * n[2] < 1e-14
                };
                if degenerate(corners[1], corners[0], corners[2])
                    && degenerate(corners[2], corners[1], corners[3])
                {
                    continue;
                }
                if !corners.iter().flatten().all(|c| c.is_finite()) {
                    continue;
                }
                quads.push(Quad {
                    corners,
                    uv,
                    mirror: false,
                });
            }
            for _ in 0..3 {
                reader.u32()?; // zeroSize flags
            }
        }
        let name = reader.string()?;
        let dont_render = reader.flag()?;
        let hidden = reader.flag()?;
        if reader.flag()? {
            // cubesHidden
        }
        if reader.flag()? {
            // hideChildren
        }
        if reader.flag()? {
            // reset
        }
        let pivot = reader.vec3()?;
        let rotation = reader.vec3()?;
        raw_bones.push(RawBone {
            parent,
            name,
            dont_render: dont_render || hidden,
            // Binary pivot/rotation are already in the internal sign convention
            // (`-x, y, z` pivot and `-x, -y, z` rotation) at 16× scale for the pivot.
            pivot: [pivot[0] / 16.0, pivot[1] / 16.0, pivot[2] / 16.0],
            rotation,
            quads,
        });
    }
    let _identifier = reader.string()?;
    let tex_h = reader.f32()?.max(1.0);
    let tex_w = reader.f32()?.max(1.0);
    reader.f32()?; // visible_bounds_height
    reader.f32()?; // visible_bounds_width
    let offsets = reader.u32()?;
    for _ in 0..offsets {
        reader.f32()?;
    }
    let scale_x = reader.f32()?;
    let scale_y = reader.f32()?;

    let mut legacy_meta = None;
    if reader.flag()? {
        // `ParseLegacyYSMInfo`
        let name = reader.string()?;
        let tips = reader.string()?;
        let extra = reader.u32()?;
        for _ in 0..extra {
            reader.string()?;
        }
        let authors = reader.count()?;
        let mut author_names = Vec::with_capacity((authors as usize).min(4096));
        for _ in 0..authors {
            author_names.push(reader.string()?);
        }
        let _license = reader.string()?;
        let _free = reader.flag()?;
        legacy_meta = Some(Meta {
            name,
            tips,
            authors: author_names.join(", "),
            ..Meta::default()
        });
    }
    let scripts = reader.u32()?;
    for _ in 0..scripts {
        reader.string()?;
        reader.string()?;
    }
    let scripts = reader.u32()?;
    for _ in 0..scripts {
        reader.string()?;
    }
    let scripts = reader.u32()?;
    for _ in 0..scripts {
        reader.string()?;
    }

    // Link parents by name, mirroring `geo::parse`.
    let mut index_of = std::collections::HashMap::new();
    let mut bones = Vec::with_capacity(raw_bones.len());
    for (index, raw) in raw_bones.iter().enumerate() {
        index_of.insert(raw.name.clone(), index);
        bones.push(Bone {
            name: raw.name.clone(),
            parent: None,
            pivot: raw.pivot,
            rotation: raw.rotation,
            mirror: false,
            never_render: raw.dont_render,
            cubes: vec![Cube {
                    transform:std::sync::OnceLock::new(),
                quads: raw.quads.clone(),
                pivot: [0.0; 3],
                rotation: [0.0; 3],
            }],
            children: Vec::new(),
        });
    }
    let mut roots = Vec::new();
    for index in 0..bones.len() {
        let parent = index_of.get(raw_bones[index].parent.as_str()).copied();
        match parent {
            Some(parent) if parent != index => {
                bones[index].parent = Some(parent);
                bones[parent].children.push(index);
            }
            _ => roots.push(index),
        }
    }
    Ok(ParsedGeometry {
        model: Model {
            tex_w,
            tex_h,
            width_scale: 0.7,
            height_scale: 0.7,
            name: String::new(),
            tips: String::new(),
            authors: String::new(),
            bones,
            roots,
            uses_mirror: false,
            bone_lookup: std::sync::OnceLock::new(),
        },
        scale_x,
        scale_y,
        legacy_meta,
    })
}

/// Reads the texture section (`ParseTextureFiles`).
fn parse_texture_files(
    reader: &mut Reader<'_>,
    textures: &mut Vec<Texture>,
    format: u32,
) -> Result<(), String> {
    let count = reader.u32()?;
    for _ in 0..count {
        let name = reader.string()?;
        reader.string()?; // hash
        let data = reader.bytes()?;
        let width = reader.u32()?;
        let height = reader.u32()?;
        let image_format = reader.u32()?;
        // Formats up to 20 end the entry after the image format; the frame
        // count and the sub-texture list appear later (24 already has them).
        let mut frames = 0u32;
        let subs = if format > 20 {
            frames = reader.u32()?;
            reader.u32()?
        } else {
            0
        };
        let _ = frames;
        for _ in 0..subs {
            let _specular_type = reader.u32()?;
            parse_special_image(reader)?;
            reader.u32()?;
            reader.u32()?;
            reader.u32()?;
            reader.u32()?;
        }
        // Format 0 carries the raw RGBA8 pixels (top-left, row major) instead
        // of an encoded image file; PNG (2) and WebP (4) are the encoded ones.
        if name.is_empty() {
            log::warn!("ysm: texture with empty name (format {image_format})");
            continue;
        }
        let (png, rgba) = match image_format {
            0 => {
                if width == 0 || height == 0 || width > 2048 || height > 2048 {
                    log::warn!("ysm: raw texture {name} has unsupported dimensions {width}x{height}");
                    continue;
                }
                let expected_raw = width as usize * height as usize * 4;
                if data.len() != expected_raw {
                    log::warn!(
                        "ysm: texture {name} raw RGBA holds {} bytes, expected {expected_raw}",
                        data.len()
                    );
                    continue;
                }
                (Vec::new(), Some(data.to_vec()))
            }
            2 | 4 => (data.to_vec(), None),
            _ => {
                log::warn!("ysm: texture {name} has unsupported format {image_format}");
                continue;
            }
        };
        textures.push(Texture {
            name,
            png,
            width,
            height,
            rgba,
            decode_failed:false,
        });
    }
    Ok(())
}

/// Reads the trailing `ysm.json` metadata (`ParseYSMJson`).
fn parse_ysm_json(reader: &mut Reader<'_>, format: u32) -> Result<Meta, String> {
    let mut meta = Meta::default();
    reader.string()?; // sha256
    let is_new = reader.flag()?;
    if is_new {
        if format <= 15 {
            reader.u32()?;
        }
        meta.name = reader.string()?;
        meta.tips = reader.string()?;
        reader.string()?; // license type
        reader.string()?; // license desc
        let authors = reader.u32()?;
        if authors > 10_000 {
            return Err(format!("V3 ysm.json has an implausible author count {authors}"));
        }
        let mut names = Vec::new();
        for _ in 0..authors {
            reader.string()?; // author name
            reader.string()?; // role
            let contacts = reader.u32()?;
            if contacts > 10_000 {
                return Err(format!("V3 ysm.json author has an implausible contact count {contacts}"));
            }
            for _ in 0..contacts {
                reader.string()?;
                reader.string()?;
            }
            reader.string()?; // comment
            names.push(String::new());
        }
        let _ = names;
        let links = reader.u32()?;
        if links > 10_000 {
            return Err(format!("V3 ysm.json has an implausible link count {links}"));
        }
        for _ in 0..links {
            reader.string()?;
            reader.string()?;
        }
    }
    // Matches YSMBinaryDeserializer.parseYSMJson: an old (isNewVersionYsm == 0)
    // format <= 15 payload ends here; newer formats always carry properties.
    if !is_new && format <= 15 {
        return Ok(meta);
    }
    meta.width_scale = reader.f32()?;
    meta.height_scale = reader.f32()?;
    let extra = reader.u32()?;
    if extra > 100_000 {
        return Err(format!("V3 ysm.json has an implausible extra animation count {extra}"));
    }
    for _ in 0..extra {
        meta.roulette.entries.push(RouletteEntry {
            key: reader.string()?,
            label: reader.string()?,
        });
    }
    if format > 9 {
        let buttons = reader.u32()?;
        if buttons > 10_000 {
            return Err(format!("V3 ysm.json has an implausible button count {buttons}"));
        }
        for _ in 0..buttons {
            let id = reader.string()?;
            let name = reader.string()?;
            // Layout (YSMBinaryDeserializer.java 575-612 / YSMParserV3.cs):
            // id, name, buttonPadding (varint), configurationFormsCount.
            let _button_padding = reader.u32()?;
            let form_count = reader.u32()?;
            if form_count > 10_000 {
                return Err(format!("V3 ysm.json button {id} has an implausible form count {form_count}"));
            }
            let mut forms = Vec::new();
            for _ in 0..form_count {
                let kind = reader.string()?;
                let title = reader.string()?;
                let description = reader.string()?;
                let value = reader.string()?;
                let step = reader.f32()?;
                let min = reader.f32()?;
                let max = reader.f32()?;
                let label_count = reader.u32()?;
                if label_count > 50_000 {
                    return Err(format!("V3 ysm.json button {id} has an implausible label count {label_count}"));
                }
                let mut labels = Vec::new();
                for _ in 0..label_count {
                    labels.push((reader.string()?, reader.string()?));
                }
                forms.push(RouletteForm {
                    kind,
                    title,
                    description,
                    value,
                    step,
                    min,
                    max,
                    labels,
                });
            }
            meta.roulette.buttons.push(RouletteButton {
                id,
                name,
                sound: String::new(),
                forms,
            });
        }
        let classify_count = reader.u32()?;
        if classify_count > 10_000 {
            return Err(format!("V3 ysm.json has an implausible classify count {classify_count}"));
        }
        for _ in 0..classify_count {
            let id = reader.string()?;
            let entry_count = reader.u32()?;
            if entry_count > 100_000 {
                return Err(format!("V3 ysm.json classify {id} has an implausible entry count {entry_count}"));
            }
            let mut entries = Vec::new();
            for _ in 0..entry_count {
                entries.push(RouletteEntry {
                    key: reader.string()?,
                    label: reader.string()?,
                });
            }
            meta.roulette.classify.push(RouletteClassify { id, entries });
        }
    }
    meta.default_texture = reader.string()?;
    reader.string()?; // preview_animation
    meta.free = reader.flag()?;
    if format > 4 {
        reader.flag()?; // render_layers_first
    }
    if format >= 15 {
        reader.flag()?; // all_cutout
        reader.flag()?; // disable_preview_rotation
    }
    if format > 15 {
        reader.flag()?; // gui_no_lighting
        if format >= 32 {
            reader.flag()?; // merge_multiline_expr
        }
        reader.string()?; // gui_foreground
        reader.string()?; // gui_background
        let avatars = reader.u32()?;
        if avatars > 10_000 {
            return Err(format!("V3 ysm.json has an implausible avatar count {avatars}"));
        }
        for _ in 0..avatars {
            reader.string()?; // name
            reader.bytes()?;
            reader.u32()?; // width
            reader.u32()?; // height
            reader.u32()?; // image format
            reader.u32()?; // frame count
        }
    }
    if format <= 15 {
        // The C++ reader stops here for legacy formats; the background section follows
        // only in modern ones.
        return Ok(meta);
    }
    // Background images are the final section in modern containers, but some
    // old writers (e.g. format 20) append a short unknown trailer after the
    // avatars instead. Parse the section on a probe reader with sanity limits
    // and ignore the trailing bytes when they do not decode as backgrounds.
    if reader.pos < reader.data.len() {
        let mut probe = Reader {
            data: reader.data,
            pos: reader.pos,
        };
        let decoded = (|| -> Option<usize> {
            let count = probe.u32().ok()?;
            if count > 64 {
                return None;
            }
            for _ in 0..count {
                let name = probe.string().ok()?;
                if name.len() > 512 {
                    return None;
                }
                let data_len = probe.u32().ok()? as usize;
                if data_len > probe.data.len() - probe.pos {
                    return None;
                }
                probe.pos += data_len;
                let width = probe.u32().ok()?;
                let height = probe.u32().ok()?;
                let image_format = probe.u32().ok()?;
                let frames = probe.u32().ok()?;
                if width > 16384 || height > 16384 || image_format > 8 || frames > 4096 {
                    return None;
                }
            }
            Some(probe.pos)
        })();
        match decoded {
            Some(end) => reader.pos = end,
            None => reader.pos = reader.data.len(), // unknown trailer: skip it
        }
    }
    Ok(meta)
}

/// `GetAnimationModelName` with the new-version table.
fn animation_model_name(model_id: u32) -> String {
    const NAMES: [&str; 14] = [
        "unknown",
        "main",
        "arm",
        "extra",
        "tac",
        "arrow",
        "carryon",
        "parcool",
        "swem",
        "slashblade",
        "tlm",
        "fp.arm",
        "immersive_melodies",
        "iss",
    ];
    NAMES
        .get(model_id as usize)
        .filter(|_| model_id > 0)
        .map(|name| (*name).to_owned())
        .unwrap_or_else(|| format!("unk_{model_id}"))
}

/// Skips the sound/function/language sections that precede the sub entities.
fn skip_leading_files(reader: &mut Reader<'_>, format: u32) -> Result<(), String> {
    // ParseSoundFiles
    let count = reader.u32()?;
    for _ in 0..count {
        reader.string()?; // name
        if format > 15 {
            reader.string()?; // hash
        }
        reader.bytes()?;
    }
    // ParseFunctionFiles
    let count = reader.u32()?;
    for _ in 0..count {
        reader.string()?; // name
        reader.string()?; // hash
        reader.bytes()?;
    }
    // ParseLanguageFiles
    let count = reader.u32()?;
    for _ in 0..count {
        reader.string()?; // name
        reader.string()?; // hash
        let nodes = reader.u32()?;
        for _ in 0..nodes {
            reader.string()?; // key
            reader.string()?; // value
        }
    }
    Ok(())
}

/// One sub entity of the modern container (vehicles/projectiles).
struct SubEntity {
    names: Vec<String>,
    textures: Vec<Texture>,
    anim: Option<AnimFile>,
}

/// Reads one sub entity (`parseSubEntity`, format > 26).
fn parse_sub_entity(reader: &mut Reader<'_>, format: u32) -> Result<SubEntity, String> {
    // Format <= 26 carries the sub-module name in the header; newer formats name
    // each sub model in a footer loop after the geometry.
    let header_name = if format <= 26 {
        let name = reader.string()?;
        Some(name)
    } else {
        None
    };
    let mut anim = None;
    if reader.flag()? {
        anim = Some(parse_animations(reader, format)?);
    }
    // Formats 16-25 sometimes carry no sub-controller section (e.g. format 20
    // goes straight to the basic texture). The flag is a varint bool (0/1); a
    // larger value means the section is absent and the value is really the
    // length of the basic texture hash string, so rewind in that case.
    let at = reader.pos;
    match reader.u32()? {
        1 => {
            reader.string()?; // controller hash
            skip_controllers(reader, format)?;
        }
        0 => {}
        _ => reader.pos = at,
    }
    let mut textures = Vec::new();
    let basic = parse_special_image(reader)?;
    let width = reader.u32()?;
    let height = reader.u32()?;
    let image_format = reader.u32()?;
    // Formats up to 20 stop after the uv width/height/format triple; the
    // frame count and the sub-texture list appear later (24 already has them).
    if format > 20 {
        reader.u32()?; // frames
        let subs = reader.u32()?;
        for _ in 0..subs {
            let _specular_type = reader.u32()?;
            parse_special_image(reader)?;
            reader.u32()?;
            reader.u32()?;
            reader.u32()?;
            reader.u32()?;
        }
    }
    if !basic.is_empty() && usable_basic_image(image_format, basic, width, height) {
        let (png, rgba) = if image_format == 0 {
            (Vec::new(), Some(basic.to_vec()))
        } else {
            (basic.to_vec(), None)
        };
        textures.push(Texture {
            name: String::new(), // filled in by the caller per sub-model name
            png,
            width,
            height,
            rgba,
            decode_failed:false,
        });
    }
    parse_models(reader, format)?;
    let names = match header_name {
        Some(name) => vec![name],
        None => {
            let count = reader.count()?;
            let mut names = Vec::with_capacity((count as usize).min(4096));
            for _ in 0..count {
                let mut name = reader.string()?;
                if let Some(at) = name.find(':') {
                    if name[..at].ends_with("minecraft") {
                        name = name[at + 1..].to_owned();
                    }
                }
                names.push(name);
            }
            names
        }
    };
    Ok(SubEntity {
        names,
        textures,
        anim,
    })
}

/// Whether the sub-entity basic texture blob is usable: PNG (2) and WebP (4)
/// are encoded images; format 0 is raw RGBA whose size must match the header.
fn usable_basic_image(image_format: u32, basic: &[u8], width: u32, height: u32) -> bool {
    match image_format {
        0 => width > 0 && height > 0 && width <= 2048 && height <= 2048
            && basic.len() == width as usize * height as usize * 4,
        2 | 4 => true,
        _ => false,
    }
}

/// `GetAnimationModelName` with the old-version table (YSM 1.x era).
fn animation_model_name_legacy(model_id: u32) -> String {
    const NAMES: [&str; 14] = [
        "unknown",
        "main",
        "arm",
        "extra",
        "tac",
        "arrow",
        "carryon",
        "parcool",
        "swem",
        "slashblade",
        "tlm",
        "fp_arm",
        "immersive_melodies",
        "irons_spell_books",
    ];
    NAMES
        .get(model_id as usize)
        .filter(|_| model_id > 0)
        .map(|name| (*name).to_owned())
        .unwrap_or_else(|| format!("unk_{model_id}"))
}

/// Reads the animation-controller section of a legacy container: format <= 15 names every
/// controller `controller` and guards it with a presence flag instead of a name hash pair.
fn parse_controllers_legacy(reader: &mut Reader<'_>, format: u32) -> Result<ControllerFile, String> {
    let count = reader.u32()?;
    let mut file = ControllerFile::default();
    for _ in 0..count {
        if format <= 15 {
            if !reader.flag()? {
                continue;
            }
        } else {
            let _name = reader.string()?;
            let _hash = reader.string()?;
        }
        parse_controllers_body(reader, format, &mut file)?;
    }
    Ok(file)
}

/// Reads one animation-controller body shared by the modern and legacy layouts.
/// A state lists its animations as `(name, condition)` pairs; the condition is
/// kept out of the animation list (YSM plays the animation for the state).
fn parse_controllers_body(
    reader: &mut Reader<'_>,
    format: u32,
    file: &mut ControllerFile,
) -> Result<(), String> {
    let count = reader.u32()?;
    for _ in 0..count {
        let controller_name = reader.string()?;
        let mut initial_state = reader.string()?;
        let states = reader.count()?;
        let mut list = Vec::with_capacity((states as usize).min(4096));
        for _ in 0..states {
            let state_name = reader.string()?;
            let animations = reader.count()?;
            let mut names = Vec::with_capacity((animations as usize).min(4096));
            for _ in 0..animations {
                let name = reader.string()?;
                let condition = reader.string()?;
                if !name.is_empty() {
                    names.push(StateAnimation::build(
                        name,
                        if condition.trim().is_empty() {
                            None
                        } else {
                            Some(condition)
                        },
                    ));
                }
            }
            let transitions = reader.count()?;
            let mut edges = Vec::with_capacity((transitions as usize).min(4096));
            for _ in 0..transitions {
                let to = reader.string()?;
                let condition = reader.string()?;
                edges.push(Transition::build(to, condition));
            }
            let on_entry_count = reader.count()?;
            let mut on_entry = Vec::with_capacity((on_entry_count as usize).min(4096));
            for _ in 0..on_entry_count {
                on_entry.push(reader.string()?);
            }
            let on_exit_count = reader.count()?;
            let mut on_exit = Vec::with_capacity((on_exit_count as usize).min(4096));
            for _ in 0..on_exit_count {
                on_exit.push(reader.string()?);
            }
            let blend_transition = if reader.flag()? {
                f64::from(reader.f32()?)
            } else {
                let blend_transitions = reader.u32()?;
                for _ in 0..blend_transitions {
                    reader.f32()?;
                    reader.f32()?;
                }
                0.0
            };
            if reader.flag()? {
                // blend_via_shortest_path
            }
            if format > 26 {
                let sounds = reader.u32()?;
                for _ in 0..sounds {
                    reader.string()?;
                }
            }
            list.push(State {
                name: state_name,
                animations: names,
                transitions: edges,
                blend_transition,
                on_entry,
                on_exit,
            });
        }
        if initial_state.is_empty() || !list.iter().any(|state| state.name == initial_state) {
            initial_state = list
                .first()
                .map(|state| state.name.clone())
                .unwrap_or_else(|| "default".into());
        }
        file.controllers.push(Controller {
            name: controller_name,
            initial_state,
            states: list,
        });
    }
    Ok(())
}

/// Decodes a legacy texture entry: raw RGBA pixels with a width/height pair.
fn legacy_texture(
    reader: &mut Reader<'_>,
    name: &str,
    textures: &mut Vec<Texture>,
) -> Result<(), String> {
    let data = reader.bytes()?;
    let width = reader.u32()?;
    let height = reader.u32()?;
    if width == 0 || height == 0 || width > 2048 || height > 2048 {
        log::warn!("ysm: legacy texture {name} has unsupported dimensions {width}x{height}");
        return Ok(());
    }
    let expected = width as usize * height as usize * 4;
    if data.len() != expected {
        return Err(format!(
            "legacy texture {name} is {} bytes, expected {expected}",
            data.len()
        ));
    }
    textures.push(Texture {
        name: name.to_owned(),
        png: Vec::new(),
        width,
        height,
        rgba: Some(data.to_vec()),
        decode_failed:false,
    });
    Ok(())
}

fn legacy_model_name(model_id: u32) -> Result<&'static str, String> {
    match model_id {
        1 => Ok("main"),
        2 => Ok("arm"),
        3 => Ok("arrow"),
        other => Err(format!("legacy model id {other} is unknown")),
    }
}

/// Parses a format <= 15 payload (`deserializeLegacyV1` / `deserializeLegacyV15`).
fn parse_legacy(reader: &mut Reader<'_>, format: u32) -> Result<V3Content, String> {
    let mut textures: Vec<Texture> = Vec::new();
    let mut models: Vec<(String, Model)> = Vec::new();
    let mut anims: Vec<(String, AnimFile)> = Vec::new();
    let mut controllers = ControllerFile::default();
    let mut meta = Meta::default();

    let features = reader.u32()?;
    for _ in 0..features {
        reader.u32()?;
    }

    let model_count = reader.u32()?;
    for _ in 0..model_count {
        let model_id = reader.u32()?;
        if !reader.flag()? {
            continue;
        }
        let parsed = parse_models(reader, format)?;
        let name = legacy_model_name(model_id)?;
        if name == "main" {
            models.push((name.to_owned(), parsed.model));
            if let Some(legacy) = parsed.legacy_meta {
                meta = merge_meta(meta, legacy);
            }
        }
    }

    let animation_count = reader.u32()?;
    for _ in 0..animation_count {
        let model_id = reader.u32()?;
        if !reader.flag()? {
            continue;
        }
        let anim = parse_animations(reader, format)?;
        anims.push((animation_model_name_legacy(model_id), anim));
    }

    if format > 9 {
        controllers = parse_controllers_legacy(reader, format)?;
        let table = reader.u32()?;
        for _ in 0..table {
            reader.string()?;
            reader.string()?;
        }
    }

    let texture_count = reader.u32()?;
    for _ in 0..texture_count {
        let mut name = reader.string()?;
        if name == "/ARROW\\" {
            name = "arrow".to_owned();
        }
        if format < 4 && reader.u32()? != 1 {
            return Err("legacy V1 texture flag is not 1".into());
        }
        legacy_texture(reader, &name, &mut textures)?;
        if format >= 4 {
            let subs = reader.u32()?;
            for _ in 0..subs {
                let _specular_type = reader.u32()?;
                reader.bytes()?;
                reader.u32()?;
                reader.u32()?;
            }
        }
    }

    if format > 9 {
        let sounds = reader.u32()?;
        for _ in 0..sounds {
            reader.string()?;
            reader.bytes()?;
        }
        let table = reader.u32()?;
        for _ in 0..table {
            reader.string()?;
            reader.string()?;
        }
    }

    // Extra textures exist only in the V15 layout (format >= 4); V1 goes
    // straight from the texture list to the three hash tables.
    if format >= 4 {
        let extra_textures = reader.u32()?;
        for _ in 0..extra_textures {
            let _name = reader.string()?;
            let data = reader.bytes()?;
            let w = reader.u32()?;
            let h = reader.u32()?;
            let _ = (data, w, h);
        }
    }

    let table = reader.u32()?;
    for _ in 0..table {
        reader.u32()?; // model id
        reader.string()?; // hash
    }
    let table = reader.u32()?;
    for _ in 0..table {
        reader.u32()?; // anim id
        reader.string()?; // hash
    }
    let table = reader.u32()?;
    for _ in 0..table {
        reader.string()?; // texture name
        reader.string()?; // hash
        if format >= 4 {
            let subs = reader.u32()?;
            for _ in 0..subs {
                reader.u32()?; // specular type
                reader.string()?; // hash
            }
        }
    }

    if format >= 4 {
        meta = merge_meta(meta, parse_ysm_json(reader, format)?);
    }

    Ok(V3Content {
        meta,
        models,
        anims,
        controllers,
        textures,
    })
}

/// The full parsed content of a V3 container.
pub struct V3Content {
    pub meta: Meta,
    pub models: Vec<(String, Model)>,
    pub anims: Vec<(String, AnimFile)>,
    pub controllers: ControllerFile,
    pub textures: Vec<Texture>,
}

/// Tags a parse error with the stage it happened in.
fn stage<T>(name: &str, result: Result<T, String>) -> Result<T, String> {
    result.map_err(|error| format!("[{name}] {error}"))
}

/// Parses the decrypted V3 payload; the format version is its first dword.
pub fn parse(plain: &[u8]) -> Result<V3Content, String> {
    let mut reader = Reader::new(plain);
    let format = reader.dword()?;
    if format <= 15 {
        return parse_legacy(&mut reader, format);
    }

    let mut textures: Vec<Texture> = Vec::new();
    let mut models: Vec<(String, Model)> = Vec::new();
    let mut anims: Vec<(String, AnimFile)> = Vec::new();
    let mut controller_file = ControllerFile::default();
    let mut meta = Meta::default();

    // Sound, function and language files precede the sub entities at every
    // modern format (`deserializeModern` calls the three parsers unconditionally).
    skip_leading_files(&mut reader, format)?;

    if format < 26 {
        let sub_entities = reader.u32()?;
        for _ in 0..sub_entities {
            stage("sub-entities", parse_sub_entity(&mut reader, format))?;
        }
        reader.u32()?; // footer flag
    } else {
        let vehicles = reader.u32()?;
        for _ in 0..vehicles {
            stage("vehicles", parse_sub_entity(&mut reader, format))?;
        }
        let projectiles = reader.u32()?;
        for _ in 0..projectiles {
            stage("projectiles", parse_sub_entity(&mut reader, format))?;
        }
    }

        // After the footer a varint bool says whether global animations follow
        // (formats with a flag), but formats up to 20 go straight to the group
        // count. Values above 1 can only be the group count itself, so rewind.
        let at = reader.pos;
        let marker = reader.u32()?;
        // Two layouts exist in the wild: `[flag][count][modelId]...` (the
        // reference parser) and `[count][modelId]...` with no flag (some old
        // writers). They only collide when the first varint is 1. Every
        // animation group starts with modelId + sha256, so peek the varint at
        // +2: a small model id there means the flagged layout.
        let has_anims = marker != 0;
        let global_anims = if marker == 1
            && at + 2 < reader.data.len()
            && (1..=13).contains(&reader.data[at + 2])
        {
            reader.u32()?
        } else if marker == 1 {
            1
        } else {
            marker
        };
        if has_anims {
            for _ in 0..global_anims {
                let model_id = reader.u32()?;
                let anim = stage("global-anims", parse_animations(&mut reader, format))?;
                anims.push((animation_model_name(model_id), anim));
            }
            let controllers = reader.u32()?;
            for _ in 0..controllers {
                if format <= 15 {
                    reader.u32()?;
                } else {
                    reader.string()?; // name
                    reader.string()?; // hash
                }
                let parsed = stage("controllers", parse_controllers(&mut reader, format))?;
                controller_file.controllers.extend(parsed.controllers);
            }
            stage("textures", parse_texture_files(&mut reader, &mut textures, format))?;
            let model_count = reader.u32()?;
            for _ in 0..model_count {
                let model_id = reader.u32()?;
                let parsed = stage("models", parse_models(&mut reader, format))?;
                let name = match model_id {
                    1 => "main",
                    2 => "arm",
                    other => {
                        return Err(format!(
                            "V3 model id {other} is unknown near byte {}",
                            reader.pos
                        ))
                    }
                };
                models.push((name.to_owned(), parsed.model));
                if let Some(legacy) = parsed.legacy_meta {
                    if meta.name.is_empty() {
                        meta = legacy;
                    }
                }
            }
            meta = merge_meta(meta, stage("ysm-json", parse_ysm_json(&mut reader, format))?);
        } else {
            meta = stage("ysm-json", parse_ysm_json(&mut reader, format))?;
        }

    Ok(V3Content {
        meta,
        models,
        anims,
        controllers: controller_file,
        textures,
    })
}

fn merge_meta(mut base: Meta, newer: Meta) -> Meta {
    if !newer.name.is_empty() {
        base.name = newer.name;
    }
    if !newer.tips.is_empty() {
        base.tips = newer.tips;
    }
    if !newer.authors.is_empty() {
        base.authors = newer.authors;
    }
    if newer.width_scale > 0.0 {
        base.width_scale = newer.width_scale;
    }
    if newer.height_scale > 0.0 {
        base.height_scale = newer.height_scale;
    }
    if !newer.default_texture.is_empty() {
        base.default_texture = newer.default_texture;
    }
    if !newer.roulette.is_empty() {
        base.roulette = newer.roulette;
    }
    base.free = newer.free;
    base
}


#[cfg(test)]
mod bounded_reader_tests {
    use super::{Reader, usable_basic_image};

    #[test]
    fn rejects_impossible_record_counts_before_reserving() {
        let mut reader = Reader::new(&[0xff, 0xff, 0xff, 0xff, 0x0f]);
        assert!(reader.count().is_err());
    }

    #[test]
    fn rejects_truncated_u32_and_overflowing_varints() {
        let mut reader = Reader::new(&[0x80, 0x80, 0x80, 0x80, 0x10]);
        assert!(reader.u32().is_err());
        let mut reader = Reader::new(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02]);
        assert!(reader.varint().is_err());
    }

    #[test]
    fn raw_image_dimensions_are_bounded() {
        assert!(!usable_basic_image(0, &[], u32::MAX, u32::MAX));
        assert!(!usable_basic_image(0, &[], 0, 0));
        assert!(usable_basic_image(0, &[0; 4], 1, 1));
    }

    #[test]
    fn accepts_plausible_count() {
        let mut reader = Reader::new(&[2, 0, 0]);
        assert_eq!(reader.count().unwrap(), 2);
    }
}
