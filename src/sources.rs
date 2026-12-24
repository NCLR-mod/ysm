//! Model discovery and loading across the instance `data_files()` root and,
//! when built with the `global-dir` feature, the platform's global model
//! directory. A source can be a `.mxc` / `.ysm` container, a `.zip` / `.7z`
//! archive, or a raw model folder containing `ysm.json` or `main.json`.

use mod_api::{ClientHost, ConfigEntryKind, ConfigPath};
use serde_json::Value;

use crate::model::{self, ModelEntry, Texture};

const MAX_DEPTH: usize = 8;
const MAX_ENTRIES: usize = 2048;
const MAX_FILES: usize = 256;
const MAX_BYTES: usize = 64 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    Local,
    #[cfg(feature = "global-dir")]
    Global,
}

impl Root {
    fn prefix(self) -> &'static str {
        match self {
            Root::Local => "local/",
            #[cfg(feature = "global-dir")]
            Root::Global => "global/",
        }
    }
}

fn split_key(key: &str) -> (Root, &str) {
    #[cfg(feature = "global-dir")]
    if let Some(rel) = key.strip_prefix("global/") {
        return (Root::Global, rel);
    }
    let rel = key.strip_prefix("local/").unwrap_or(key);
    (Root::Local, rel)
}

/// Stable id for a discovered source, keeping global and instance models beside
/// each other even when they carry the same file name.
pub(crate) fn model_id_of(key: &str) -> String {
    let (_, rel) = split_key(key);
    let lower = rel.to_ascii_lowercase();
    for ext in [".ysm", ".mxc", ".zip", ".7z"] {
        if let Some(base) = lower.strip_suffix(ext) {
            return format!("{}{base}", key_prefix(key));
        }
    }
    // A raw folder is keyed by its manifest file.
    let rel = rel.rsplit_once('/').map_or(rel, |(dir, _)| dir);
    format!("{}{rel}", key_prefix(key))
}

fn key_prefix(key: &str) -> &str {
    #[cfg(feature = "global-dir")]
    if key.starts_with("global/") {
        return "global/";
    }
    "local/"
}

fn is_model_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".mxc", ".ysm", ".zip", ".7z"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Lists one folder page from either root.
fn page(host: &dyn ClientHost, root: Root, folder: &str, after: Option<&str>) -> Vec<(String, bool, u64)> {
    let limit = 256;
    match root {
        Root::Local => {
            let path = if folder.is_empty() {
                ConfigPath::root()
            } else {
                let Ok(path) = ConfigPath::new(folder) else {
                    return Vec::new();
                };
                path
            };
            match host.data_files().list(&path, after, limit) {
                Ok(entries) => entries
                    .into_iter()
                    .map(|e| (e.name, e.stat.kind == ConfigEntryKind::Folder, e.stat.modified_millis))
                    .collect(),
                Err(error) => {
                    log::warn!("ysm: cannot list local folder {folder:?}: {error}");
                    Vec::new()
                }
            }
        }
        #[cfg(feature = "global-dir")]
        Root::Global => match host.global_model_files(folder, after, limit) {
            Ok(entries) => entries
                .into_iter()
                .map(|e| (e.name, e.stat.kind == ConfigEntryKind::Folder, e.stat.modified_millis))
                .collect(),
            Err(error) => {
                if folder.is_empty() {
                    // A platform without the global directory simply has none.
                    log::info!("ysm: global model directory unavailable: {error}");
                } else {
                    log::warn!("ysm: cannot list global folder {folder:?}: {error}");
                }
                Vec::new()
            }
        },
    }
}

