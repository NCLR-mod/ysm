//! YSGP2 (container v4) content conversion: the protobuf model schema of YSM 2.x
//! (`mixel/character`) into the structures the V1/V2/V3 paths share.
//!
//! Container layer: `crypto::read_v4` already decodes the chunk payloads. This
//! module parses the `manifest` chunk (Proto3 `Manifest`), the `blob-N` chunks it
//! references (`ModelData` — `GeoModel` with a struct_pb baked-cube blob — and
//! `AnimationFile`), and converts them to [`geo::Model`], [`anim::AnimFile`] and
//! textures. Field numbers follow the schema snapshots in
//! `YesSteveModel/src/main/proto`; the cube semantics follow `GeoBuilder.java`:
//! every cube is a list of baked quads in model space (blocks, x mirrored, cube
//! rotations pre-applied around the bone pivot), 4 corners and 4 normalized UVs
//! each, west/east/north/south/up/down in order where the exporter had them.

use crate::anim::{Animation, AnimFile, BoneAnim, Channel, Easing, Frame, ValueSource};
use crate::geo::{Bone, Cube, Model, Quad};
use crate::molang;
use crate::model::Texture;
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Minimal protobuf wire reader (proto3; the schemas only need these kinds).
// ---------------------------------------------------------------------------

struct Reader<'a> {
    data: &'a [u8],
    pub pos: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Wire {
    Varint,
    I64,
    Len,
    I32,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn done(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn varint(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let byte = *self
                .data
                .get(self.pos)
                .ok_or("protobuf ends inside a varint")?;
            self.pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
            if shift > 63 {
                return Err("protobuf varint too long".into());
            }
        }
    }

    fn tag(&mut self) -> Result<(u32, Wire), String> {
        let key = self.varint()?;
        let field = (key >> 3) as u32;
        let wire = match key & 7 {
            0 => Wire::Varint,
            1 => Wire::I64,
            2 => Wire::Len,
            5 => Wire::I32,
            _ => return Err("unsupported protobuf wire kind".into()),
        };
        Ok((field, wire))
    }

    fn skip(&mut self, wire: Wire) -> Result<(), String> {
        match wire {
            Wire::Varint => {
                self.varint()?;
            }
            Wire::I64 => {
                if self.data.len() - self.pos < 8 {
                    return Err("protobuf i64 out of bounds".into());
                }
                self.pos += 8;
            }
            Wire::I32 => {
                if self.data.len() - self.pos < 4 {
                    return Err("protobuf i32 out of bounds".into());
                }
                self.pos += 4;
            }
            Wire::Len => {
                let len = self.varint()? as usize;
                if self.data.len() - self.pos < len {
                    return Err("protobuf length-delimited field out of bounds".into());
                }
                self.pos += len;
            }
        }
        Ok(())
    }

    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let len = self.varint()? as usize;
        if self.data.len() - self.pos < len {
            #[cfg(feature = "wire_debug")]
            eprintln!(
                "bytes OOB: pos={} len={} total={} head={:02x?}",
                self.pos,
                len,
                self.data.len(),
                &self.data[self.pos.saturating_sub(4)..self.data.len().min(self.pos + 8)]
            );
            return Err("protobuf bytes field out of bounds".into());
        }
        let out = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(out)
    }

    fn string(&mut self) -> Result<String, String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| "protobuf string is not UTF-8".into())
    }

    fn f32(&mut self) -> Result<f32, String> {
        if self.data.len() - self.pos < 4 {
            return Err("protobuf float out of bounds".into());
        }
        let out = f32::from_le_bytes(self.data[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(out)
    }
}

/// Reads a `repeated float` payload: either packed floats or one float.
/// `payload` is the field's value bytes as `Fields` returned them — already
/// unwrapped, so packed mode parses the content directly.
fn floats(payload: &[u8], wire: Wire) -> Result<Vec<f32>, String> {
    match wire {
        Wire::Len => {
            let mut out = Vec::with_capacity(payload.len() / 4);
            for chunk in payload.chunks_exact(4) {
                out.push(f32::from_le_bytes(chunk.try_into().unwrap()));
            }
            Ok(out)
        }
        Wire::I32 => Ok(vec![f32::from_le_bytes(
            payload.try_into().map_err(|_| "bad float".to_string())?,
        )]),
        _ => Err("float field with scalar wire kind".into()),
    }
}

/// Reads a `repeated uint32` payload: packed varints or one scalar.
fn u32s(payload: &[u8], wire: Wire) -> Result<Vec<u32>, String> {
    match wire {
        Wire::Len => {
            let mut inner = Reader {
                data: payload,
                pos: 0,
            };
            let mut out = Vec::new();
            while !inner.done() {
                out.push(inner.varint()? as u32);
            }
            Ok(out)
        }
        Wire::Varint => Ok(vec![Reader::new(payload).varint()? as u32]),
        _ => Err("uint32 field with scalar wire kind".into()),
    }
}

/// Iterates a message's fields, recursing through nested messages with a stack
/// of readers so each field handler sees its own sub-message bounds.
struct Fields<'a> {
    stack: Vec<Reader<'a>>,
}

