//! Loading `.ysm` containers into renderable models and their texture files.
use crate::anim::{self, AnimFile};
use crate::crypto;
use crate::geo::{self, Model};

pub struct Texture {
    pub name: String,
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub rgba: Option<Vec<u8>>,
    /// Invalid compressed data must not repeatedly stall every client tick.
    pub decode_failed: bool,
}

/// One entry of the model's custom animation wheel (`ysm.json`
/// `properties.extra_animation`). `key` is the animation name (or a `#...`
/// special key: `#return`, `#classify`, `#config_button`), `label` is the
/// display text (may contain legacy `§` formatting codes).
#[derive(Default, Clone)]
pub struct RouletteEntry {
    pub key: String,
    pub label: String,
}

#[derive(Default, Clone)]
pub struct RouletteForm {
    pub kind: String,
    pub title: String,
    pub description: String,
    /// Molang variable/expression this form reads and writes.
    pub value: String,
    pub step: f32,
    pub min: f32,
    pub max: f32,
    /// Radio labels: (display name, Molang instruction executed on click).
    pub labels: Vec<(String, String)>,
}

#[derive(Default, Clone)]
pub struct RouletteButton {
    pub id: String,
    pub name: String,
    pub sound: String,
    pub forms: Vec<RouletteForm>,
}

#[derive(Default, Clone)]
pub struct RouletteClassify {
    pub id: String,
    pub entries: Vec<RouletteEntry>,
}

#[derive(Default, Clone)]
pub struct RouletteData {
    pub entries: Vec<RouletteEntry>,
    pub buttons: Vec<RouletteButton>,
    pub classify: Vec<RouletteClassify>,
}

impl RouletteData {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.classify.is_empty() && self.buttons.is_empty()
    }
    pub fn button(&self, id: &str) -> Option<&RouletteButton> {
        self.buttons.iter().find(|button| button.id == id)
    }
    pub fn classification(&self, id: &str) -> Option<&RouletteClassify> {
        self.classify.iter().find(|classify| classify.id == id)
    }
}

pub struct ModelEntry {
    pub resident: bool,
    pub id: String,
    pub display: String,
    pub geo: Model,
    /// Optional subtrees outside the character's `AllBody` group (tentacles,
    /// effects, background, alternate forms...). Hidden by default and
    /// enabled per model in the quick menu.
    pub parts: Vec<geo::ModelPart>,
    pub anims: AnimFile,
    pub textures: Vec<Texture>,
    pub controllers: crate::controller::ControllerFile,
    pub physics: crate::physics::PhysicsBank,
    /// Original YSM custom roulette (`extra_animation` / classifications /
    /// config buttons) parsed from the manifest.
    pub roulette: RouletteData,
}

impl ModelEntry {
    pub fn placeholder(id:String, display:String)->Self {
        Self {resident:false,id,display:display.clone(),geo:Model{
            tex_w:16.,tex_h:16.,width_scale:1.,height_scale:1.,name:display,
            tips:String::new(),authors:String::new(),bones:Vec::new(),roots:Vec::new(),
            uses_mirror:false,bone_lookup:std::sync::OnceLock::new(),
        },parts:Vec::new(),anims:AnimFile::default(),textures:Vec::new(),
        controllers:crate::controller::ControllerFile::default(),
        physics:crate::physics::PhysicsBank::default(),roulette:RouletteData::default()}
    }
}

fn parse_extra_entries(value: &serde_json::Value) -> Vec<RouletteEntry> {
    let mut entries = Vec::new();
    if let Some(map) = value.as_object() {
        for (key, label) in map {
            let label = label.as_str().unwrap_or(key.as_str()).to_owned();
            entries.push(RouletteEntry {
                key: key.clone(),
                label,
            });
        }
    }
    entries
}

