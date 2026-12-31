//! Model discovery and loading across the instance `data_files()` root and,
//! when built with the `global-dir` feature, the platform's global model
//! directory. A source can be a `.mxc` / `.ysm` container, a `.zip` / `.7z`
//! archive, or a raw model folder containing `ysm.json` or `main.json`.

use mod_api::{ClientHost, ConfigEntryKind, ConfigPath};
use serde_json::Value;

use crate::model::{self, ModelEntry};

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
                // Private generated cache and access stamps are not source models.
                if folder.is_empty() && root == Root::Local &&
                    matches!(name.as_str(), "decoded-cache-v1" | "cache") { continue; }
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
            if host.data_files().stat(&path).ok().flatten().is_some_and(|s|s.len>(64<<20)) {return Err("model file exceeds 64 MiB".into());}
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
        let remaining=MAX_BYTES-out.iter().map(|(_,b)|b.len()).sum::<usize>();
        if entry.size()>remaining as u64 {return Err("archive exceeds 64 MiB".into());}
        let mut buf=Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(&mut entry,(remaining+1) as u64),&mut buf).map_err(|e|e.to_string())?;
        if buf.len()>remaining {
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
            if out.len()>=MAX_FILES {return Ok(false);}
            let remaining=MAX_BYTES-out.iter().map(|(_,b)|b.len()).sum::<usize>();
            let mut buf=Vec::new();
            std::io::Read::read_to_end(&mut std::io::Read::take(reader,(remaining+1) as u64),&mut buf).map_err(crate::sevenz::Error::io)?;
            if buf.len()>remaining {return Err(crate::sevenz::Error::other("archive exceeds 64 MiB"));}
            out.push((name,buf));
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
    // Map manifest references by index first, then move the original byte
    // buffers once. The old normalizer discarded every controller, extra
    // animation, physics file and ysm.json itself.
    let resolve=|wanted:&str|files.iter().position(|(name,_)|{
        let want=wanted.trim_start_matches("./").to_ascii_lowercase();
        let name=name.trim_start_matches("./").to_ascii_lowercase();
        name==want||name.ends_with(&format!("/{want}"))
    });
    let player=manifest.pointer("/files/player");
    let mut names:Vec<Option<String>>=vec![None;files.len()];
    let mut map=|path:&str,alias:&str|{
        if let Some(i)=resolve(path){if names[i].is_none(){names[i]=Some(alias.to_owned());}true}else{false}
    };
    if let Some(path)=player.and_then(|p|p.pointer("/model/main")).and_then(Value::as_str){
        if !map(path,"main.json"){log::warn!("ysm: manifest main model missing: {path}");}
    }
    if let Some(anim)=player.and_then(|p|p.get("animation")).and_then(Value::as_object){
        if let Some(path)=anim.get("main").and_then(Value::as_str){
            if !map(path,"main.animation.json"){log::warn!("ysm: declared main animation missing: {path}");}
        }
        for (i,(key,val)) in anim.iter().filter(|(k,_)|k.as_str()!="main").enumerate(){
            if let Some(path)=val.as_str(){
                let alias=if key.contains("arm"){format!("arm_{i}.animation.json")}else{format!("extra_{i}.animation.json")};
                if !map(path,&alias){log::warn!("ysm: declared animation {key} missing: {path}");}
            }
        }
    }
    if let Some(controllers)=player.and_then(|p|p.get("animation_controllers")).and_then(Value::as_array){
        for (i,path) in controllers.iter().filter_map(Value::as_str).enumerate(){
            if !map(path,&format!("controller_{i}.json")){log::warn!("ysm: declared controller missing: {path}");}
        }
    }
    if let Some(textures)=player.and_then(|p|p.get("texture")).and_then(Value::as_array){
        for (i,path) in textures.iter().filter_map(Value::as_str).enumerate(){let _=map(path,&format!("texture_{i}.png"));}
    }
    drop(map);
    // Fallback older manifests with conventional paths and keep extras,
    // standalone controllers and the actual metadata/physics.
    let main_mapped=names.iter().any(|name|name.as_deref()==Some("main.json"));
    let anim_mapped=names.iter().any(|name|name.as_deref()==Some("main.animation.json"));
    let mut out=Vec::new();
    for ((name,bytes),alias) in files.into_iter().zip(names){
        let lower=name.to_ascii_lowercase();
        let base=base_name(&lower);
        if let Some(alias)=alias{out.push((alias,bytes));}
        else if (base=="main.json"&&!main_mapped) || (base=="main.animation.json"&&!anim_mapped) || base=="ysm.json"
         || (base.ends_with(".animation.json")&&(base.contains("arm")||base.contains("extra")))
         || (lower.contains("controller")&&lower.ends_with(".json"))||lower.ends_with("physics.json")
         || [".png",".webp",".jpg",".jpeg",".avif"].iter().any(|ext|lower.ends_with(ext)){
            out.push((name,bytes));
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
        return model::load_ysm_cached(host, key, &id, bytes);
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

#[cfg(test)]
mod tests {
 use super::*;
 #[test]
 fn declared_player_animations_and_controller_are_not_discarded(){
  let files=vec![
   ("ysm.json",r#"{"metadata":{"name":"demo"},"files":{"player":{"model":{"main":"geo/a.json"},"animation":{"main":"anim/stand.json","extra":"anim/dance.json","arm":"anim/held.json"},"animation_controllers":["logic/brain.json"]}},"properties":{"extra_animation":{"dance":"Dance"}}}"#),
   ("geo/a.json",r#"{"minecraft:geometry":[{"description":{"identifier":"geometry.demo","texture_width":16,"texture_height":16},"bones":[{"name":"body","pivot":[0,0,0]}]}]}"#),
   ("geo/vehicle/main.json",r#"invalid"#),
   ("anim/stand.json",r#"{"animations":{"idle":{"loop":true,"bones":{"body":{"rotation":[0,0,1]}}}}}"#),
   ("anim/dance.json",r#"{"animations":{"dance":{"loop":true,"bones":{"body":{"rotation":[0,10,0]}}}}}"#),
   ("anim/held.json",r#"{"animations":{"hold_mainhand:sword":{"loop":true,"bones":{"body":{"rotation":[10,0,0]}}}}}"#),
   ("logic/brain.json",r#"{"animation_controllers":{"controller.animation.test":{"initial_state":"standing","states":{"standing":{"animations":["idle"]}}}}}"#),
  ].into_iter().map(|(p,b)|(p.to_owned(),b.as_bytes().to_vec())).collect();
  let (files,_)=normalize_files(files);
  assert_eq!(files.iter().filter(|(n,_)|n.ends_with("main.json")).count(),1);
  let e=model::load_files("demo",files).unwrap();
  assert!(e.anims.get("idle").is_some()&&e.anims.get("dance").is_some()&&e.anims.get("hold_mainhand:sword").is_some());
  assert_eq!(e.controllers.controllers.len(),1);assert_eq!(e.roulette.entries.len(),1);
 }
 #[test]
 fn missing_animation_is_not_invented(){
  let files=vec![("ysm.json",r#"{"files":{"player":{"model":{"main":"main.json"},"animation":{"main":"missing.json"}}}}"#),("main.json",r#"{"minecraft:geometry":[{"description":{"identifier":"geometry.demo","texture_width":16,"texture_height":16},"bones":[{"name":"body","pivot":[0,0,0]}]}]}"#)].into_iter().map(|(n,v)|(n.to_owned(),v.as_bytes().to_vec())).collect();
  let (files,_)=normalize_files(files);
  let e=model::load_files("demo",files).unwrap();assert!(e.anims.animations.is_empty());
 }
}
