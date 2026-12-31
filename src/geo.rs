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
    pub(crate) transform: std::sync::OnceLock<crate::math::Affine>,
}
impl Cube {
    pub fn matrix(&self)->crate::math::Affine {
        use crate::math::Affine;
        *self.transform.get_or_init(||{
            let p=self.pivot;
            Affine::translate(p[0],p[1],p[2])
               .mul(&Affine::rotate_z(self.rotation[2]))
               .mul(&Affine::rotate_y(self.rotation[1]))
               .mul(&Affine::rotate_x(self.rotation[0]))
               .mul(&Affine::translate(-p[0],-p[1],-p[2]))
        })
    }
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

/// An optional subtree outside the character's `AllBody` group (tentacles,
/// effects, background, alternate form, accessories...).
#[derive(Clone, Debug)]
pub struct ModelPart {
    /// Stable key persisted in preferences (`bone#index`).
    pub key: String,
    /// Short display name shown in the extra-parts menu.
    pub label: String,
    /// Top-most bone(s) of the optional subtree.
    pub roots: Vec<usize>,
    pub quads: usize,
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

fn subtree_quads(model: &Model, root: usize) -> usize {
    if root >= model.bones.len() {
        return 0;
    }
    let mut seen = vec![false; model.bones.len()];
    let mut stack = vec![root];
    let mut total = 0usize;
    while let Some(index) = stack.pop() {
        if index >= seen.len() || seen[index] {
            continue;
        }
        seen[index] = true;
        let bone = &model.bones[index];
        total += bone.cubes.iter().map(|cube| cube.quads.len()).sum::<usize>();
        stack.extend_from_slice(&bone.children);
    }
    total
}

fn subtree_bones(model: &Model, root: usize) -> usize {
    if root >= model.bones.len() {
        return 0;
    }
    let mut seen = vec![false; model.bones.len()];
    let mut stack = vec![root];
    let mut total = 0usize;
    while let Some(index) = stack.pop() {
        if index >= seen.len() || seen[index] {
            continue;
        }
        seen[index] = true;
        total += 1;
        stack.extend_from_slice(&model.bones[index].children);
    }
    total
}

fn has_standard_body_anchors(model: &Model, root: usize) -> bool {
    let mut needed = ["head", "leftarm", "rightarm", "leftleg", "rightleg"]
        .iter()
        .map(|name| (name.to_string(), false))
        .collect::<Vec<_>>();
    let mut seen = vec![false; model.bones.len()];
    let mut stack = vec![root];
    let mut missing = needed.len();
    while let Some(index) = stack.pop() {
        if index >= seen.len() || seen[index] {
            continue;
        }
        seen[index] = true;
        let name = model.bones[index].name.trim().to_ascii_lowercase();
        for (want, found) in &mut needed {
            if !*found && name == *want {
                *found = true;
                missing -= 1;
            }
        }
        if missing == 0 {
            return true;
        }
        stack.extend_from_slice(&model.bones[index].children);
    }
    false
}

fn part_label(name: &str, ordinal: usize) -> String {
    let lower = name.trim().to_ascii_lowercase();
    let exact = match lower.as_str() {
        "midtentacle" => Some("中部触手"),
        "tentacle_0_1" => Some("前方触手"),
        "leftleg_tentacle" => Some("左腿触手"),
        "rightleg_tentacle" => Some("右腿触手"),
        "leftarm_tentacle" => Some("左臂触手"),
        "rightarm_tentacle" => Some("右臂触手"),
        "kou_tentacle" => Some("口部触手"),
        "cum_inside" => Some("内部特效"),
        "ball" => Some("球形装饰"),
        "ysmglowtexiao" => Some("发光特效"),
        "penis" => Some("附加部件"),
        "mroot_mortis" => Some("另一形态"),
        "root_dragon" => Some("龙形部件"),
        "backgrounds" | "background" => Some("背景"),
        "oura" => Some("光环特效"),
        "enderman" => Some("末影人装饰"),
        _ => None,
    };
    if let Some(label) = exact {
        return label.to_owned();
    }
    if lower.contains("tentacle") {
        "触手部件".to_owned()
    } else if lower.contains("background") {
        "背景".to_owned()
    } else if lower.contains("texiao") || lower.contains("effect") || lower.contains("glow") {
        "特效".to_owned()
    } else if lower.contains("wing") {
        "翅膀".to_owned()
    } else if lower.contains("tail") {
        "尾巴".to_owned()
    } else if lower.contains("sword") || lower.contains("weapon") {
        "武器".to_owned()
    } else if lower.contains("hair") {
        "头发".to_owned()
    } else if lower.contains("dress") || lower.contains("cloth") {
        "服饰".to_owned()
    } else {
        format!("附加部件 {}", ordinal + 1)
    }
}

impl Model {
    /// Splits the model into the main character (`AllBody` subtree) and the
    /// optional top-level branches outside it. Every returned part is hidden
    /// by default and can be enabled independently in the quick menu.
    pub fn build_parts(&self) -> Vec<ModelPart> {
        if self.bones.is_empty() {
            return Vec::new();
        }
        // Primary rule: YSM's standard `AllBody` bone is the character body.
        // When several match (variant wrappers), use the one with the most quads.
        let mut core: Option<(usize, usize)> = None;
        for (index, bone) in self.bones.iter().enumerate() {
            if bone.name.trim().eq_ignore_ascii_case("allbody") {
                let quads = subtree_quads(self, index);
                if core.is_none_or(|(_, best)| quads > best) {
                    core = Some((index, quads));
                }
            }
        }
        // Fallback: deepest bone whose subtree still contains the full standard
        // humanoid skeleton (head + both arms + both legs).
        if core.is_none() {
            let mut best: Option<(usize, usize, usize)> = None; // (index, depth, bones)
            for index in 0..self.bones.len() {
                if !has_standard_body_anchors(self, index) {
                    continue;
                }
                let mut depth = 0usize;
                let mut cursor = index;
                while let Some(parent) = self.bones[cursor].parent {
                    if parent == cursor {
                        break;
                    }
                    depth += 1;
                    cursor = parent;
                }
                let bones = subtree_bones(self, index);
                let better = best.is_none_or(|(_, best_depth, best_bones)| {
                    depth > best_depth || (depth == best_depth && bones < best_bones)
                });
                if better {
                    best = Some((index, depth, bones));
                }
            }
            core = best.map(|(index, _, _)| (index, subtree_quads(self, index)));
        }
        let Some((core_root, _)) = core else {
            // Unknown layout: hide nothing rather than risk cutting off the body.
            return Vec::new();
        };

        // Mark the core body subtree and every ancestor that leads to it.
        let mut in_core = vec![false; self.bones.len()];
        let mut stack = vec![core_root];
        while let Some(index) = stack.pop() {
            if index >= in_core.len() || in_core[index] {
                continue;
            }
            in_core[index] = true;
            stack.extend_from_slice(&self.bones[index].children);
        }
        let mut on_core_path = vec![false; self.bones.len()];
        let mut cursor = Some(core_root);
        while let Some(index) = cursor {
            if index >= on_core_path.len() || on_core_path[index] {
                break;
            }
            on_core_path[index] = true;
            cursor = self.bones[index].parent;
        }

        let mut raw: Vec<(usize, usize, String)> = Vec::new();
        let mut visited = vec![false; self.bones.len()];
        fn collect(
            model: &Model,
            index: usize,
            core_root: usize,
            on_core_path: &[bool],
            raw: &mut Vec<(usize, usize, String)>,
            visited: &mut [bool],
        ) {
            if index >= model.bones.len() || visited[index] {
                return;
            }
            visited[index] = true;
            if index == core_root || !on_core_path[index] {
                if index == core_root {
                    return;
                }
                let quads = subtree_quads(model, index);
                if quads > 0 {
                    raw.push((index, quads, model.bones[index].name.clone()));
                }
                return;
            }
            for &child in &model.bones[index].children {
                collect(model, child, core_root, on_core_path, raw, visited);
            }
        }
        for &root in &self.roots {
            collect(self, root, core_root, &on_core_path, &mut raw, &mut visited);
        }
        raw.sort_by(|a, b| b.1.cmp(&a.1));

        let mut used: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut parts = Vec::with_capacity(raw.len());
        for (ordinal, (root, quads, name)) in raw.into_iter().enumerate() {
            let base = part_label(&name, ordinal);
            let count = used.entry(base.clone()).or_insert(0);
            *count += 1;
            let label = if *count == 1 {
                base
            } else {
                format!("{base} {}", *count)
            };
            let key = format!("{}#{}", name.to_ascii_lowercase(), root);
            parts.push(ModelPart {
                key,
                label,
                roots: vec![root],
                quads,
            });
        }
        parts
    }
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
        transform:std::sync::OnceLock::new(),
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

#[test]
fn static_cube_transform_is_reused_without_changing_vertices(){
 use crate::math::Affine;
 let c=Cube{quads:vec![],pivot:[0.1,0.2,0.3],rotation:[0.3,-0.4,0.6],transform:std::sync::OnceLock::new()};
 let p=c.pivot;
 let expected=Affine::translate(p[0],p[1],p[2]).mul(&Affine::rotate_z(c.rotation[2])).mul(&Affine::rotate_y(c.rotation[1])).mul(&Affine::rotate_x(c.rotation[0])).mul(&Affine::translate(-p[0],-p[1],-p[2]));
 assert!(c.transform.get().is_none());
 for pos in [[1.,2.,3.],[0.,0.,0.],[-1.,0.3,1.2]]{assert_eq!(c.matrix().point(pos),expected.point(pos));}
 assert!(c.transform.get().is_some());
}