fn parse_roulette_properties(properties: &serde_json::Value) -> RouletteData {
    let mut data = RouletteData::default();
    if let Some(extra) = properties.get("extra_animation") {
        data.entries = parse_extra_entries(extra);
    }
    let mut push_button = |id: &str, button: &serde_json::Value| {
        let mut parsed = RouletteButton {
            id: id.to_owned(),
            name: button
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(id)
                .to_owned(),
            sound: button
                .get("sound")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            forms: Vec::new(),
        };
        if let Some(forms) = button.get("config_forms").and_then(serde_json::Value::as_array) {
            for form in forms {
                let mut labels = Vec::new();
                if let Some(map) = form.get("labels").and_then(serde_json::Value::as_object) {
                    for (name, action) in map {
                        labels.push((
                            name.clone(),
                            action.as_str().unwrap_or("").to_owned(),
                        ));
                    }
                } else if let Some(array) = form.get("labels").and_then(serde_json::Value::as_array) {
                    for item in array {
                        let name = item
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let action = item
                            .get("value")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        labels.push((name, action));
                    }
                }
                parsed.forms.push(RouletteForm {
                    kind: form.get("type").and_then(serde_json::Value::as_str).unwrap_or("").to_owned(),
                    title: form.get("title").and_then(serde_json::Value::as_str).unwrap_or("").to_owned(),
                    description: form
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    value: form.get("value").and_then(serde_json::Value::as_str).unwrap_or("").to_owned(),
                    step: form.get("step").and_then(serde_json::Value::as_f64).unwrap_or(1.0) as f32,
                    min: form.get("min").and_then(serde_json::Value::as_f64).unwrap_or(0.0) as f32,
                    max: form.get("max").and_then(serde_json::Value::as_f64).unwrap_or(100.0) as f32,
                    labels,
                });
            }
        }
        data.buttons.push(parsed);
    };
    match properties.get("extra_animation_buttons") {
        Some(serde_json::Value::Array(buttons)) => {
            for button in buttons {
                let id = button.get("id").and_then(serde_json::Value::as_str).unwrap_or("");
                push_button(id, button);
            }
        }
        Some(serde_json::Value::Object(buttons)) => {
            for (id, button) in buttons {
                push_button(id, button);
            }
        }
        _ => {}
    }
    let mut push_classify = |id: &str, item: &serde_json::Value| {
        let entries = item
            .get("extra_animation")
            .or_else(|| item.get("animations"))
            .map(parse_extra_entries)
            .unwrap_or_default();
        data.classify.push(RouletteClassify {
            id: id.to_owned(),
            entries,
        });
    };
    match properties.get("extra_animation_classify") {
        Some(serde_json::Value::Array(classify)) => {
            for item in classify {
                let id = item.get("id").and_then(serde_json::Value::as_str).unwrap_or("");
                push_classify(id, item);
            }
        }
        Some(serde_json::Value::Object(classify)) => {
            for (id, item) in classify {
                push_classify(id, item);
            }
        }
        _ => {}
    }
    data
}

fn assign_roulette(dst: &mut RouletteData, src: RouletteData) {
    if !src.entries.is_empty() || !src.classify.is_empty() || !src.buttons.is_empty() {
        *dst = src;
    }
}

/// Extracts animation controllers, spring physics and manifest metadata from
/// the model's loose file set (shared by V3/V4 containers, archives and folders).
pub fn attach_extras(
    files: &[(String, Vec<u8>)],
    geo: &mut Model,
    controllers: &mut crate::controller::ControllerFile,
    physics: &mut crate::physics::PhysicsBank,
    roulette: &mut RouletteData,
) {
    for (name, bytes) in files {
        let lower = name.to_ascii_lowercase();
        if lower.contains("controller") && lower.ends_with(".json") {
            if let Ok(text) = std::str::from_utf8(bytes)
                && let Ok(file) = crate::controller::ControllerFile::parse(text)
            {
                controllers.controllers.extend(file.controllers);
            }
        } else if lower.ends_with("physics.json") {
            if let Ok(text) = std::str::from_utf8(bytes)
                && let Ok(bank) = crate::physics::PhysicsBank::parse(text)
            {
                *physics = bank;
            }
        } else if base_name(&lower) == "ysm.json" {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) {
                let meta = value.get("metadata");
                if let Some(name) = meta.and_then(|m| m.get("name")).and_then(serde_json::Value::as_str)
                    && !name.is_empty()
                {
                    geo.name = name.to_owned();
                }
                if let Some(tips) = meta.and_then(|m| m.get("tips")).and_then(serde_json::Value::as_str) {
                    geo.tips = tips.to_owned();
                }
                if let Some(authors) = meta.and_then(|m| m.get("authors")).and_then(serde_json::Value::as_array) {
                    let names: Vec<&str> = authors
                        .iter()
                        .filter_map(|a| a.get("name").and_then(serde_json::Value::as_str))
                        .collect();
                    if !names.is_empty() { geo.authors = names.join(", "); }
                }
                if let Some(physics_value) = value.pointer("/properties/physics") {
                    if let Ok(bank) = crate::physics::PhysicsBank::parse(&physics_value.to_string()) {
                        *physics = bank;
                    }
                }
                let properties = value.get("properties").unwrap_or(&value);
                assign_roulette(roulette, parse_roulette_properties(properties));
            }
        }
    }
}