impl<'a> Fields<'a> {
    fn new(data: &'a [u8]) -> Self {
        #[cfg(feature = "wire_debug")]
        eprintln!("Fields::new {:02x?} ({})", &data[..data.len().min(12)], data.len());
        Self {
            stack: vec![Reader::new(data)],
        }
    }

    /// Returns `(field, wire, value bytes)` of the next field. For
    /// length-delimited fields the bytes are the payload; for scalars they are
    /// the raw encoded value, readable with `Reader`.
    fn next(&mut self) -> Option<Result<(u32, Wire, &'a [u8]), String>> {
        while let Some(top) = self.stack.last_mut() {
            if top.done() {
                self.stack.pop();
                continue;
            }
            let read = |top: &mut Reader<'a>| -> Result<(u32, Wire, &'a [u8]), String> {
                let (field, wire) = top.tag()?;
                let payload = match wire {
                    Wire::Len => top.bytes()?,
                    _ => {
                        let value_start = top.pos;
                        top.skip(wire)?;
                        &top.data[value_start..top.pos]
                    }
                };
                Ok((field, wire, payload))
            };
            match read(top) {
                Ok(result) => return Some(Ok(result)),
                Err(error) => return Some(Err(error)),
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Manifest.
// ---------------------------------------------------------------------------

pub struct ImageRef {
    blob_id: u32,
    format: String,
}

pub struct RenderTargetInfo {
    kind: u32,
    blob_id: u32,
    textures: Vec<(String, ImageRef)>,
}

pub struct ManifestInfo {
    pub render_targets: Vec<RenderTargetInfo>,
    pub display: Option<String>,
}

fn varint_u64(data: &[u8]) -> Result<u64, String> {
    Reader::new(data).varint()
}

pub fn parse_manifest(data: &[u8]) -> Result<ManifestInfo, String> {
    let mut out = ManifestInfo {
        render_targets: Vec::new(),
        display: None,
    };
    let mut fields = Fields::new(data);
    while let Some(Ok((field, _wire, payload))) = fields.next() {
        match field {
            // render_targets
            1 => {
                let mut target = RenderTargetInfo {
                    kind: 0,
                    blob_id: 0,
                    textures: Vec::new(),
                };
                let mut inner = Fields::new(payload);
                while let Some(Ok((f, _w, p))) = inner.next() {
                    match f {
                        2 => target.kind = varint_u64(p)? as u32,
                        4 => target.blob_id = varint_u64(p)? as u32,
                        // textures map entries
                        5 => {
                            let (name, set) = map_entry(p)?;
                            let mut image = ImageRef {
                                blob_id: 0,
                                format: String::new(),
                            };
                            let mut set_fields = Fields::new(set);
                            while let Some(Ok((sf, _sw, sp))) = set_fields.next() {
                                #[cfg(feature = "wire_debug")]
                                eprintln!("  pbr field {sf} len={}", sp.len());
                                if sf == 1 {
                                    let mut image_fields = Fields::new(sp);
                                    while let Some(Ok((imf, _imw, imp))) = image_fields.next() {
                                        match imf {
                                            1 => image.blob_id = varint_u64(imp)? as u32,
                                            2 => image.format = String::from_utf8(imp.to_vec()).map_err(|_| "image format is not UTF-8".to_string())?,
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            target.textures.push((name, image));
                        }
                        _ => {}
                    }
                }
                out.render_targets.push(target);
            }
            // info
            3 => {
                let mut info_fields = Fields::new(payload);
                while let Some(Ok((f, _w, p))) = info_fields.next() {
                    if f == 4 {
                        let mut meta_fields = Fields::new(p);
                        while let Some(Ok((mf, _mw, mp))) = meta_fields.next() {
                            if mf == 1 {
                                out.display = Some(String::from_utf8(mp.to_vec()).map_err(|_| "metadata name is not UTF-8".to_string())?);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Decodes a `map<K, V>` entry message: field 1 is the key, field 2 the value.
fn map_entry<'a>(data: &'a [u8]) -> Result<(String, &'a [u8]), String> {
    #[cfg(feature = "wire_debug")]
    eprintln!("map_entry: {:02x?}", &data[..data.len().min(16)]);
    let mut key = String::new();
    let mut value: &[u8] = &[];
    let mut fields = Fields::new(data);
    while let Some(Ok((field, _wire, payload))) = fields.next() {
        match field {
            // The map entry's key payload is already the raw UTF-8 bytes.
            1 => key = String::from_utf8(payload.to_vec()).map_err(|_| "map key is not UTF-8".to_string())?,
            2 => value = payload,
            _ => {}
        }
    }
    Ok((key, value))
}

// ---------------------------------------------------------------------------
// ModelData: geo_models + animation_files.
// ---------------------------------------------------------------------------

pub fn parse_model_data(data: &[u8]) -> Result<(Vec<(String, Vec<u8>)>, Vec<(String, Vec<u8>)>), String> {
    let mut geo_models = Vec::new();
    let mut animation_files = Vec::new();
    let mut fields = Fields::new(data);
    while let Some(Ok((field, _wire, payload))) = fields.next() {
        match field {
            1 => {
                let (name, blob) = map_entry(payload)?;
                geo_models.push((name, blob.to_vec()));
            }
            2 => {
                let (name, blob) = map_entry(payload)?;
                animation_files.push((name, blob.to_vec()));
            }
            _ => {}
        }
    }
    Ok((geo_models, animation_files))
}

// ---------------------------------------------------------------------------
// GeoModel → geo::Model.
// ---------------------------------------------------------------------------

pub struct RawBone {
    name: String,
    parent: Option<String>,
    pivot: [f32; 3],
    rotation: [f32; 3],
    cube_count: usize,
}

pub struct RawGeoModel {
    pub bones: Vec<RawBone>,
    pub tex_w: f32,
    pub tex_h: f32,
    pub cubes: Vec<u8>,
}

pub fn parse_geo_model(data: &[u8]) -> Result<RawGeoModel, String> {
    let mut bones = Vec::new();
    let mut tex_w = 0.0f32;
    let mut tex_h = 0.0f32;
    let mut cubes: &[u8] = &[];
    let mut fields = Fields::new(data);
    while let Some(Ok((field, wire, payload))) = fields.next() {
        match field {
            1 => {
                let mut bone = RawBone {
                    name: String::new(),
                    parent: None,
                    pivot: [0.0; 3],
                    rotation: [0.0; 3],
                    cube_count: 0,
                };
                let mut bone_fields = Fields::new(payload);
                while let Some(Ok((bf, bw, bp))) = bone_fields.next() {
                    match bf {
                        1 => bone.name = String::from_utf8(bp.to_vec()).map_err(|_| "bone name is not UTF-8".to_string())?,
                        2 => bone.parent = Some(String::from_utf8(bp.to_vec()).map_err(|_| "bone parent is not UTF-8".to_string())?),
                        3 => {
                            let values = floats(bp, bw)?;
                            for (axis, value) in values.into_iter().take(3).enumerate() {
                                bone.pivot[axis] = value;
                            }
                        }
                        4 => {
                            let values = floats(bp, bw)?;
                            for (axis, value) in values.into_iter().take(3).enumerate() {
                                bone.rotation[axis] = value;
                            }
                        }
                        6 => bone.cube_count = varint_u64(bp)? as usize,
                        _ => {}
                    }
                }
                bones.push(bone);
            }
            2 => {
                let mut property_fields = Fields::new(payload);
                while let Some(Ok((pf, _pw, pp))) = property_fields.next() {
                    match pf {
                        1 => tex_h = Reader::new(pp).f32()?,
                        2 => tex_w = Reader::new(pp).f32()?,
                        _ => {}
                    }
                }
            }
            3 => cubes = payload,
            _ => {}
        }
    }
    Ok(RawGeoModel {
        bones,
        tex_w,
        tex_h,
        cubes: cubes.to_vec(),
    })
}

/// One baked cube from the struct_pb blob: deduplicated corner table plus four
/// indices per face.
pub struct RawCubeLegacy {
    pos: Vec<f32>,
    pub pos_indices: Vec<u32>,
    pub uv: Vec<f32>,
    pub uv_indices: Vec<u32>,
}

pub fn parse_cubes(data: &[u8]) -> Result<Vec<RawCubeLegacy>, String> {
    let mut out = Vec::new();
    let mut fields = Fields::new(data);
    while let Some(Ok((field, wire, payload))) = fields.next() {
        if field != 1 {
            continue;
        }
        let mut cube = RawCubeLegacy {
            pos: Vec::new(),
            pos_indices: Vec::new(),
            uv: Vec::new(),
            uv_indices: Vec::new(),
        };
        let mut cube_fields = Fields::new(payload);
        while let Some(Ok((cf, cw, cp))) = cube_fields.next() {
            match cf {
                // faceCount (1) is informational; the index arrays carry the truth.
                2 => cube.pos.extend_from_slice(&floats(cp, cw)?),
                3 => cube
                    .pos_indices
                    .extend_from_slice(&u32s(cp, cw)?),
                4 => cube.uv.extend_from_slice(&floats(cp, cw)?),
                5 => cube.uv_indices.extend_from_slice(&u32s(cp, cw)?),
                _ => {}
            }
        }
        out.push(cube);
    }
    Ok(out)
}

/// Converts one baked cube into our quads. The exporter's quads carry one
/// normalized (u, v) per corner; ours are [TR, TL, BL, BR] with an axis-aligned
/// rectangle, so sort the corners by their UV — the exporter's values are
/// exactly axis-aligned rectangles, and the mirror variants only reorder the
/// corners.
fn quads_from_cube(cube: &RawCubeLegacy) -> Vec<Quad> {
    let faces = cube.pos_indices.len() / 4;
    let mut out = Vec::with_capacity(faces);
    for face in 0..faces {
        let mut corners = [[0.0f32; 3]; 4];
        let mut uvs = [(0.0f32, 0.0f32); 4];
        let mut complete = true;
        for corner in 0..4 {
            let position = (cube.pos_indices[face * 4 + corner] as usize) * 3;
            let uv_index = (cube.uv_indices[face * 4 + corner] as usize) * 2;
            if position + 3 > cube.pos.len() || uv_index + 2 > cube.uv.len() {
                complete = false;
                break;
            }
            corners[corner] = [
                cube.pos[position],
                cube.pos[position + 1],
                cube.pos[position + 2],
            ];
            uvs[corner] = (cube.uv[uv_index], cube.uv[uv_index + 1]);
        }
        if !complete {
            continue;
        }
        let (mut u_min, mut u_max) = (f32::INFINITY, f32::NEG_INFINITY);
        let (mut v_min, mut v_max) = (f32::INFINITY, f32::NEG_INFINITY);
        for (u, v) in uvs {
            u_min = u_min.min(u);
            u_max = u_max.max(u);
            v_min = v_min.min(v);
            v_max = v_max.max(v);
        }
        // GeoQuad order [TR, TL, BL, BR]: pick the corner nearest each extreme.
        let pick = |want_u: f32, want_v: f32| -> [f32; 3] {
            let mut best = corners[0];
            let mut best_distance = f32::INFINITY;
            for (index, &(u, v)) in uvs.iter().enumerate() {
                let distance = (u - want_u).powi(2) + (v - want_v).powi(2);
                if distance < best_distance {
                    best_distance = distance;
                    best = corners[index];
                }
            }
            best
        };
        out.push(Quad {
            corners: [
                pick(u_max, v_min),
                pick(u_min, v_min),
                pick(u_min, v_max),
                pick(u_max, v_max),
            ],
            uv: [u_min, v_min, u_max, v_max],
            mirror: false,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// AnimationFile → AnimFile.
// ---------------------------------------------------------------------------

enum Expr {
    Num(f32),
    Source(String),
    Bytecode(crate::semaweave::Program),
}

struct RawKeyFrame {
    start_tick: f32,
    pre: [Option<Expr>; 3],
    post: [Option<Expr>; 3],
}

struct RawAnimation {
    name: String,
    length: f64,
    looping: bool,
    pub bones: Vec<(String, Vec<RawKeyFrame>, Vec<RawKeyFrame>, Vec<RawKeyFrame>)>,
}

fn parse_expression(data: &[u8]) -> Result<Expr, String> {
    let mut fields = Fields::new(data);
    while let Some(Ok((field, _wire, payload))) = fields.next() {
        match field {
            1 => {
                return Ok(Expr::Num(
                    f32::from_le_bytes(payload.try_into().map_err(|_| "bad float")?),
                ))
            }
            // EncodedProgram: format(1) = 1, payload(2) = Semaweave V1, source(3) = legacy Molang text
            2 => {
                let mut source = None;
                let mut bytecode = None;
                let mut format = 0u64;
                let mut program_fields = Fields::new(payload);
                while let Some(Ok((pf, _pw, pp))) = program_fields.next() {
                    match pf {
                        1 => format = varint_u64(pp)?,
                        2 => bytecode = Some(pp),
                        3 => source = Some(String::from_utf8(pp.to_vec()).map_err(|_| "program source is not UTF-8".to_string())?),
                        _ => {}
                    }
                }
                if let Some(source) = source {
                    return Ok(Expr::Source(source));
                }
                if let Some(bytes) = bytecode {
                    if format != 1 {
                        return Err(format!("unsupported Semaweave program format {format}"));
                    }
                    let program = crate::semaweave::decode(bytes)?;
                    return Ok(Expr::Bytecode(program));
                }
                return Err("animation program has neither source nor bytecode".into());
            }
            _ => {}
        }
    }
    Err("empty animation expression".into())
}

fn parse_key_frame(data: &[u8]) -> Result<RawKeyFrame, String> {
    let mut frame = RawKeyFrame {
        start_tick: 0.0,
        pre: Default::default(),
        post: Default::default(),
    };
    let mut fields = Fields::new(data);
    while let Some(Ok((field, _wire, payload))) = fields.next() {
        match field {
            1 => frame.start_tick = Reader::new(payload).f32()?,
            // pre / post: repeated ExpressionValue, the first three are xyz.
            3 | 4 => {
                let value = parse_expression(payload)?;
                let slot = if field == 3 {
                    &mut frame.pre
                } else {
                    &mut frame.post
                };
                let axis = slot.iter().position(|entry| entry.is_none()).unwrap_or(2);
                slot[axis] = Some(value);
            }
            _ => {}
        }
    }
    Ok(frame)
}

pub fn parse_animation_file(data: &[u8]) -> Result<Vec<RawAnimation>, String> {
    let mut out = Vec::new();
    let mut fields = Fields::new(data);
    while let Some(Ok((field, _wire, payload))) = fields.next() {
        if field != 1 {
            continue;
        }
        let mut animation = RawAnimation {
            name: String::new(),
            length: 0.0,
            looping: false,
            bones: Vec::new(),
        };
        let mut animation_fields = Fields::new(payload);
        while let Some(Ok((af, _aw, ap))) = animation_fields.next() {
            match af {
                1 => animation.name = String::from_utf8(ap.to_vec()).map_err(|_| "animation name is not UTF-8".to_string())?,
                2 => animation.length = f64::from(Reader::new(ap).f32()?),
                3 => animation.looping = varint_u64(ap)? == 1,
                5 => {
                    let mut bone_name = String::new();
                    let mut channels: [Vec<RawKeyFrame>; 3] = Default::default();
                    let mut bone_fields = Fields::new(ap);
                    while let Some(Ok((bf, _bw, bp))) = bone_fields.next() {
                        match bf {
                            1 => bone_name = String::from_utf8(bp.to_vec()).map_err(|_| "bone name is not UTF-8".to_string())?,
                            // rotation / position / scale keyframe lists
                            2 | 3 | 4 => {
                                let channel = (bf - 2) as usize;
                                let mut frame_fields = Fields::new(bp);
                                while let Some(Ok((_kf, _kw, kp))) = frame_fields.next() {
                                    channels[channel].push(parse_key_frame(kp)?);
                                }
                            }
                            _ => {}
                        }
                    }
                    animation.bones.push((
                        bone_name,
                        std::mem::take(&mut channels[0]),
                        std::mem::take(&mut channels[1]),
                        std::mem::take(&mut channels[2]),
                    ));
                }
                _ => {}
            }
        }
        out.push(animation);
    }
    Ok(out)
}

fn channel_from(frames: &[RawKeyFrame]) -> Channel {
    let mut out = Vec::with_capacity(frames.len());
    for (index, frame) in frames.iter().enumerate() {
        let next_tick = frames
            .get(index + 1)
            .map_or(frame.start_tick, |next| next.start_tick);
        fn axis_value(value: Option<&Expr>) -> ValueSource {
            match value {
                Some(Expr::Num(num)) => ValueSource::Const(f64::from(*num)),
                Some(Expr::Source(text)) => molang::parse(text)
                    .map(ValueSource::Expr)
                    .unwrap_or(ValueSource::Const(0.0)),
                Some(Expr::Bytecode(program)) => ValueSource::Bytecode(program.clone()),
                None => ValueSource::Const(0.0),
            }
        }
        let mut start: [Option<ValueSource>; 3] = Default::default();
        let mut end: [Option<ValueSource>; 3] = Default::default();
        for axis in 0..3 {
            start[axis] = Some(axis_value(frame.pre[axis].as_ref()));
            // post empty means pre == post (the schema's convention).
            end[axis] = Some(axis_value(
                frame.post[axis]
                    .as_ref()
                    .or_else(|| frame.pre[axis].as_ref()),
            ));
        }
        out.push(Frame {
            length: f64::from((next_tick - frame.start_tick).max(0.0)),
            easing: Easing::Linear,
            easing_args: Vec::new(),
            start: start.map(|value| value.unwrap_or(ValueSource::Const(0.0))),
            end: end.map(|value| value.unwrap_or(ValueSource::Const(0.0))),
        });
    }
    Channel {
        frames: out,
        total: frames
            .windows(2)
            .map(|pair| (pair[1].start_tick - pair[0].start_tick).max(0.0))
            .sum::<f32>()
            .into(),
    }
}

// ---------------------------------------------------------------------------
// Assembly.
// ---------------------------------------------------------------------------

/// Builds the model entry parts from decoded YSGP2 chunks: `(model, anims,
/// textures)`. `chunks` are the container's decoded `(name, payload)` pairs.
pub fn convert(chunks: &[(String, Vec<u8>)]) -> Result<(Model, AnimFile, Vec<Texture>), String> {
    let chunk = |name: &str| {
        chunks
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, bytes)| bytes.as_slice())
    };
    let manifest_bytes = chunk("manifest").ok_or("YSGP2 container has no manifest chunk")?;
    let manifest = parse_manifest(manifest_bytes)?;

    // The player render target carries the model: prefer kind 1, else the first.
    let target = manifest
        .render_targets
        .iter()
        .find(|target| target.kind == 1)
        .or_else(|| manifest.render_targets.first())
        .ok_or("YSGP2 manifest has no render target")?;
    let model_bytes = chunk(&format!("blob-{}", target.blob_id))
        .ok_or_else(|| format!("YSGP2 container has no blob-{}", target.blob_id))?;
    let (geo_models, animation_files) = parse_model_data(model_bytes)?;
    let geo_blob = geo_models
        .iter()
        .find(|(name, _)| name == "main")
        .or_else(|| geo_models.first())
        .map(|(_, blob)| blob.as_slice())
        .ok_or("YSGP2 ModelData has no geo model")?;
    let raw_geo = parse_geo_model(geo_blob)?;

    // Every bone's cubes come from the shared blob in bone order.
    let all_cubes = parse_cubes(&raw_geo.cubes)?;
    let mut cursor = 0usize;
    let mut raw_bones = Vec::with_capacity(raw_geo.bones.len());
    for bone in &raw_geo.bones {
        let mut quads = Vec::new();
        for cube in all_cubes.get(cursor..cursor + bone.cube_count).unwrap_or(&[]) {
            quads.extend(quads_from_cube(cube));
        }
        cursor += bone.cube_count;
        raw_bones.push((
            bone.name.clone(),
            bone.parent.clone(),
            Bone {
                name: bone.name.clone(),
                parent: None,
                // The proto's pivot is `(-x, y, z)` in JSON pixels; ours are
                // blocks with the same sign convention.
                pivot: [bone.pivot[0] / 16.0, bone.pivot[1] / 16.0, bone.pivot[2] / 16.0],
                // The proto's rotation is already radians with our sign convention.
                rotation: bone.rotation,
                mirror: false,
                never_render: false,
                cubes: vec![Cube {
                    transform:std::sync::OnceLock::new(),
                    quads,
                    pivot: [0.0; 3],
                    rotation: [0.0; 3],
                }],
                children: Vec::new(),
            },
        ));
    }

    // Parents by name, then a topological pass so parents precede children —
    // the same shape the other container paths produce.
    let index_of: HashMap<&str, usize> = raw_bones
        .iter()
        .enumerate()
        .map(|(index, (name, ..))| (name.as_str(), index))
        .collect();
    let mut children_of: Vec<Vec<usize>> = vec![Vec::new(); raw_bones.len()];
    let mut roots = Vec::new();
    for (index, (_name, parent, _bone)) in raw_bones.iter().enumerate() {
        match parent.as_deref().and_then(|name| index_of.get(name).copied()) {
            Some(parent) if parent != index => children_of[parent].push(index),
            _ => roots.push(index),
        }
    }
    let mut ordered: Vec<Bone> = Vec::with_capacity(raw_bones.len());
    let mut new_index_of: Vec<usize> = vec![usize::MAX; raw_bones.len()];
    let mut stack: Vec<usize> = roots.clone();
    while let Some(index) = stack.pop() {
        new_index_of[index] = ordered.len();
        ordered.push(raw_bones[index].2.clone());
        for &child in &children_of[index] {
            stack.push(child);
        }
    }
    // Any bones outside the root trees (cycles, stray parents) go last.
    for index in 0..raw_bones.len() {
        if new_index_of[index] == usize::MAX {
            new_index_of[index] = ordered.len();
            ordered.push(raw_bones[index].2.clone());
        }
    }
    let mut final_roots = Vec::new();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); ordered.len()];
    for (old_index, bone) in ordered.iter_mut().enumerate() {
        let parent = raw_bones[old_index]
            .1
            .as_deref()
            .and_then(|name| index_of.get(name).copied())
            .map(|parent| new_index_of[parent])
            .filter(|parent| *parent != new_index_of[old_index]);
        match parent {
            Some(parent) => {
                bone.parent = Some(parent);
                children[parent].push(new_index_of[old_index]);
            }
            None => {
                bone.parent = None;
                final_roots.push(new_index_of[old_index]);
            }
        }
    }
    for (index, bone) in ordered.iter_mut().enumerate() {
        bone.children = children[index].clone();
    }

    let model = Model {
        tex_w: if raw_geo.tex_w > 0.0 { raw_geo.tex_w } else { 64.0 },
        tex_h: if raw_geo.tex_h > 0.0 { raw_geo.tex_h } else { 64.0 },
        width_scale: 0.7,
        height_scale: 0.7,
        name: manifest.display.clone().unwrap_or_default(),
        tips: String::new(),
        authors: String::new(),
        bones: ordered,
        roots: final_roots,
        uses_mirror: false,
        bone_lookup: std::sync::OnceLock::new(),
    };

    // Animations.
    let mut anims = HashMap::new();
    for (name, blob) in &animation_files {
        for raw in parse_animation_file(blob)? {
            let bones = raw
                .bones
                .iter()
                .map(|(bone, rotation, position, scale)| BoneAnim {
                    bone: bone.clone(),
                    rotation: channel_from(rotation),
                    position: channel_from(position),
                    scale: channel_from(scale),
                })
                .collect();
            anims.insert(
                raw.name.clone(),
                Animation {
                    sound_effects: Vec::new(),
                    particle_effects: Vec::new(),
                    timeline: Vec::new(),
                    name: raw.name.clone(),
                    length: raw.length,
                    looping: raw.looping,
                    hold: false,
                    bones,
                },
            );
        }
    }

    // Textures from the render target's images.
    let mut textures = Vec::new();
    for (name, image) in &target.textures {
        if image.format.is_empty() || image.format.eq_ignore_ascii_case("png") {
            if let Some(bytes) = chunk(&format!("blob-{}", image.blob_id)) {
                textures.push(Texture {
                    name: format!("{name}.png"),
                    png: bytes.to_vec(),
                    width: 0,
                    height: 0,
                    rgba: None,
                    decode_failed:false,
                });
            }
        }
    }

    Ok((model, AnimFile { animations: anims }, textures))
}