fn find_manifest_stamp(host: &dyn ClientHost, root: Root, folder: &str) -> Option<(String, u64)> {
    for (name, is_dir, modified) in page(host, root, folder, None) {
        if is_dir {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower == "ysm.json" || lower == "main.json" {
            return Some((name, modified));
        }
    }
    None
}

fn scan_root(host: &dyn ClientHost, root: Root, folder: &str, out: &mut Vec<(String, u64)>, depth: usize) {
    if depth > MAX_DEPTH || out.len() >= MAX_ENTRIES {
        return;
    }
    let mut after: Option<String> = None;
    loop {
        let entries = page(host, root, folder, after.as_deref());
        if entries.is_empty() {
            break;
        }
        for (name, is_dir, modified) in entries {
            after = Some(name.clone());
            let rel = if folder.is_empty() {
                name.clone()
            } else {
                format!("{folder}/{name}")
            };
            if is_dir {
                if let Some((manifest, stamp)) = find_manifest_stamp(host, root, &rel) {
                    // A raw model folder is a model boundary: do not descend.
                    let key = format!("{}{rel}/{manifest}", root.prefix());
                    out.push((key, stamp.max(modified)));
                } else {
                    scan_root(host, root, &rel, out, depth + 1);
                }
            } else if is_model_file(&name) {
                out.push((format!("{}{rel}", root.prefix()), modified));
            }
            if out.len() >= MAX_ENTRIES {
                return;
            }
        }
    }
}

/// Discovers all model sources in both roots.
pub(crate) fn scan(host: &dyn ClientHost) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    scan_root(host, Root::Local, "", &mut out, 0);
    #[cfg(feature = "global-dir")]
    scan_root(host, Root::Global, "", &mut out, 0);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Reads one file by its discovered key.
pub(crate) fn read(host: &dyn ClientHost, key: &str) -> Result<Vec<u8>, String> {
    let (root, rel) = split_key(key);
    match root {
        Root::Local => {
            let path = ConfigPath::new(rel).map_err(|e| e.to_string())?;
            host.data_files().read(&path).map_err(|e| e.to_string())
        }
        #[cfg(feature = "global-dir")]
        Root::Global => host.read_global_model_file(rel).map_err(|e| e.to_string()),
    }
}

fn read_rel(host: &dyn ClientHost, root: Root, rel: &str) -> Result<Vec<u8>, String> {
    let key = format!("{}{rel}", root.prefix());
    read(host, &key)
}

fn collect_folder(
    host: &dyn ClientHost,
    root: Root,
    folder: &str,
    out: &mut Vec<(String, Vec<u8>)>,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH || out.len() >= MAX_FILES {
        return Ok(());
    }
    let mut after: Option<String> = None;
    loop {
        let entries = page(host, root, folder, after.as_deref());
        if entries.is_empty() {
            break;
        }
        for (name, is_dir, _) in entries {
            after = Some(name.clone());
            let rel = if folder.is_empty() {
                name.clone()
            } else {
                format!("{folder}/{name}")
            };
            if is_dir {
                collect_folder(host, root, &rel, out, depth + 1)?;
            } else {
                let bytes = read_rel(host, root, &rel)?;
                if out.iter().map(|(_, b)| b.len()).sum::<usize>() + bytes.len() > MAX_BYTES {
                    return Err("raw model folder exceeds 64 MiB".into());
                }
                out.push((rel, bytes));
                if out.len() >= MAX_FILES {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

fn extract_zip(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        if !entry.is_file() {
            continue;
        }
        let name = entry.name().to_owned();
        if name.contains("..") || name.starts_with('/') {
            continue;
        }
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut buf).map_err(|e| e.to_string())?;
        if out.iter().map(|(_, b)| b.len()).sum::<usize>() + buf.len() > MAX_BYTES {
            return Err("archive exceeds 64 MiB".into());
        }
        out.push((name, buf));
        if out.len() >= MAX_FILES {
            break;
        }
    }
    Ok(out)
}

fn extract_7z(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut archive = crate::sevenz::SevenZReader::new(
        std::io::Cursor::new(bytes),
        bytes.len() as u64,
        crate::sevenz::Password::from(""),
    )
    .map_err(|e| e.to_string())?;
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    archive
        .for_each_entries(|entry, reader| {
            if entry.is_directory() {
                return Ok(true);
            }
            let name = entry.name().to_owned();
            if name.contains("..") || name.starts_with('/') {
                return Ok(true);
            }
            let mut buf = Vec::new();
            std::io::copy(reader, &mut buf).map_err(crate::sevenz::Error::io)?;
            if out.len() < MAX_FILES
                && out.iter().map(|(_, b)| b.len()).sum::<usize>() + buf.len() <= MAX_BYTES
            {
                out.push((name, buf));
            }
            Ok(true)
        })
        .map_err(|e| e.to_string())?;
    Ok(out)
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn find_file<'a>(files: &'a [(String, Vec<u8>)], wanted: &str) -> Option<&'a (String, Vec<u8>)> {
    let wanted = wanted.trim_start_matches("./").to_ascii_lowercase();
    files.iter().find(|(name, _)| {
        let name = name.trim_start_matches("./").to_ascii_lowercase();
        name == wanted || name.ends_with(&format!("/{wanted}"))
    })
}

/// Maps a 3.0 raw model folder's `ysm.json` references onto the `main.json` /
/// `main.animation.json` / texture layout `model::load_files` expects.
fn normalize_files(files: Vec<(String, Vec<u8>)>) -> (Vec<(String, Vec<u8>)>, Option<Value>) {
    let manifest = find_file(&files, "ysm.json")
        .and_then(|(_, bytes)| serde_json::from_slice::<Value>(bytes).ok());
    let Some(manifest) = manifest else {
        return (files, None);
    };
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    let player = manifest.pointer("/files/player");
    let model_path = player
        .and_then(|p| p.pointer("/model/main"))
        .and_then(Value::as_str);
    let anim_path = player
        .and_then(|p| p.pointer("/animation/main"))
        .and_then(Value::as_str);
    let textures: Vec<&str> = player
        .and_then(|p| p.get("texture"))
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    if let Some((_, bytes)) = model_path.and_then(|p| find_file(&files, p)) {
        out.push(("main.json".into(), bytes.clone()));
    }
    if let Some((_, bytes)) = anim_path.and_then(|p| find_file(&files, p)) {
        out.push(("main.animation.json".into(), bytes.clone()));
    } else if let Some((_, bytes)) = files
        .iter()
        .find(|(name, _)| name.to_ascii_lowercase().ends_with("main.animation.json"))
    {
        out.push(("main.animation.json".into(), bytes.clone()));
    }
    for (i, path) in textures.iter().enumerate() {
        if let Some((_, bytes)) = find_file(&files, path) {
            out.push((format!("texture_{i}.png"), bytes.clone()));
        }
    }
    // Keep all other PNG/WebP textures so loose folders with no declared list still work.
    let declared: Vec<*const u8> = textures
        .iter()
        .filter_map(|t| find_file(&files, t))
        .map(|(_, b)| b.as_ptr())
        .collect();
    for (name, bytes) in &files {
        let lower = name.to_ascii_lowercase();
        if (lower.ends_with(".png") || lower.ends_with(".webp"))
            && !declared.contains(&bytes.as_ptr())
        {
            out.push((name.clone(), bytes.clone()));
        }
    }
    (out, Some(manifest))
}

fn apply_manifest(mut entry: ModelEntry, manifest: Option<&Value>) -> ModelEntry {
    let Some(manifest) = manifest else {
        return entry;
    };
    let meta = manifest.get("metadata");
    if let Some(name) = meta.and_then(|m| m.get("name")).and_then(Value::as_str)
        && !name.is_empty()
    {
        entry.display = name.to_owned();
        entry.geo.name = name.to_owned();
    }
    if let Some(tips) = meta.and_then(|m| m.get("tips")).and_then(Value::as_str) {
        entry.geo.tips = tips.to_owned();
    }
    if let Some(authors) = meta.and_then(|m| m.get("authors")).and_then(Value::as_array) {
        let names: Vec<&str> = authors
            .iter()
            .filter_map(|a| a.get("name").and_then(Value::as_str))
            .collect();
        if !names.is_empty() {
            entry.geo.authors = names.join(", ");
        }
    }
    entry
}

/// Loads a discovered source into a renderable model.
pub(crate) fn load(host: &dyn ClientHost, key: &str, bytes: &[u8]) -> Result<ModelEntry, String> {
    let id = model_id_of(key);
    let (root, rel) = split_key(key);
    let lower = rel.to_ascii_lowercase();
    if lower.ends_with(".mxc") || lower.ends_with(".ysm") {
        return model::load_ysm(&id, bytes);
    }
    let mut files = if lower.ends_with(".zip") {
        extract_zip(bytes)?
    } else if lower.ends_with(".7z") {
        extract_7z(bytes)?
    } else {
        // Raw folder key: `<folder>/ysm.json` or `<folder>/main.json`.
        let folder = rel.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut files = Vec::new();
        collect_folder(host, root, folder, &mut files, 0)?;
        files
    };
    if files.is_empty() {
        return Err("no model files found".into());
    }
    let (normalized, manifest) = normalize_files(files);
    let manifest = manifest.clone();
    files = normalized;
    let mut entry = model::load_files(&id, files)?;
    // Raw folders with `ysm.json` may declare more than one texture variant;
    // keep the declared order instead of alphabetical order.
    entry = apply_manifest(entry, manifest.as_ref());
    Ok(entry)
}


/// Snapshot of a model id as a safe, portable single file name.
pub(crate) fn safe_file_name(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}