fn base_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_owned()
}

/// Texture name without a trailing image extension, so `ysm.json`'s
/// `default_texture` (`res0`) and a stored file (`res0.png`) compare equal.
fn texture_stem(name: &str) -> &str {
    let base = name.rsplit('/').next().unwrap_or(name);
    if let Some((stem, extension)) = base.rsplit_once('.')
        && ["png", "webp", "jpg", "jpeg"].iter().any(|ext| extension.eq_ignore_ascii_case(ext))
    {
        return stem;
    }
    base
}

/// Moves the metadata's default texture to index 0. V3 containers store the
/// textures alphabetically, which put auxiliary 32x32 icons such as `arrow`
/// before the real skin (e.g. `res0` / `丰川祥子`) because `a` sorts first.
/// When a newly imported model has no usable `default_texture` metadata, fall
/// back to its largest texture so icon sheets never hide the real skin.
fn prioritize_default_texture(textures: &mut Vec<Texture>, default_name: Option<&str>) {
    let mut position = None;
    if let Some(want) = default_name.map(str::trim).filter(|name| !name.is_empty()) {
        let want = want.trim_start_matches('#');
        let want_stem = texture_stem(want);
        position = textures.iter().position(|texture| {
            texture.name.eq_ignore_ascii_case(want)
                || texture_stem(&texture.name).eq_ignore_ascii_case(want_stem)
        });
    }
    let position = position.or_else(|| {
        textures
            .iter()
            .enumerate()
            .max_by_key(|(_, texture)| (u64::from(texture.width) * u64::from(texture.height), texture.png.len()))
            .map(|(index, _)| index)
    });
    if let Some(position) = position
        && position > 0
    {
        textures[..=position].rotate_right(1);
    }
}

/// Reads `default_texture` from a loose `ysm.json` manifest (V1/V2/V4/zip).
fn default_texture_from_files(files: &[(String, Vec<u8>)]) -> Option<String> {
    for (name, bytes) in files {
        if base_name(&name.to_ascii_lowercase()) != "ysm.json" {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            continue;
        };
        for pointer in [
            "/properties/default_texture",
            "/metadata/default_texture",
            "/default_texture",
            "/properties/defaultTexture",
        ] {
            if let Some(texture) = value.pointer(pointer).and_then(serde_json::Value::as_str)
                && !texture.trim().is_empty()
            {
                return Some(texture.to_owned());
            }
        }
    }
    None
}

fn check_dimensions(w:u32,h:u32)->Result<(),String>{
    if w==0 || h==0 || w>2048 || h>2048 {Err(format!("texture dimensions {w}x{h} exceed 2048 limit"))} else {Ok(())}
}

/// Decodes a PNG to RGBA8 pixels, row by row from the top left.
pub fn decode_png(png: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| format!("png: {e}"))?;
    check_dimensions(reader.info().width,reader.info().height)?;
    let size = reader
        .output_buffer_size()
        .ok_or("png output is too large")?;
    let mut buf = vec![0u8; size];
    let info = reader.next_frame(&mut buf).map_err(|e| format!("png: {e}"))?;
    let (width, height) = (info.width, info.height);
    if info.color_type==png::ColorType::Rgba {
        buf.truncate(info.buffer_size());
        return Ok((width,height,buf));
    }
    let data = &buf[..info.buffer_size()];
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(data),
        png::ColorType::Rgb => {
            for pixel in data.chunks_exact(3) {
                rgba.extend_from_slice(pixel);
                rgba.push(255);
            }
        }
        png::ColorType::Grayscale => {
            for &g in data {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for pixel in data.chunks_exact(2) {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]);
            }
        }
        _ => return Err("unsupported PNG colour type".into()),
    }
    Ok((width, height, rgba))
}

