//! Bedrock geometry (format 1.12.0) as YSM's geckolib3 builds it: bones, cubes and their six
//! face quads, in YSM's model space (blocks, x mirrored as `GeoBuilder` does).
use serde_json::Value;

/// One face of a cube: four corners in YSM model space (blocks) in `GeoQuad` vertex order
/// (top-right, top-left, bottom-left, bottom-right as seen from the face's front) and its
/// normalized texture rectangle `[u0, v0, u1, v1]` (already mirrored for a mirrored quad).
#[derive(Clone, Debug)]
pub struct Quad {
    pub corners: [[f32; 3]; 4],
    pub uv: [f32; 4],
    pub mirror: bool,
}

#[derive(Clone, Debug)]
pub struct Cube {
    pub quads: Vec<Quad>,
    /// Pivot in model space blocks.
    pub pivot: [f32; 3],
    /// Rotation in radians, already sign-adjusted like `GeoCube.createFromPojoCube`.
    pub rotation: [f32; 3],
}

#[derive(Clone, Debug)]
pub struct Bone {
    pub name: String,
    pub parent: Option<usize>,
    /// Pivot in model space blocks.
    pub pivot: [f32; 3],
    /// Rest rotation in radians, sign-adjusted (`-x, -y, z`).
    pub rotation: [f32; 3],
    pub mirror: bool,
    pub never_render: bool,
    pub cubes: Vec<Cube>,
    pub children: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct Model {
    pub tex_w: f32,
    pub tex_h: f32,
    pub width_scale: f32,
    pub height_scale: f32,
    pub name: String,
    pub tips: String,
    pub authors: String,
    pub bones: Vec<Bone>,
    pub roots: Vec<usize>,
    pub uses_mirror: bool,
    /// Lazily built animation-bone-name resolver; rebuilding four hash maps per
    /// frame was a large share of the first-person/render cost for big models.
    pub(crate) bone_lookup: std::sync::OnceLock<crate::render::BoneLookup>,
}

fn number(value: &Value, key: &str, default: f32) -> f32 {
    value
        .get(key)
        .and_then(Value::as_f64)
        .map_or(default, |v| v as f32)
}

fn vec3(value: Option<&Value>) -> [f32; 3] {
    let Some(Value::Array(items)) = value else {
        return [0.0; 3];
    };
    [
        items.first().and_then(Value::as_f64).unwrap_or(0.0) as f32,
        items.get(1).and_then(Value::as_f64).unwrap_or(0.0) as f32,
        items.get(2).and_then(Value::as_f64).unwrap_or(0.0) as f32,
    ]
}

fn string_array(value: Option<&Value>) -> String {
    let Some(Value::Array(items)) = value else {
        return String::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Strips `//` and `/* */` comments outside string literals — YSM's model JSON goes through
/// Gson's lenient parser and routinely contains inline comments.
pub fn strip_json_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    let mut in_string = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            // Authors hand-write these files and Gson (the YSM loader) is lenient:
            // escape raw control characters inside strings instead of failing.
            match b {
                b'\\' => {
                    out.push(b'\\');
                    if i + 1 < bytes.len() {
                        i += 1;
                        out.push(bytes[i]);
                    }
                }
                b'"' => {
                    in_string = false;
                    out.push(b'"');
                }
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                b if b < 0x20 => {
                    out.extend_from_slice(format!("\\u{b:04x}").as_bytes());
                }
                _ => out.push(b),
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b'"');
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a Bedrock geometry JSON (`main.json` / `arm.json`) into a renderable model.
pub fn parse(json: &str) -> Result<Model, String> {
    let root: Value = serde_json::from_str(&strip_json_comments(json))
        .map_err(|e| format!("geometry JSON: {e}"))?;
    let geometry = root
        .get("minecraft:geometry")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .ok_or("geometry JSON has no minecraft:geometry entry")?;
    let description = geometry.get("description").cloned().unwrap_or(Value::Null);
    let tex_w = number(&description, "texture_width", 64.0).max(1.0);
    let tex_h = number(&description, "texture_height", 64.0).max(1.0);
    let width_scale = number(&description, "ysm_width_scale", 0.7);
    let height_scale = number(&description, "ysm_height_scale", 0.7);
    let extra = description.get("ysm_extra_info").cloned().unwrap_or(Value::Null);
    let name = extra
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let tips = extra
        .get("tips")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let authors = string_array(extra.get("authors"));

    let raw_bones = geometry
        .get("bones")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut bones: Vec<Bone> = Vec::with_capacity(raw_bones.len());
    let mut index_of: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for raw in &raw_bones {
        let bone_name = raw
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if bone_name.is_empty() {
            continue;
        }
        let pivot_raw = vec3(raw.get("pivot"));
        let rotation_raw = vec3(raw.get("rotation"));
        let mirror = raw.get("mirror").and_then(Value::as_bool).unwrap_or(false);
        let bone_inflate = raw.get("inflate").and_then(Value::as_f64).map(|v| v as f32 / 16.0);
        let never_render = raw
            .get("neverRender")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut cubes = Vec::new();
        if let Some(raw_cubes) = raw.get("cubes").and_then(Value::as_array) {
            for raw_cube in raw_cubes {
                cubes.push(parse_cube(raw_cube, tex_w, tex_h, bone_inflate, mirror));
            }
        }
        let idx = bones.len();
        index_of.insert(bone_name.clone(), idx);
        bones.push(Bone {
            name: bone_name,
            parent: None,
            pivot: [-pivot_raw[0] / 16.0, pivot_raw[1] / 16.0, pivot_raw[2] / 16.0],
            rotation: [
                -rotation_raw[0].to_radians(),
                -rotation_raw[1].to_radians(),
                rotation_raw[2].to_radians(),
            ],
            mirror,
            never_render,
            cubes,
            children: Vec::new(),
        });
    }
    let mut roots = Vec::new();
    for i in 0..bones.len() {
        let parent_name = raw_bones
            .iter()
            .find(|raw| raw.get("name").and_then(Value::as_str) == Some(bones[i].name.as_str()))
            .and_then(|raw| raw.get("parent"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        match parent_name.and_then(|name| index_of.get(&name).copied()) {
            Some(parent) if parent != i => {
                bones[i].parent = Some(parent);
                bones[parent].children.push(i);
            }
            _ => roots.push(i),
        }
    }
    let uses_mirror = bones
        .iter()
        .any(|bone| bone.cubes.iter().any(|cube| cube.quads.iter().any(|quad| quad.mirror)));
    Ok(Model {
        tex_w,
        tex_h,
        width_scale,
        height_scale,
        name,
        tips,
        authors,
        bones,
        roots,
        uses_mirror,
        bone_lookup: std::sync::OnceLock::new(),
    })
}

fn parse_cube(
    raw: &Value,
    tex_w: f32,
    tex_h: f32,
    bone_inflate: Option<f32>,
    bone_mirror: bool,
) -> Cube {
    let origin_raw = vec3(raw.get("origin"));
    let size_raw = vec3(raw.get("size"));
    let size = [size_raw[0] / 16.0, size_raw[1] / 16.0, size_raw[2] / 16.0];
    // `GeoCube.createFromPojoCube`: origin is mirrored on x and pushed back by the size.
    let origin = [
        -(origin_raw[0] + size_raw[0]) / 16.0,
        origin_raw[1] / 16.0,
        origin_raw[2] / 16.0,
    ];
    let inflate = raw
        .get("inflate")
        .and_then(Value::as_f64)
        .map_or(bone_inflate.unwrap_or(0.0), |v| v as f32 / 16.0);
    let cube_mirror = raw.get("mirror").and_then(Value::as_bool).unwrap_or(false);
    // Java swaps the west/east vertex sets when either flag is set, but only flips the quad's
    // texture coordinates for the cube's own `mirror`.
    let swapped = cube_mirror || bone_mirror;
    let mirror = cube_mirror;
    let rotation_raw = vec3(raw.get("rotation"));
    let rotation = [
        -rotation_raw[0].to_radians(),
        -rotation_raw[1].to_radians(),
        rotation_raw[2].to_radians(),
    ];
    let pivot_raw = vec3(raw.get("pivot"));
    let pivot = [
        -pivot_raw[0] / 16.0,
        pivot_raw[1] / 16.0,
        pivot_raw[2] / 16.0,
    ];
    let (ox, oy, oz) = (origin[0], origin[1], origin[2]);
    let (sx, sy, sz) = (size[0], size[1], size[2]);
    let p1 = [ox - inflate, oy - inflate, oz - inflate];
    let p2 = [ox - inflate, oy - inflate, oz + sz + inflate];
    let p3 = [ox - inflate, oy + sy + inflate, oz - inflate];
    let p4 = [ox - inflate, oy + sy + inflate, oz + sz + inflate];
    let p5 = [ox + sx + inflate, oy - inflate, oz - inflate];
    let p6 = [ox + sx + inflate, oy - inflate, oz + sz + inflate];
    let p7 = [ox + sx + inflate, oy + sy + inflate, oz - inflate];
    let p8 = [ox + sx + inflate, oy + sy + inflate, oz + sz + inflate];

    // Vertex sets by face for the normal and the mirrored cube (Java swaps west/east and up/down).
    let (west, east, north, south, up, down) = if swapped {
        (
            [p7, p8, p6, p5],
            [p4, p3, p1, p2],
            [p3, p7, p5, p1],
            [p8, p4, p2, p6],
            [p4, p8, p7, p3],
            [p1, p5, p6, p2],
        )
    } else {
        (
            [p4, p3, p1, p2],
            [p7, p8, p6, p5],
            [p3, p7, p5, p1],
            [p8, p4, p2, p6],
            [p4, p8, p7, p3],
            [p1, p5, p6, p2],
        )
    };
    let mut quads = Vec::with_capacity(6);
    match raw.get("uv") {
        Some(Value::Array(uv)) => {
            let u0 = uv.first().and_then(Value::as_f64).unwrap_or(0.0) as f32;
            let v0 = uv.get(1).and_then(Value::as_f64).unwrap_or(0.0) as f32;
            let (ux, uy, uz) = (size_raw[0].floor(), size_raw[1].floor(), size_raw[2].floor());
            let mut push = |corners: [[f32; 3]; 4], u: f32, v: f32, uw: f32, vh: f32| {
                let uv = normalized_uv(u, v, uw, vh, tex_w, tex_h, mirror);
                if let Some(quad) = make_quad(corners, uv, mirror) {
                    quads.push(quad);
                }
            };
            push(west, u0 + uz + ux, v0 + uz, uz, uy);
            push(east, u0, v0 + uz, uz, uy);
            push(north, u0 + uz, v0 + uz, ux, uy);
            push(south, u0 + uz + ux + uz, v0 + uz, ux, uy);
            push(up, u0 + uz, v0, ux, uz);
            push(down, u0 + uz + ux, v0 + uz, ux, -uz);
        }
        Some(Value::Object(faces)) => {
            let mut push = |corners: [[f32; 3]; 4], face: &str| {
                let Some(face) = faces.get(face) else {
                    return;
                };
                let Some(uv) = face.get("uv").and_then(Value::as_array) else {
                    return;
                };
                let u = uv.first().and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let v = uv.get(1).and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let size = face.get("uv_size").and_then(Value::as_array);
                let uw = size
                    .and_then(|s| s.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as f32;
                let vh = size
                    .and_then(|s| s.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as f32;
                let uv = normalized_uv(u, v, uw, vh, tex_w, tex_h, mirror);
                if let Some(quad) = make_quad(corners, uv, mirror) {
                    quads.push(quad);
                }
            };
            push(west, "west");
            push(east, "east");
            push(north, "north");
            push(south, "south");
            push(up, "up");
            push(down, "down");
        }
        _ => {}
    }
    Cube {
        quads,
        pivot,
        rotation,
    }
}

/// `[u1, v1, u2, v2]` normalized; a mirrored quad samples the horizontally flipped sprite, so
/// its rect is flipped within the texture to keep the same texels on the same corners.
fn normalized_uv(u: f32, v: f32, w: f32, h: f32, tex_w: f32, tex_h: f32, mirror: bool) -> [f32; 4] {
    let u1 = u / tex_w;
    let v1 = v / tex_h;
    let u2 = (u + w) / tex_w;
    let v2 = (v + h) / tex_h;
    if mirror {
        [1.0 - u2, v1, 1.0 - u1, v2]
    } else {
        [u1, v1, u2, v2]
    }
}

fn make_quad(corners: [[f32; 3]; 4], uv: [f32; 4], mirror: bool) -> Option<Quad> {
    // Degenerate quads (a zero-size face) draw nothing.
    let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let n1 = cross(sub(corners[1], corners[0]), sub(corners[2], corners[0]));
    let n2 = cross(sub(corners[2], corners[1]), sub(corners[3], corners[1]));
    let area = |n: [f32; 3]| n[0] * n[0] + n[1] * n[1] + n[2] * n[2];
    if area(n1) < 1e-14 && area(n2) < 1e-14 {
        return None;
    }
    if !corners.iter().flatten().all(|c| c.is_finite()) {
        return None;
    }
    Some(Quad {
        corners,
        uv,
        mirror,
    })
}