/// Read cheap dimensions without expanding the pixels. Unknown AVIF dimensions
/// may remain zero until the one requested texture is decoded.
pub fn image_size(bytes: &[u8]) -> Option<(u32,u32)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len()>=24 && &bytes[12..16]==b"IHDR" {
        return Some((u32::from_be_bytes(bytes[16..20].try_into().ok()?),u32::from_be_bytes(bytes[20..24].try_into().ok()?)));
    }
    if bytes.starts_with(b"RIFF") && bytes.len()>12 && &bytes[8..12]==b"WEBP" {
        return image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).ok().map(|d|d.dimensions());
    }
    if bytes.starts_with(&[0xff,0xd8,0xff]) {
        let mut d=jpeg_decoder::Decoder::new(std::io::Cursor::new(bytes));
        d.read_info().ok()?;
        return d.info().map(|i|(i.width.into(),i.height.into()));
    }
    None
}
impl Texture {
    pub fn ensure_decoded(&mut self) -> Result<bool,String> {
        if self.rgba.is_some(){return Ok(true)}
        if self.decode_failed{return Ok(false)}
        if let Some((w,h))=image_size(&self.png) {
            if let Err(e)=check_dimensions(w,h){self.decode_failed=true;return Err(e);}
        }
        match decode_image(&self.png) {
            Ok((w,h,rgba))=>{self.width=w;self.height=h;self.rgba=Some(rgba);Ok(true)}
            Err(e)=>{self.decode_failed=true;Err(e)}
        }
    }
    pub fn can_decode(&self)->bool{self.rgba.is_some()||!self.decode_failed&&!self.png.is_empty()}
}
/// A horizontally flipped copy of RGBA pixels.
pub fn flip_horizontal(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut out = vec![0u8; rgba.len()];
    for y in 0..h {
        for x in 0..w {
            let src = (y * w + x) * 4;
            let dst = (y * w + (w - 1 - x)) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    out
}

/// Box-filter `rgba` (`width` × `height`) down to `new_w` × `new_h`.
pub fn downscale_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    new_w: u32,
    new_h: u32,
) -> Vec<u8> {
    let (sw, sh) = (width as usize, height as usize);
    let (dw, dh) = (new_w as usize, new_h as usize);
    let mut out = vec![0u8; dw * dh * 4];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || rgba.len() < sw * sh * 4 {
        return out;
    }
    for y in 0..dh {
        let y0 = y * sh / dh;
        let y1 = (((y + 1) * sh / dh).max(y0 + 1)).min(sh);
        for x in 0..dw {
            let x0 = x * sw / dw;
            let x1 = (((x + 1) * sw / dw).max(x0 + 1)).min(sw);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let src = (sy * sw + sx) * 4;
                    sum[0] += rgba[src] as u32;
                    sum[1] += rgba[src + 1] as u32;
                    sum[2] += rgba[src + 2] as u32;
                    sum[3] += rgba[src + 3] as u32;
                    count += 1;
                }
            }
            let dst = (y * dw + x) * 4;
            let count = count.max(1);
            out[dst] = (sum[0] / count) as u8;
            out[dst + 1] = (sum[1] / count) as u8;
            out[dst + 2] = (sum[2] / count) as u8;
            out[dst + 3] = (sum[3] / count) as u8;
        }
    }
    out
}

/// Makes `text` usable in an `Identifier` path (`[a-z0-9_.-/]`).
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '_' | '-' | '.') {
            out.push(lower);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('x');
    }
    out
}

/// The dynamic texture id of model `model_id`'s texture `texture_name`.
pub fn sprite_id(model_id: &str, texture_name: &str) -> String {
    let stem = texture_name
        .strip_suffix(".png")
        .or_else(|| texture_name.strip_suffix(".PNG"))
        .unwrap_or(texture_name);
    format!(
        "ysm:model/{}/{}",
        sanitize(model_id),
        sanitize(stem)
    )
}

/// Decodes an embedded image (PNG, WebP, JPEG or AVIF) to RGBA8 pixels, row
/// by row from the top left.
pub fn decode_image(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if bytes.len() > 12
        && &bytes[4..8] == b"ftyp"
        && matches!(&bytes[8..12], b"avif" | b"avis" | b"mif1" | b"msf1")
    {
        return crate::avif::decode_avif(bytes);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(bytes));
        decoder.read_info().map_err(|e| format!("jpeg: {e}"))?;
        let dimensions=decoder.info().ok_or("jpeg: no info")?;
        check_dimensions(dimensions.width.into(),dimensions.height.into())?;
        let pixels = decoder.decode().map_err(|e| format!("jpeg: {e}"))?;
        let info = decoder.info().ok_or("jpeg: no info")?;
        let (width, height) = (info.width as u32, info.height as u32);
        let rgba = match info.pixel_format {
            jpeg_decoder::PixelFormat::RGB24 => pixels
                .chunks_exact(3)
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
                .collect(),
            jpeg_decoder::PixelFormat::L8 => pixels
                .iter()
                .flat_map(|&gray| [gray, gray, gray, 255])
                .collect(),
            jpeg_decoder::PixelFormat::L16 => pixels
                .chunks_exact(2)
                .flat_map(|pixel| [pixel[0], pixel[0], pixel[0], 255])
                .collect(),
            jpeg_decoder::PixelFormat::CMYK32 => pixels
                .chunks_exact(4)
                .flat_map(|pixel| {
                    let [c, m, y, k] = [pixel[0] as u32, pixel[1] as u32, pixel[2] as u32, pixel[3] as u32];
                    [
                        ((255 - c) * (255 - k) / 255) as u8,
                        ((255 - m) * (255 - k) / 255) as u8,
                        ((255 - y) * (255 - k) / 255) as u8,
                        255,
                    ]
                })
                .collect(),
        };
        return Ok((width, height, rgba));
    }
    if bytes.starts_with(b"RIFF") && bytes.len() > 12 && &bytes[8..12] == b"WEBP" {
        let mut decoder =
            image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).map_err(|e| format!("webp: {e}"))?;
        let (width, height) = decoder.dimensions();
        check_dimensions(width,height)?;
        let size = decoder
            .output_buffer_size()
            .ok_or("webp output is too large")?;
        let mut buf = vec![0u8; size];
        decoder.read_image(&mut buf).map_err(|e| format!("webp: {e}"))?;
        let rgba = if size == (width as usize) * (height as usize) * 4 {
            buf
        } else {
            // RGB output: expand to RGBA.
            buf.chunks_exact(3)
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
                .collect()
        };
        return Ok((width, height, rgba));
    }
    decode_png(bytes)
}

/// Merges an extra animation group into the primary `AnimFile`. Existing
/// entries win so a model's main animations are never replaced by an extra
/// group that happens to reuse a name.
fn merge_anim_file(target: &mut AnimFile, source: AnimFile) {
    for (name, animation) in source.animations {
        target.animations.entry(name).or_insert(animation);
    }
}

/// Decrypts a `.ysm` file and builds a model entry from its `main.json`, `main.animation.json`
/// and `*.png` textures. `arm.json`/`arm.animation.json` are kept as files but not rendered yet.
pub fn load_ysm(id: &str, data: &[u8]) -> Result<ModelEntry, String> {
    crypto::read(data).and_then(|container| load_container(id, container))
        .map_err(|error| corruption_hint(data, error))
}

/// Uses the same validated source data and model parser on a cold or warm load.
pub fn load_ysm_cached(host: &dyn mod_api::ClientHost, key: &str, id: &str, data: &[u8]) -> Result<ModelEntry, String> {
    use crate::storage::DecodedCache;
    let digest = blake3::hash(data);
    let cache = DecodedCache::get(host.data_files(), key, digest.as_bytes());
    if let Some(cached) = cache {
        let version = cached.version;
        // V4 includes signatures and a chunk hash table. Re-run the original
        // verification using the original input, skipping only decompression
        // when a cached chunk matches its authenticated digest.
        let verified = if data.starts_with(b"\xef\xbb\xbfYSGP2\n\n") {
            crypto::read_v4_cached(data, Some(cached)).map(|c| crypto::Container { version:4, files:c.chunks })
        } else if !crate::signature::strict() &&
            (match version {
                1 | 2 => data.get(..4) == Some(b"YSGP") &&
                    data.get(4..8) == Some(version.to_be_bytes().as_slice()),
                3 => data.starts_with(b"\xef\xbb\xbfYSGP") ||
                    data.starts_with(b"YSGP\r\n\r\n") || data.starts_with(b"YSGP\n\n"),
                _ => false,
            }) {
            Ok(cached)
        } else {
            Err("unknown cache format".to_owned())
        };
        if let Ok(entry) = verified.and_then(|c| load_container(id, c)) {
            log::info!("ysm decoded-cache hit: {id}");
            return Ok(entry);
        }
        // A bad cache is never a loading failure: decode and validate the
        // original again; strict verification errors remain fatal.
        log::warn!("ysm decoded-cache rejected: {id}");
    }
    let container = crypto::read(data).map_err(|e| corruption_hint(data,e))?;
    // Complete the cache write before parsing so the serialized copy does not
    // overlap the geometry, controller, and texture allocations.
    if let Some(packet) = DecodedCache::encode(digest.as_bytes(), &container) {
        DecodedCache::put(host.data_files(), key, &packet);
    }
    let result = load_container(id, container).map_err(|e| corruption_hint(data,e));
    if result.is_ok() {
        log::info!("ysm decoded-cache cold: {id}");
    }
    result
}

/// Counts UTF-8 U+FFFD replacement-character sequences (`EF BF BD`). Files
/// round-tripped through a text-mode transfer (FTP ASCII mode, chat clients,
/// some web upload forms) have every invalid byte replaced with them — often
/// millions — while intact binary containers almost never contain one.
fn replacement_count(data: &[u8]) -> usize {
    data.windows(3).filter(|w| *w == [0xEF, 0xBF, 0xBD]).count()
}

/// Appends a friendly note to parse errors when the file looks like it was
/// mangled by a text-mode transfer.
fn corruption_hint(data: &[u8], error: String) -> String {
    let count = replacement_count(data);
    if count >= 4 {
        format!(
            "{error} — the file contains {count} U+FFFD replacement characters and was likely corrupted by a text-mode transfer; re-download it as binary"
        )
    } else {
        error
    }
}

fn load_container(id: &str, container: crypto::Container) -> Result<ModelEntry, String> {
    if container.version == 3 {
        let plain = container
            .files
            .first()
            .map(|(_, bytes)| bytes.as_slice())
            .unwrap_or(&[]);
        let content = crate::binary::parse(plain)?;
        let mut textures = content.textures;
        let mut geo = None;
        for (name, model) in content.models {
            if name == "main" {
                geo = Some(model);
            }
        }
        let mut geo = geo.ok_or("V3 container has no main model")?;
        // Legacy V3 containers keep weapon/hold poses in `arm` (their timelines
        // drive variables such as `v.hold_sword`) and roulette targets in
        // `extra`. Merge main first, then arm, then extra so every layer and
        // roulette key resolves; existing main animations still win on clashes.
        let mut anims = AnimFile::default();
        let mut arm_anims: Vec<(String, AnimFile)> = Vec::new();
        let mut extra_anims: Vec<(String, AnimFile)> = Vec::new();
        for (name, file) in content.anims {
            if name == "main" {
                merge_anim_file(&mut anims, file);
            } else if name == "arm" {
                arm_anims.push((name, file));
            } else if name == "extra" {
                extra_anims.push((name, file));
            }
        }
        for (_, file) in arm_anims {
            merge_anim_file(&mut anims, file);
        }
        for (_, file) in extra_anims {
            merge_anim_file(&mut anims, file);
        }
        let mut roulette = content.meta.roulette;
        // Encoded images are kept compressed; only a requested skin is decoded.
        // Raw RGBA already in V3 remains intact. Preserve source dimensions.
        textures.retain(Texture::can_decode);
        for texture in &mut textures {
            if texture.rgba.is_none() {
                if let Some((w,h))=image_size(&texture.png){texture.width=w;texture.height=h;}
            }
        }
        textures.sort_by(|a, b| a.name.cmp(&b.name));
        prioritize_default_texture(&mut textures, Some(&content.meta.default_texture));
        geo.width_scale = if content.meta.width_scale > 0.0 {
            content.meta.width_scale
        } else {
            geo.width_scale
        };
        geo.height_scale = if content.meta.height_scale > 0.0 {
            content.meta.height_scale
        } else {
            geo.height_scale
        };
        if geo.name.is_empty() {
            geo.name = content.meta.name.clone();
        }
        if geo.tips.is_empty() {
            geo.tips = content.meta.tips.clone();
        }
        if geo.authors.is_empty() {
            geo.authors = content.meta.authors.clone();
        }
        let mut controllers = crate::controller::ControllerFile::default();
        let mut physics = crate::physics::PhysicsBank::default();
        attach_extras(&container.files, &mut geo, &mut controllers, &mut physics, &mut roulette);
        controllers.controllers.extend(content.controllers.controllers);
        let display = if geo.name.is_empty() {
            id.to_owned()
        } else {
            geo.name.clone()
        };
        let parts = geo.build_parts();
        return Ok(ModelEntry {
            resident: true,
            id: id.to_owned(),
            display,
            geo,
            parts,
            anims,
            textures,
            controllers,
            physics,
            roulette,
        });
    }
    if container.version == 4 {
        let (mut geo, anims, mut textures) = crate::ysgp2::convert(&container.files)?;
        textures.retain(Texture::can_decode);
        for texture in &mut textures {
            if let Some((w,h))=image_size(&texture.png){texture.width=w;texture.height=h;}
        }
        textures.sort_by(|a, b| a.name.cmp(&b.name));
        let default_texture = default_texture_from_files(&container.files);
        prioritize_default_texture(&mut textures, default_texture.as_deref());
        let mut controllers = crate::controller::ControllerFile::default();
        let mut physics = crate::physics::PhysicsBank::default();
        let mut roulette = RouletteData::default();
        attach_extras(&container.files, &mut geo, &mut controllers, &mut physics, &mut roulette);
        let display = if geo.name.is_empty() {
            id.to_owned()
        } else {
            geo.name.clone()
        };
        let parts = geo.build_parts();
        return Ok(ModelEntry {
            resident: true,
            id: id.to_owned(),
            display,
            geo,
            parts,
            anims,
            textures,
            controllers: controllers,
            physics: physics,
            roulette,
        });
    }
    return load_files(id, container.files);
}

/// Loads a loose model file set (`main.json`, `main.animation.json`, PNG/WebP
/// textures) as found in V1/V2 containers, `.zip`/`.7z` archives and raw
/// model folders.
pub fn load_files(id: &str, files: Vec<(String, Vec<u8>)>) -> Result<ModelEntry, String> {
    let mut main_json: Option<&[u8]> = None;
    let mut anim_json: Option<&[u8]> = None;
    let mut arm_anim_json: Vec<&[u8]> = Vec::new();
    let mut extra_anim_json: Vec<&[u8]> = Vec::new();
    for (name, bytes) in &files {
        let lower = name.to_ascii_lowercase();
        let base = base_name(&lower);
        if base == "main.json" {
            main_json = Some(bytes.as_slice());
        } else if base == "main.animation.json" {
            anim_json = Some(bytes.as_slice());
        } else if base.ends_with(".animation.json") && base.contains("arm") {
            arm_anim_json.push(bytes.as_slice());
        } else if base.ends_with(".animation.json") && base.contains("extra") {
            extra_anim_json.push(bytes.as_slice());
        }
    }
    let main_json = main_json.ok_or("container has no main.json")?;
    let mut geo = geo::parse(&String::from_utf8_lossy(main_json))?;
    let mut anims = match anim_json {
        Some(bytes) => match anim::parse(&String::from_utf8_lossy(bytes)) {
            Ok(anims) => anims,
            Err(error) => {
                log::warn!("ysm: animations of {id}: {error}");
                AnimFile::default()
            }
        },
        None => AnimFile::default(),
    };
    for bytes in arm_anim_json {
        match anim::parse(&String::from_utf8_lossy(bytes)) {
            Ok(arm) => merge_anim_file(&mut anims, arm),
            Err(error) => log::warn!("ysm: arm animations of {id}: {error}"),
        }
    }
    for bytes in extra_anim_json {
        match anim::parse(&String::from_utf8_lossy(bytes)) {
            Ok(extra) => merge_anim_file(&mut anims, extra),
            Err(error) => log::warn!("ysm: extra animations of {id}: {error}"),
        }
    }
    let mut controllers = crate::controller::ControllerFile::default();
    let mut physics = crate::physics::PhysicsBank::default();
    let mut roulette = RouletteData::default();
    attach_extras(&files, &mut geo, &mut controllers, &mut physics, &mut roulette);
    let default_texture = default_texture_from_files(&files);
    // Move the encoded image buffers out of the archive instead of keeping
    // a second copy of every skin alongside the extracted files.
    let mut textures = Vec::new();
    for (name, bytes) in files {
        let lower = name.to_ascii_lowercase();
        let base = base_name(&lower);
        if [".png", ".webp", ".jpg", ".jpeg", ".avif"].iter().any(|ext| lower.ends_with(ext)) {
            match image_size(&bytes).or_else(|| (bytes.len() > 12 && &bytes[4..8] == b"ftyp").then_some((0, 0))) {
                Some((width, height)) => textures.push(Texture {
                    name: base,
                    png: bytes,
                    width,
                    height,
                    rgba: None,
                    decode_failed: false,
                }),
                None => log::warn!("ysm: texture {name} in {id}: unsupported image header"),
            }
        }
    }
    textures.sort_by(|a, b| a.name.cmp(&b.name));
    prioritize_default_texture(&mut textures, default_texture.as_deref());
    let display = if geo.name.is_empty() {
        id.to_owned()
    } else {
        geo.name.clone()
    };
    let parts = geo.build_parts();
    Ok(ModelEntry {
            resident: true,
        id: id.to_owned(),
        display,
        geo,
        parts,
        anims,
        textures,
        controllers,
        physics,
        roulette,
    })
}

#[cfg(test)]
mod lazy_texture_tests{
 use super::*;
 fn png()->Vec<u8>{let mut out=Vec::new();{let mut enc=png::Encoder::new(&mut out,2,1);enc.set_color(png::ColorType::Rgba);enc.set_depth(png::BitDepth::Eight);let mut w=enc.write_header().unwrap();w.write_image_data(&[1,2,3,4,5,6,7,8]).unwrap();}out}
 #[test]fn only_requested_texture_is_decoded_and_pixels_match(){
  let p=png();let mut textures=(0..20).map(|i|Texture{name:i.to_string(),png:p.clone(),width:2,height:1,rgba:None,decode_failed:false}).collect::<Vec<_>>();
  assert_eq!(image_size(&p),Some((2,1)));assert!(textures.iter().all(|t|t.rgba.is_none()));
  assert!(textures[7].ensure_decoded().unwrap());assert_eq!(textures[7].rgba.as_deref(),Some(&[1,2,3,4,5,6,7,8][..]));
  assert_eq!(textures.iter().filter(|t|t.rgba.is_some()).count(),1);
  assert!(textures[7].ensure_decoded().unwrap());
 }
 #[test]fn corrupt_texture_is_not_repeated_every_tick(){
  let mut t=Texture{name:"bad".into(),png:vec![1,2,3],width:0,height:0,rgba:None,decode_failed:false};
  assert!(t.ensure_decoded().is_err());assert!(!t.can_decode());assert!(!t.ensure_decoded().unwrap());
 }
}

#[test]
fn deferred_import_keeps_pixels_lossless_and_avoids_eager_decode(){
 let mut png=Vec::new();let shape=(512,512);
 {let mut enc=png::Encoder::new(&mut png,shape.0,shape.1);enc.set_color(png::ColorType::Rgba);enc.set_depth(png::BitDepth::Eight);
 let mut w=enc.write_header().unwrap();let pixels=(0..shape.0*shape.1*4).map(|i|(i.wrapping_mul(31)%251)as u8).collect::<Vec<_>>();w.write_image_data(&pixels).unwrap();}
 let start=std::time::Instant::now();
 let old=(0..12).map(|_|decode_image(&png).unwrap().2).collect::<Vec<_>>();
 let eager=start.elapsed();
 let start=std::time::Instant::now();
 let mut deferred=(0..12).map(|i|{let (width,height)=image_size(&png).unwrap();Texture{name:i.to_string(),png:png.clone(),width,height,rgba:None,decode_failed:false}}).collect::<Vec<_>>();
 let listing=start.elapsed();
 assert!(deferred[0].ensure_decoded().unwrap());
 let first=start.elapsed();
 assert_eq!(deferred[0].rgba.as_ref().unwrap(),&old[0]);
 assert_eq!(deferred.iter().filter(|t|t.rgba.is_some()).count(),1);
 eprintln!("12 synthetic 512x512 textures: eager={eager:?}, metadata-only={listing:?}, first selected decode={first:?}; decoded memory old={} new={}",12*512*512*4,512*512*4);
}

#[test]
fn oversized_texture_is_rejected_before_decode() {
    assert!(check_dimensions(2049,1).is_err());
    assert!(check_dimensions(2048,2048).is_ok());
}

