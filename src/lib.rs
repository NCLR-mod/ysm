//! Yes Steve Model for Horizon: a port of the legacy YSM player-model mod.
//!
//! It loads `.ysm` models (legacy YSGP V1/V2 containers) from the mod's `data_files()` root
//! (`horizon-mod-data/ysm/`), decrypts them, decodes their textures into dynamic textures and
//! draws the model in place of the vanilla player in `render_player_pre`. The in-game screen
//! (`Y`) lists the loaded models, lets the player select one or cycle its texture, and has an
//! "Import .ysm" button that asks the launcher for its native file picker
//! (`ClientHost::pick_data_files`).
mod anim;
mod avif;
mod controller;
mod events;
mod physics;
mod render_ext;
mod signature;
mod sound;
mod storage;
mod ysm_commands;
mod binary;
mod city;
mod crypto;
mod geo;
mod math;
mod model;
mod molang;
mod ysgp2;
mod render;
mod semaweave;
mod sevenz;
mod preview;
mod sources;

use mod_api::{
    ClientHost, ClientTickPreEvent, ConfigPath, DataFileImport,
    DynamicTextureError, EquipmentSlot, Flow, GuiEntity, GuiEntityLook, GuiEntityView, Host, Hooks, Identifier,
    KeyRegistration, Registrar, RegistrationContext, RenderHandEvent, RenderPlayerPreEvent,
    ScreenCharTypedPreEvent, ScreenKeyPressedPreEvent, ScreenMouseButtonPressedPreEvent,
    ScreenMouseButtonReleasedPreEvent, ScreenMouseDraggedPreEvent, ScreenMouseScrolledPreEvent,
    ScreenRenderPostEvent, SettingSpec, Text,
};
use mod_api::prelude::*;
use mod_api::client::widgets::{Button, Outcome, TextField, Widgets, WidgetId};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// This mod's id (its namespace, data folder and key registrations).
const MOD: &str = "ysm";
/// The key that opens the model picker; holding it opens the animation ring.
const KEY_MENU: &str = "menu";
/// How long Y must be held before the animation ring menu opens.
const LONG_PRESS_MS: u64 = 450;
/// Number of animation sectors per page on the ring menu.
const RING_SLOTS: usize = 8;
/// The saved selection in the mod's data folder.
const SELECTION_FILE: &str = "selection.json";
/// A dynamic texture may be at most this wide (the atlas half's cap).
const MAX_TEXTURE_SIDE: u32 = 2048;
/// How many ticks to poll for the native picker's outcome after asking for it.
const IMPORT_POLL_TICKS: u32 = 600;

static CLOSE_REQUIRED: AtomicBool = AtomicBool::new(false);
/// The last millis a tick heartbeat was logged at.
static HEARTBEAT: AtomicU64 = AtomicU64::new(0);
fn state_heartbeat() -> &'static AtomicU64 {
    &HEARTBEAT
}

struct ActiveTextures {
    model: String,
    texture: usize,
    sprite: String,
    mirror: Option<String>,
}

/// One model-grid thumbnail uploaded as a dynamic texture.
struct CardPreview {
    model: String,
    texture: usize,
    width: u32,
    height: u32,
}

/// Last high-resolution frame of the selected model, kept on the CPU so
/// reopening the picker (or switching back to a texture) can show it at once
/// without rasterising synchronously.
struct PreviewCache {
    model: String,
    texture: usize,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// A chunked preview frame currently being rasterised across client ticks.
struct PreviewJobState {
    model: String,
    texture: usize,
    job: preview::RasterJob,
}

/// A chunked model-card thumbnail currently being rasterised.
struct CardJobState {
    slot: usize,
    model: String,
    texture: usize,
    job: preview::RasterJob,
}

/// A finished card thumbnail kept in memory so revisiting a page or reopening
/// the picker does not have to render the model again.
struct CardThumbCache {
    model: String,
    texture: usize,
    pixels: Vec<u8>,
}

struct State {
    loaded: bool,
    models: Vec<model::ModelEntry>,
    /// File name -> modified millis last seen.
    seen: HashMap<String, u64>,
    pending: VecDeque<String>,
    card_failures: std::collections::HashSet<String>,
    work_tick: u64,
    selected: Option<String>,
    texture_index: usize,
    active: Option<ActiveTextures>,
    texture_retry: Option<(String, usize, u64)>,
    anims: HashMap<u32, render::AnimMemory>,
    import_poll: u32,
    import_status: Option<String>,
    saved_at: u64,
    dirty: bool,
    /// Live pose diagnostics for the menu's debug line: (age, walk_speed, on_ground, anim name, tick).
    pose_debug: Option<(f64, f32, bool, String, f64)>,
    /// Full pose of the local player's latest world render, so the menu's
    /// preview uses exactly the same animation/state as the body in the world.
    preview_pose: Option<render::PoseInput>,
    /// The preview image the GUI atlas holds: (model id, texture index, width, height).
    preview_uploaded: Option<(String, usize, u32, u32)>,
    /// Last millis the animated selected-model preview was rasterised.
    preview_last: u64,
    /// Static model-grid thumbnails for the visible cards (one slot per card).
    card_previews: Vec<Option<CardPreview>>,
    /// Chunked preview frame being rasterised for the selected model.
    preview_job: Option<PreviewJobState>,
    /// Last completed preview frame kept on the CPU for instant redisplay.
    preview_cache: Option<PreviewCache>,
    /// Chunked thumbnail being rasterised for one model card.
    card_job: Option<CardJobState>,
    /// Completed card thumbnails, kept across pages/menu openings.
    card_cache: Vec<CardThumbCache>,
    /// Recent pose samples, one every 250 ms of rendered frames: (anim, on_ground, walk_speed).
    /// The menu summarizes them, so a walk's data survives until the player can look.
    pose_history: Vec<(String, bool, f32)>,
    /// The last `host.millis()` a pose line was logged at.
    last_pose_log: u64,
    /// The model-picker screen state (`PlayerModelScreen`).
    page: usize,
    star_only: bool,
    stars: Vec<String>,
    widgets: Option<ScreenWidgets>,
    /// Versioned preferences: per-feature toggles and animation override.
    settings: HashMap<String, bool>,
    /// Per-model optional extra-part keys the player enabled; absent/empty
    /// means only the character body (`AllBody`) is shown.
    parts_enabled: HashMap<String, Vec<String>>,
    anim_override: Option<String>,
    /// Animation ring menu opened by holding Y: true while it is active.
    quick_menu: bool,
    /// Paged animation list index (shared by the Y action tab and ring menu).
    action_page: usize,
    /// Paged extra-parts list index in the Y parts tab.
    part_page: usize,
    /// Long-press state for Y: short press toggles the model picker, holding
    /// it opens the animation ring menu.
    y_down_seen: bool,
    y_hold_start: Option<u64>,
    y_hold_fired: bool,
    y_click_pending: bool,
    /// Last sampled local attack charge and the millis until which an attack
    /// swing (for `v.swing_sword` / `swing:sword`) is considered active.
    swing_prev_strength: f32,
    swing_until: u64,
    /// Two-pool cache occupancy and the last maintenance timestamp.
    cache_stats: storage::CacheStats,
    last_cache_sweep: u64,
    /// Active menu tab: 0 models, 1 settings, 2 animation roulette, 3 debug, 4 extra parts.
    tab: u8,
    /// Original YSM roulette navigation: classification path (empty = root)
    /// and one page index per level (root has slot 0).
    ring_path: Vec<String>,
    ring_pages: Vec<usize>,
    /// Config button id whose forms are open in the right column, plus scroll.
    ring_config: Option<String>,
    ring_config_scroll: f32,
    /// Active range slider being dragged: (config button id, form index).
    ring_drag: Option<(String, usize)>,
    /// Original roulette "锁定：开/关" toggle (moving interrupts the played
    /// roulette animation while unlocked).
    roulette_locked: bool,
    /// The current animation override came from the roulette wheel rather than
    /// the model picker's action list.
    roulette_anim: bool,
    /// Config form variable values per model id (canonical `variable.xxx`).
    config_values: HashMap<String, HashMap<String, f64>>,
    /// Recorded physics snapshots (one JSON line per sample) for offline review.
    physics_frames: Vec<String>,
    last_physics_record: u64,
    /// Last container Ed25519 verification status.
    signature_status: Option<signature::Status>,
}

/// The screen's widget group plus the ids this screen cares about, rebuilt
/// when the screen size changes (the widgets hold absolute rects).
struct ScreenWidgets {
    group: Widgets,
    search: WidgetId,
    prev: WidgetId,
    next: WidgetId,
    rect: [f32; 4],
}

impl ysm_commands::CommandState for State {
    fn models(&self) -> &[model::ModelEntry] { &self.models }
    fn selected(&self) -> Option<&str> { self.selected.as_deref() }
    fn texture_index(&self) -> usize { self.texture_index }
    fn select_model(&mut self, model: &str, texture: usize) {
        if self.selected.as_deref()!=Some(model){self.anims.clear();invalidate_preview(self);}
        self.selected = Some(model.to_owned());
        self.texture_index = texture;
        self.settings.insert("enabled".to_owned(), true);
        self.anim_override = None;
        self.roulette_anim = false;
        self.dirty = true;
    }
    fn mark_reload(&mut self) {
        self.seen.clear();
        self.pending.clear();
        self.card_failures.clear();
        self.models.clear();
        self.card_cache.clear();
        self.loaded = false;
    }
    fn reset_physics(&mut self) {
        let physics = self.models.iter()
            .find(|m| Some(m.id.as_str()) == self.selected.as_deref())
            .map(|m| m.physics.clone())
            .unwrap_or_default();
        for memory in self.anims.values_mut() { memory.physics = physics.clone(); }
    }
    fn debug(&self) -> bool { DEBUG.load(Ordering::Relaxed) }
    fn set_debug(&mut self, value: bool) { DEBUG.store(value, Ordering::Relaxed); }
    fn physics_frames(&self) -> &[String] { &self.physics_frames }
}

static DEBUG: AtomicBool = AtomicBool::new(false);

impl Default for State {
    fn default() -> Self {
        Self {
            loaded: false,
            models: Vec::new(),
            seen: HashMap::new(),
            pending: VecDeque::new(),
            card_failures: std::collections::HashSet::new(),
            work_tick: 0,
            selected: None,
            texture_index: 0,
            active: None,
            texture_retry: None,
            anims: HashMap::new(),
            import_poll: 0,
            import_status: None,
            saved_at: 0,
            dirty: false,
            pose_debug: None,
            preview_pose: None,
            preview_uploaded: None,
            preview_last: 0,
            card_previews: (0..CARDS_VISIBLE).map(|_| None).collect(),
            preview_job: None,
            preview_cache: None,
            card_job: None,
            card_cache: Vec::new(),
            pose_history: Vec::new(),
            last_pose_log: 0,
            page: 0,
            star_only: false,
            stars: Vec::new(),
            widgets: None,
            settings: HashMap::new(),
            parts_enabled: HashMap::new(),
            anim_override: None,
            quick_menu: false,
            action_page: 0,
            part_page: 0,
            y_down_seen: false,
            y_hold_start: None,
            y_hold_fired: false,
            y_click_pending: false,
            swing_prev_strength: 0.0,
            swing_until: 0,
            cache_stats: storage::CacheStats::default(),
            last_cache_sweep: 0,
            tab: 0,
            ring_path: Vec::new(),
            ring_pages: vec![0],
            ring_config: None,
            ring_config_scroll: 0.0,
            ring_drag: None,
            roulette_locked: false,
            roulette_anim: false,
            config_values: HashMap::new(),
            physics_frames: Vec::new(),
            last_physics_record: 0,
            signature_status: None,
        }
    }
}

/// Reads a boolean setting from versioned preferences, falling back to the
/// engine setting or `default`.
fn pref_bool(state: &State, host: &dyn ClientHost, key: &str, default: bool) -> bool {
    state
        .settings
        .get(key)
        .copied()
        .or_else(|| host.setting_bool(key))
        .unwrap_or(default)
}

/// Molang variables set by the active model's roulette config forms.
pub(crate) fn extra_vars_for_state(state: &State) -> Vec<(String, f64)> {
    let Some(id) = state.selected.as_deref() else {
        return Vec::new();
    };
    state
        .config_values
        .get(id)
        .map(|values| values.iter().map(|(k, v)| (k.clone(), *v)).collect())
        .unwrap_or_default()
}

/// Picks the animation layers for a frame, honouring the roulette's manual
/// override when the model has that animation.
fn choose_with_override<'a>(
    entry: &'a model::ModelEntry,
    memory: &mut render::AnimMemory,
    pose: &render::PoseInput,
    vars: &mut crate::molang::Vars<'_>,
    now: f64,
    override_name: Option<&str>,
) -> Vec<render::ActiveLayer<'a>> {
    render::choose_with_override(
        &entry.anims,
        &entry.controllers,
        memory,
        pose,
        vars,
        now,
        override_name,
    )
}

/// Maps an item's registry id to YSM's `InnerClassify.getItemType` hold
/// category (`sword`, `axe`, `bow`, ...). Empty hand is `empty`; items with no
/// special hold pose return `""` (the arm animation is simply not added).
fn item_hold_kind(id: &str) -> &'static str {
    let lower = id.to_ascii_lowercase();
    let name = lower.rsplit(':').next().unwrap_or(lower.as_str());
    if name == "air" {
        return "empty";
    }
    if name == "sword" || name.ends_with("_sword") {
        return "sword";
    }
    if name.ends_with("_axe") {
        return "axe";
    }
    if name.ends_with("_pickaxe") {
        return "pickaxe";
    }
    if name.ends_with("_shovel") {
        return "shovel";
    }
    if name.ends_with("_hoe") {
        return "hoe";
    }
    if name == "bow" {
        return "bow";
    }
    if name == "crossbow" {
        return "crossbow";
    }
    if name == "shield" || name.ends_with("_shield") {
        return "shield";
    }
    if name == "trident" {
        return "spear";
    }
    if name == "fishing_rod" || name.ends_with("_fishing_rod") {
        return "fishing_rod";
    }
    ""
}

/// Builds the full pose/state snapshot for a rendered player from the render
/// event's MobRender plus the client's entity, living and equipment queries.
fn player_pose(host: &dyn ClientHost, player: &mod_api::MobRender<'_>) -> render::PoseInput {
    let mut pose = render::PoseInput {
        age: f64::from(player.age),
        head_yaw: player.head_yaw,
        pitch: player.pitch,
        body_yaw: player.body_yaw,
        walk_speed: player.walk_speed,
        walk_position: player.walk_position,
        hurt_time: player.hurt_time,
        death_time: player.death_time,
        on_ground: player.on_ground,
        ..render::PoseInput::default()
    };
    let Some(entity) = host.entity(player.id) else {
        return pose;
    };
    if let Some(pose_name) = entity.pose(host) {
        pose.pose = pose_name;
    }
    pose.sprinting = entity.is_sprinting(host).unwrap_or(false);
    pose.crouching = entity.is_crouching(host).unwrap_or(false);
    pose.sitting = entity.is_sitting(host).unwrap_or(false);
    pose.in_water = entity.is_in_water(host).unwrap_or(false);
    if let Some(living) = host.living(entity) {
        pose.gliding = living.is_gliding(host).unwrap_or(false);
        pose.sleeping = living.is_sleeping(host).unwrap_or(false);
        pose.sitting |= living.is_in_sitting_pose(host).unwrap_or(false);
        pose.climbing = living.is_climbing(host).unwrap_or(false);
        pose.jumping = living.is_jumping(host).unwrap_or(false);
        pose.health = living.health(host).unwrap_or(20.0);
        pose.has_helmet = living.equipment(host, EquipmentSlot::Head).is_some();
        pose.has_chest_plate = living.equipment(host, EquipmentSlot::Chest).is_some();
        pose.has_leggings = living.equipment(host, EquipmentSlot::Legs).is_some();
        pose.has_boots = living.equipment(host, EquipmentSlot::Feet).is_some();
        pose.hold_kind = match living.equipment(host, EquipmentSlot::MainHand) {
            Some(stack) => item_hold_kind(&stack.item().id(host)).to_owned(),
            None => "empty".to_owned(),
        };
        pose.offhand_kind = match living.equipment(host, EquipmentSlot::OffHand) {
            Some(stack) => item_hold_kind(&stack.item().id(host)).to_owned(),
            None => "empty".to_owned(),
        };
        let remaining = living.item_use_remaining(host).unwrap_or(0);
        pose.using_item = remaining > 0;
    }
    if let Some(vehicle) = entity.vehicle(host) {
        pose.riding = true;
        if let Some(kind) = vehicle.kind(host) {
            let kind_id = kind.id(host).to_ascii_lowercase();
            pose.riding_boat = kind_id.contains("boat") || kind_id.contains("raft");
            pose.riding_pig = kind_id.contains("pig");
        }
    }
    pose
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(|error| error.into_inner());
    let state = guard.get_or_insert_with(State::default);
    f(state)
}

/// The menu preview's dynamic texture id and pixel size. The left preview box
/// is ~117×151 GUI pixels; on tablets (GUI scale 3–4) that is 350–600 physical
/// pixels, so rasterising at 384×480 keeps it crisp instead of visibly blurred.
const PREVIEW_ID: &str = "ysm:preview/selected";
const PREVIEW_W: u32 = 384;
const PREVIEW_H: u32 = 480;
/// Delay between animated preview frames (the actual frame is spread across
/// several ticks when its rasterisation exceeds one tick's pixel budget).
const PREVIEW_INTERVAL_MS: u64 = 180;
/// Approximate pixel fill work allowed per client tick for preview animation.
const PREVIEW_PIXEL_BUDGET: u32 = 100_000;
/// Approximate pixel fill work allowed per client tick for a card thumbnail.
const CARD_PIXEL_BUDGET: u32 = 100_000;
/// How many finished card thumbnails to keep on the CPU.
const CARD_CACHE_MAX: usize = 24;

/// Marks the animated preview as needing a fresh render and cancels any
/// in-flight chunked render (used after selecting/switching models/textures,
/// toggling parts, or changing the animation override).
fn invalidate_preview(state: &mut State) {
    state.preview_last = 0;
    state.preview_job = None;
    state.preview_cache = None;
}

/// (Re)rasters the selected model into the GUI atlas for the menu's animated
/// preview. Called from the tick while the menu is open (20 Hz, never per
/// render frame). The first frame of a selection is rendered once so the
/// preview appears immediately; later animation frames are split into small
/// per-tick rasterisation steps so a heavy model cannot stall the picker.
fn ensure_preview_uploaded(host: &mut dyn ClientHost) {
    let millis = host.millis();
    // What the preview should show right now.
    let wanted = with_state(|state| {
        let Some(model_id) = state.selected.clone() else {
            return None;
        };
        let Some(index) = state.models.iter().position(|model| model.id == model_id) else {
            return None;
        };
        let textures = &state.models[index].textures;
        if textures.is_empty() {
            return None;
        }
        let texture_index = state.texture_index.min(textures.len() - 1);
        Some((model_id, texture_index))
    });
    let Some((model_id, texture_index)) = wanted else {
        let had = with_state(|state| {
            state.preview_job = None;
            state.preview_uploaded.take().is_some()
        });
        if had {
            if let Ok(identifier) = Identifier::parse(PREVIEW_ID) {
                let _ = host.free_dynamic_texture(&identifier);
            }
        }
        return;
    };

    // Only discard a genuinely stale image or job. When the first frame
    // is pending, keep advancing its rasterisation instead of restarting it.
    let stale = with_state(|state| {
        if state.preview_job.as_ref().is_some_and(|j|j.model!=model_id||j.texture!=texture_index){
            state.preview_job=None;
            state.preview_last=0;
        }
        let stale=state.preview_uploaded.as_ref().is_some_and(|(id,tex,..)|id!=&model_id||*tex!=texture_index);
        if stale{state.preview_uploaded=None;state.preview_last=0;}
        stale
    });
    if stale {
        if let Ok(identifier)=Identifier::parse(PREVIEW_ID){let _=host.free_dynamic_texture(&identifier);}
    }

    let uploaded = with_state(|state| state.preview_uploaded.is_some());
    if !uploaded {
        // Reuse the last completed frame for this selection (e.g. reopening
        // the menu) so the preview appears instantly without any raster work.
        let cached = with_state(|state| -> Option<PreviewCache> {
            let matches = state.preview_cache.as_ref().is_some_and(|cache| {
                cache.model == model_id
                    && cache.texture == texture_index
                    && cache.width == PREVIEW_W
                    && cache.height == PREVIEW_H
            });
            if matches { state.preview_cache.take() } else { None }
        });
        if let Some(cache) = cached {
            let Ok(identifier) = Identifier::parse(PREVIEW_ID) else { return; };
            let _ = host.free_dynamic_texture(&identifier);
            match host.create_dynamic_texture(&identifier, cache.width, cache.height, &cache.pixels) {
                Ok(()) => {
                    with_state(|state| {
                        state.preview_uploaded = Some((
                            cache.model.clone(),
                            cache.texture,
                            cache.width,
                            cache.height,
                        ));
                        state.preview_last = millis;
                        state.preview_cache = Some(cache);
                    });
                    return;
                }
                Err(error) => {
                    log::warn!("ysm: preview upload failed: {error}");
                    with_state(|state| state.preview_cache = Some(cache));
                }
            }
        }
    }

    // Animated update: advance at most one bounded rasterisation chunk this
    // tick. The next chunk continues next tick, so a 30k-quad model never
    // freezes the picker for tens of milliseconds at once.
    let mut completed: Option<PreviewCache> = None;
    with_state(|state| {
        if let Some(job_state) = state.preview_job.as_ref()
            && (job_state.model != model_id || job_state.texture != texture_index)
        {
            state.preview_job = None;
            state.preview_last = 0;
        }
        if let Some(mut job_state) = state.preview_job.take() {
            if let Some(index) = state
                .models
                .iter()
                .position(|model| model.id == job_state.model)
            {
                let entry = &state.models[index];
                if job_state.texture < entry.textures.len() {
                    let texture = &entry.textures[job_state.texture];
                    let rgba = texture
                        .rgba
                        .as_ref()
                        .map(|rgba| (rgba.as_slice(), texture.width, texture.height));
                    if job_state.job.step(&entry.geo, rgba, PREVIEW_PIXEL_BUDGET) {
                        completed = Some(PreviewCache {
                            model: job_state.model,
                            texture: job_state.texture,
                            width: job_state.job.width(),
                            height: job_state.job.height(),
                            pixels: job_state.job.into_pixels(),
                        });
                    } else {
                        state.preview_job = Some(job_state);
                    }
                }
            }
            return;
        }
        if state.preview_last!=0 && millis.saturating_sub(state.preview_last) < PREVIEW_INTERVAL_MS {
            return;
        }
        let Some(index) = state.models.iter().position(|model| model.id == model_id) else {
            return;
        };
        // Decode only the selected skin, once. Do not show a gray
        // placeholder that would be incorrectly cached as the actual model.
        let texture=&mut state.models[index].textures[texture_index];
        if texture.rgba.is_none() {
            match texture.ensure_decoded(){
                Ok(true)=>{},Ok(false)=>return,
                Err(error)=>{log::warn!("ysm: selected preview texture failed: {error}");return}
            }
            // Decoding is the expensive work for this tick. Raster next tick.
            return;
        }
        let pose = render_ext::player_pose(&*host, state);
        let entry = &state.models[index];
        let textures = &entry.textures;
        let texture_index = state.texture_index.min(textures.len() - 1);
        let texture = &textures[texture_index];
        let rgba = texture
            .rgba
            .as_ref()
            .map(|rgba| (rgba.as_slice(), texture.width, texture.height));
        let hidden = hidden_part_roots(state, entry);
        let memory = state.anims.entry(2).or_default();
        let values = render::base_vars(&pose, pose.age - memory.start);
        let mut vars = crate::molang::Vars::new(&values);
        render::apply_extra_vars(&mut vars, &pose);
        let animation = choose_with_override(
            entry,
            memory,
            &pose,
            &mut vars,
            millis as f64,
            state.anim_override.as_deref(),
        );
        let mut physics = crate::physics::PhysicsBank::default();
        let mut job = preview::prepare(
            &entry.geo,
            &animation,
            &pose,
            &mut physics,
            PREVIEW_W,
            PREVIEW_H,
            if hidden.is_empty() { None } else { Some(hidden.as_slice()) },
        );
        let width = job.width();
        let height = job.height();
        if job.step(&entry.geo, rgba, PREVIEW_PIXEL_BUDGET) {
            completed = Some(PreviewCache {
                model: model_id,
                texture: texture_index,
                width,
                height,
                pixels: job.into_pixels(),
            });
        } else {
            state.preview_job = Some(PreviewJobState {
                model: model_id,
                texture: texture_index,
                job,
            });
        }
    });
    if let Some(cache) = completed {
        let Ok(identifier) = Identifier::parse(PREVIEW_ID) else { return; };
        let result=if with_state(|state|state.preview_uploaded.is_some()){host.update_dynamic_texture(&identifier,cache.width,cache.height,&cache.pixels)}else{host.create_dynamic_texture(&identifier,cache.width,cache.height,&cache.pixels)};
        match result {
            Ok(()) => {
                with_state(|state| {
                    state.preview_uploaded =
                        Some((cache.model.clone(), cache.texture, cache.width, cache.height));
                    // Leave the actual refresh interval after completing a
                    // frame; avoid continuously saturating the client tick.
                    state.preview_last = millis;
                    state.preview_cache = Some(cache);
                });
            }
            Err(error) => {
                log::warn!("ysm: preview upload failed: {error}");
                with_state(|state| state.preview_last = millis);
            }
        }
    }
}

fn card_preview_id(slot: usize) -> String {
    format!("ysm:preview/card{slot}")
}

fn release_card_previews(host: &mut dyn ClientHost) {
    let mut ids = Vec::new();
    with_state(|state| {
        for slot in 0..state.card_previews.len() {
            if state.card_previews[slot].take().is_some() {
                ids.push(card_preview_id(slot));
            }
        }
    });
    for id in ids {
        if let Ok(id) = Identifier::parse(&id) {
            let _ = host.free_dynamic_texture(&id);
        }
    }
}

/// Rasterises static thumbnails for the visible model cards. Finished
/// thumbnails are cached on the CPU, and a new one is built in bounded
/// per-tick rasterisation chunks, so browsing pages and reopening the picker
/// stay smooth even for heavy models.
fn ensure_card_previews(host: &mut dyn ClientHost) {
    let now = host.millis() as f64;
    let desired = with_state(|state| -> Vec<(usize, String, usize)> {
        let mut out = Vec::new();
        if state.tab != 0 {
            return out;
        }
        let listed = filtered(state);
        let pages = max_page(listed.len()) + 1;
        let page = state.page.min(pages - 1);
        let first = page * CARDS_VISIBLE;
        for slot in 0..CARDS_VISIBLE {
            let Some(model_index) = listed.get(first + slot) else {
                break;
            };
            let entry = &state.models[*model_index];
            if entry.textures.is_empty() {
                if state.card_cache.iter().any(|c|c.model==entry.id && c.texture==0) {
                    out.push((slot,entry.id.clone(),0));
                }
                continue;
            }
            let texture = if state.selected.as_deref() == Some(entry.id.as_str()) {
                state.texture_index.min(entry.textures.len() - 1)
            } else {
                0
            };
            if entry.textures[texture].can_decode(){out.push((slot, entry.id.clone(), texture));}
        }
        out
    });
    let mut free_ids = Vec::new();
    with_state(|state| {
        for slot in 0..state.card_previews.len() {
            let wanted = desired.iter().any(|(s, model, texture)| {
                *s == slot
                    && state.card_previews[slot]
                        .as_ref()
                        .is_some_and(|preview| preview.model == *model && preview.texture == *texture)
            });
            if !wanted && state.card_previews[slot].take().is_some() {
                free_ids.push(card_preview_id(slot));
            }
        }
        if let Some(job) = state.card_job.as_ref()
            && !desired.iter().any(|(slot, model, texture)| {
                *slot == job.slot && *model == job.model && *texture == job.texture
            })
        {
            state.card_job = None;
        }
    });
    for id in free_ids {
        if let Ok(id) = Identifier::parse(&id) {
            let _ = host.free_dynamic_texture(&id);
        }
    }

    // 1. Upload already-rendered thumbnails from the CPU cache.
    let mut cached_uploads: Vec<(usize, String, usize, Vec<u8>)> = Vec::new();
    let mut missing: Vec<(usize, String, usize)> = Vec::new();
    with_state(|state| {
        for (slot, model, texture) in &desired {
            if state.card_previews[*slot]
                .as_ref()
                .is_some_and(|preview| preview.model == *model && preview.texture == *texture)
            {
                continue;
            }
            if let Some(hit) = state
                .card_cache
                .iter()
                .find(|cache| cache.model == *model && cache.texture == *texture)
            {
                if cached_uploads.is_empty(){cached_uploads.push((*slot,model.clone(),*texture,hit.pixels.clone()));}
            } else {
                missing.push((*slot, model.clone(), *texture));
            }
        }
    });
    let uploaded_cached = !cached_uploads.is_empty();
    for (slot, model, texture, pixels) in cached_uploads {
        let id = card_preview_id(slot);
        let Ok(identifier) = Identifier::parse(&id) else { continue; };
        match host.create_dynamic_texture(&identifier, CARD_PREVIEW_W, CARD_PREVIEW_H, &pixels) {
            Ok(()) => {
                with_state(|state| {
                    state.card_previews[slot] = Some(CardPreview {
                        model,
                        texture,
                        width: CARD_PREVIEW_W,
                        height: CARD_PREVIEW_H,
                    });
                });
            }
            Err(error) => log::warn!("ysm: card preview upload failed: {error}"),
        }
    }

    if uploaded_cached { return; }
    // 2. Build at most one missing thumbnail per tick, split over ticks by the
    // same bounded rasterisation steps as the animated preview.
    let mut completed: Option<(usize, String, usize, Vec<u8>)> = None;
    with_state(|state| {
        if state.card_job.is_none() {
            let next = missing.into_iter().find(|(slot, model, texture)| {
                !state.card_previews[*slot]
                    .as_ref()
                    .is_some_and(|preview| preview.model == *model && preview.texture == *texture)
            });
            if let Some((slot, model, texture)) = next
                && let Some(index) = state.models.iter().position(|entry| entry.id == model)
            {
                let decoded = {
                    let entry = &mut state.models[index];
                    if texture >= entry.textures.len() {
                        false
                    } else {
                        let tex = &mut entry.textures[texture];
                        if tex.rgba.is_none() {
                            if let Err(error)=tex.ensure_decoded(){log::warn!("ysm: decode {model} card texture: {error}");}
                            return; // keep decoding and raster in separate ticks
                        }
                        tex.rgba.is_some()
                    }
                };
                if decoded {
                    let mut pose = render_ext::player_pose(&*host, state);
                    pose.extra_vars.clear();
                    let entry = &state.models[index];
                    let texture_ref = &entry.textures[texture];
                    let rgba = texture_ref
                        .rgba
                        .as_ref()
                        .map(|rgba| (rgba.as_slice(), texture_ref.width, texture_ref.height));
                    let mut memory = render::AnimMemory::default();
                    let values = render::base_vars(&pose, 0.0);
                    let mut vars = crate::molang::Vars::new(&values);
                    let animation =
                        choose_with_override(entry, &mut memory, &pose, &mut vars, now, None);
                    let mut physics = crate::physics::PhysicsBank::default();
                    let hidden: Vec<usize> = entry
                        .parts
                        .iter()
                        .flat_map(|part| part.roots.iter().copied())
                        .collect();
                    let job = preview::prepare(
                        &entry.geo,
                        &animation,
                        &pose,
                        &mut physics,
                        CARD_PREVIEW_W,
                        CARD_PREVIEW_H,
                        if hidden.is_empty() { None } else { Some(hidden.as_slice()) },
                    );
                    state.card_job = Some(CardJobState {
                        slot,
                        model,
                        texture,
                        job,
                    });
                }
            }
        }
        if let Some(mut job_state) = state.card_job.take() {
            if let Some(index) = state
                .models
                .iter()
                .position(|entry| entry.id == job_state.model)
            {
                let entry = &state.models[index];
                if job_state.texture < entry.textures.len() {
                    let texture = &entry.textures[job_state.texture];
                    let rgba = texture
                        .rgba
                        .as_ref()
                        .map(|rgba| (rgba.as_slice(), texture.width, texture.height));
                    if job_state.job.step(&entry.geo, rgba, CARD_PIXEL_BUDGET) {
                        completed = Some((
                            job_state.slot,
                            job_state.model,
                            job_state.texture,
                            job_state.job.into_pixels(),
                        ));
                    } else {
                        state.card_job = Some(job_state);
                    }
                }
            }
        }
    });
    if let Some((slot, model, texture, pixels)) = completed {
        let id=card_preview_id(slot);
        let uploaded=if let Ok(identifier)=Identifier::parse(&id) {
            let _=host.free_dynamic_texture(&identifier);
            host.create_dynamic_texture(&identifier,CARD_PREVIEW_W,CARD_PREVIEW_H,&pixels).is_ok()
        } else {false};
        with_state(|state| {
            if uploaded {
                state.card_previews[slot]=Some(CardPreview{model:model.clone(),texture,width:CARD_PREVIEW_W,height:CARD_PREVIEW_H});
            }
            if let Some(existing)=state.card_cache.iter_mut().find(|c|c.model==model && c.texture==texture) {
                existing.pixels=pixels;
            } else {
                if state.card_cache.len()>=CARD_CACHE_MAX {state.card_cache.remove(0);}
                state.card_cache.push(CardThumbCache{model,texture,pixels});
            }
        });
    }
}

const DECODED_TEXTURE_CACHE_BYTES:usize=16<<20;
fn trim_decoded_textures(state:&mut State){
 let mut total=state.models.iter().flat_map(|m|&m.textures).filter(|t|!t.png.is_empty()).filter_map(|t|t.rgba.as_ref()).map(Vec::len).sum::<usize>();
 if total<=DECODED_TEXTURE_CACHE_BYTES{return}
 let selected=state.selected.as_deref();
 let card=state.card_job.as_ref().map(|j|(j.model.as_str(),j.texture));
 for model in &mut state.models{
  for (index,t) in model.textures.iter_mut().enumerate(){
   if total<=DECODED_TEXTURE_CACHE_BYTES{return}
   if t.png.is_empty()||(selected==Some(model.id.as_str())&&index==state.texture_index)||card==Some((model.id.as_str(),index)){continue}
   if let Some(pixels)=t.rgba.take(){total=total.saturating_sub(pixels.len());}
  }
 }
}
fn enabled(state: &State, host: &dyn ClientHost) -> bool {
    pref_bool(state, host, "enabled", true)
}

// ---------------------------------------------------------------------------
// Files and selection
// ---------------------------------------------------------------------------

fn data_path(name: &str) -> Option<ConfigPath> {
    ConfigPath::new(name).ok()
}

fn load_selection(host: &dyn ClientHost) -> storage::Preferences {
    storage::Preferences::load(host)
}

fn save_selection(host: &dyn ClientHost, state: &State) {
    let prefs = storage::Preferences {
        model: state.selected.clone(),
        texture: state.texture_index,
        stars: state.stars.clone(),
        settings: state.settings.clone(),
        parts_enabled: state.parts_enabled.clone(),
        anim_override: state.anim_override.clone(),
        legacy_texture: false,
    };
    prefs.save(host);
}

/// Extra part keys the player enabled for one model.
fn enabled_parts<'a>(state: &'a State, model_id: &str) -> &'a [String] {
    state
        .parts_enabled
        .get(model_id)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn part_is_enabled(state: &State, model_id: &str, key: &str) -> bool {
    enabled_parts(state, model_id).iter().any(|item| item == key)
}

fn toggle_part(state: &mut State, model_id: &str, key: &str) {
    let list = state.parts_enabled.entry(model_id.to_owned()).or_default();
    if let Some(position) = list.iter().position(|item| item == key) {
        list.remove(position);
    } else {
        list.push(key.to_owned());
    }
    invalidate_preview(state);
    state.dirty = true;
}

fn set_model_parts(state: &mut State, model_id: &str, keys: Vec<String>) {
    state.parts_enabled.insert(model_id.to_owned(), keys);
    invalidate_preview(state);
    state.dirty = true;
}

/// Roots of every optional part that is currently off for `entry`; hidden by
/// default so imported models only show the character body.
pub(crate) fn hidden_part_roots(state: &State, entry: &model::ModelEntry) -> Vec<usize> {
    let enabled = enabled_parts(state, &entry.id);
    let mut roots = Vec::new();
    for part in &entry.parts {
        if !enabled.iter().any(|key| key == &part.key) {
            roots.extend_from_slice(&part.roots);
        }
    }
    roots
}

/// Only the selected model and a visible card may request a full import.
fn pop_import(pending: &mut std::collections::VecDeque<String>, selected: Option<&str>, card: Option<&str>, tick: u64) -> Option<String> {
    if tick % 5 != 0 { return None; }
    if let Some(index) = pending.iter().position(|name| Some(sources::model_id_of(name).as_str()) == selected) {
        return pending.remove(index);
    }
    if tick % 10 == 0 {
        if let Some(index) = pending.iter().position(|name| Some(sources::model_id_of(name).as_str()) == card) {
            return pending.remove(index);
        }
    }
    None
}

fn visible_cards(state: &State, full_catalog: bool) -> Vec<String> {
    if !full_catalog || state.tab != 0 { return Vec::new(); }
    let listed = filtered(state);
    let first = state.page.min(max_page(listed.len())) * CARDS_VISIBLE;
    listed.iter().skip(first).take(CARDS_VISIBLE).map(|i|state.models[*i].id.clone()).collect()
}

/// Keep only the equipped model and one in-flight visible thumbnail.
fn prune_residents(state: &mut State, visible: &[String]) -> Option<String> {
    let selected = state.selected.as_deref();
    let mut card = None;
    for entry in &mut state.models {
        if !entry.resident || selected == Some(entry.id.as_str()) { continue; }
        let has_thumb = state.card_cache.iter().any(|c|c.model==entry.id && c.texture==0);
        if card.is_none() && visible.contains(&entry.id) && !has_thumb && entry.textures.first().is_some_and(|t|t.can_decode()) {
            card = Some(entry.id.clone());
            continue;
        }
        let id=entry.id.clone();
        if !entry.textures.first().is_some_and(|t|t.can_decode()) {state.card_failures.insert(id.clone());}
        let display=entry.display.clone();
        *entry=model::ModelEntry::placeholder(id.clone(),display);
        if state.card_job.as_ref().is_some_and(|j|j.model==id) {state.card_job=None;}
        if let Some(key)=state.seen.keys().find(|k|sources::model_id_of(k)==id) {
            if !state.pending.contains(key) {state.pending.push_back(key.clone());}
        }
    }
    if card.is_some() {return None;}
    visible.iter().find(|id| selected!=Some(id.as_str())
        && !state.card_failures.contains(*id)
        && !state.card_cache.iter().any(|c|c.model==**id && c.texture==0)
        && state.pending.iter().any(|k|sources::model_id_of(k)==**id)).cloned()
}

#[test]
fn import_queue_only_selects_visible_or_selected() {
    let mut q = std::collections::VecDeque::from(["local/a.ysm".to_owned(), "local/b.ysm".to_owned(), "local/c.ysm".to_owned()]);
    assert_eq!(pop_import(&mut q, Some("local/b"), None, 4), None);
    assert_eq!(pop_import(&mut q, Some("local/b"), None, 5).as_deref(), Some("local/b.ysm"));
    assert_eq!(pop_import(&mut q, None, None, 20), None);
    assert_eq!(pop_import(&mut q, None, Some("local/c"), 30).as_deref(), Some("local/c.ysm"));
    assert_eq!(q.len(),1);
}

#[test]
fn catalog_never_keeps_unselected_models_in_game() {
    let mut state=State::default();
    queue_files(&mut state, (0..30).map(|i|(format!("local/model{i}.ysm"),1)).collect());
    assert_eq!(state.models.len(),30);
    assert!(state.models.iter().all(|m|!m.resident));
    state.selected=Some("local/model0".into());
    for m in &mut state.models {m.resident=true;}
    prune_residents(&mut state,&[]);
    assert_eq!(state.models.iter().filter(|m|m.resident).count(),1);
    assert_eq!(state.models.len(),30);
    assert_eq!(state.models.iter().find(|m|m.resident).unwrap().id,"local/model0");
}

#[test]
fn thumbnail_residency_releases_real_pixel_allocations() {
    let mut state=State::default();
    queue_files(&mut state,(0..4).map(|i|(format!("local/model{i}.ysm"),1)).collect());
    state.selected=Some("local/model0".into());
    for m in &mut state.models {
        m.resident=true;
        m.textures.push(model::Texture{name:"skin".into(),png:vec![],width:256,height:256,rgba:Some(vec![42;256*256*4]),decode_failed:false});
    }
    let visible=vec!["local/model1".into(),"local/model2".into(),"local/model3".into()];
    assert_eq!(prune_residents(&mut state,&visible),None);
    assert_eq!(state.models.iter().filter(|m|m.resident).count(),2);
    assert_eq!(state.models.iter().map(|m|m.textures.len()).sum::<usize>(),2);
    state.card_cache.push(CardThumbCache{model:"local/model1".into(),texture:0,pixels:vec![1;4]});
    assert_eq!(prune_residents(&mut state,&visible).as_deref(),Some("local/model2"));
    assert_eq!(state.models.iter().filter(|m|m.resident).count(),1);
    assert_eq!(state.card_cache[0].pixels,vec![1;4]);
    assert!(state.pending.iter().any(|k|sources::model_id_of(k)=="local/model1"));
}

/// Queues `.ysm` files not seen yet (or changed since) for parsing.
fn queue_files(state: &mut State, files: Vec<(String, u64)>) {
    for (name, modified) in files {
        let previous = state.seen.get(&name).copied();
        if previous == Some(modified) {
            continue;
        }
        state.seen.insert(name.clone(), modified);
        state.card_failures.remove(&sources::model_id_of(&name));
        if previous.is_some() {
            let id = sources::model_id_of(&name);
            state.models.retain(|model| model.id != id);
            state.card_cache.retain(|cache| cache.model != id);
            if state.preview_cache.as_ref().is_some_and(|cache| cache.model == id) {
                state.preview_cache = None;
            }
            if state.preview_job.as_ref().is_some_and(|job| job.model == id) {
                invalidate_preview(state);
            }
            if state.card_job.as_ref().is_some_and(|job| job.model == id) {
                state.card_job = None;
            }
        }
        let id=sources::model_id_of(&name);
        if !state.models.iter().any(|m|m.id==id) {
            let display=id.rsplit('/').next().unwrap_or(&id).to_owned();
            state.models.push(model::ModelEntry::placeholder(id,display));
        }
        if !state.pending.contains(&name) {
            if state.selected.as_deref()==Some(sources::model_id_of(&name).as_str()){state.pending.push_front(name);}else{state.pending.push_back(name);}
        }
    }
    state.models.sort_by(|a,b|a.id.cmp(&b.id));
}

fn model_id_of(file_name: &str) -> String {
    let lower = file_name.to_ascii_lowercase();
    lower
        .strip_suffix(".ysm")
        .unwrap_or(&lower)
        .to_owned()
}

// ---------------------------------------------------------------------------
// Dynamic textures
// ---------------------------------------------------------------------------

fn free_textures(host: &mut dyn ClientHost, active: &ActiveTextures) {
    if let Ok(id) = Identifier::parse(&active.sprite) {
        let _ = host.free_dynamic_texture(&id);
    }
    if let Some(mirror) = &active.mirror
        && let Ok(id) = Identifier::parse(mirror)
    {
        let _ = host.free_dynamic_texture(&id);
    }
}

fn create_texture(
    host: &mut dyn ClientHost,
    id: &str,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), DynamicTextureError> {
    let Ok(identifier) = Identifier::parse(id) else {
        return Err(DynamicTextureError::NotOwned);
    };
    host.create_dynamic_texture(&identifier, width, height, rgba)
}

/// Creates the selected model's texture and its optional mirrored copy. A
/// 2048×2048 skin is exactly the 16 MiB dynamic-texture budget of one mod, so
/// creating it while menu preview textures exist fails with `OverBudget` (and
/// `NoSlot` if the atlas half is fragmented). Retry at half resolution when
/// that happens; the model stays visible instead of reporting a failure.
fn upload_selected_texture(
    host: &mut dyn ClientHost,
    sprite: &str,
    width: u32,
    height: u32,
    rgba: &[u8],
    uses_mirror: bool,
) -> Result<(u32, u32, Option<String>), DynamicTextureError> {
    let mut w = width;
    let mut h = height;
    let mut scaled: Option<Vec<u8>> = None;
    let budget_bytes = 16u64 << 20;
    if uses_mirror {
        while (w as u64) * (h as u64) * 8 > budget_bytes && (w > 64 || h > 64) {
            let nw = (w / 2).max(1);
            let nh = (h / 2).max(1);
            let source = scaled.as_deref().unwrap_or(rgba);
            scaled = Some(model::downscale_rgba(w, h, source, nw, nh));
            w = nw;
            h = nh;
        }
    }
    loop {
        let pixels = scaled.as_deref().unwrap_or(rgba);
        match create_texture(host, sprite, w, h, pixels) {
            Ok(()) => {
                let mut mirror = None;
                if uses_mirror {
                    let mirror_id = format!("{sprite}_m");
                    let flipped = model::flip_horizontal(w, h, pixels);
                    if create_texture(host, &mirror_id, w, h, &flipped).is_ok() {
                        mirror = Some(mirror_id);
                    }
                }
                return Ok((w, h, mirror));
            }
            Err(error) => {
                let retryable = match &error {
                    DynamicTextureError::TooLarge
                    | DynamicTextureError::OverBudget
                    | DynamicTextureError::NoSlot => true,
                    _ => false,
                };
                if !retryable || (w <= 64 && h <= 64) {
                    return Err(error);
                }
                let nw = (w / 2).max(1);
                let nh = (h / 2).max(1);
                let source = scaled.as_deref().unwrap_or(rgba);
                scaled = Some(model::downscale_rgba(w, h, source, nw, nh));
                w = nw;
                h = nh;
                log::warn!("ysm: retrying {sprite} at {w}x{h} after {error:?}");
            }
        }
    }
}

/// Makes sure the dynamic textures of the selected model and its chosen texture exist.
fn activate_textures(host: &mut dyn ClientHost, state: &mut State) {
    // While the picker is open the mod's 16 MiB dynamic-texture budget is
    // reserved for the preview and card thumbnails. The world model is
    // re-activated as soon as the screen closes.
    if host.mod_screen() == Some(MOD) {
        return;
    }
    if !enabled(state, host) {
        if let Some(active) = state.active.take() {
            free_textures(host, &active);
        }
        return;
    }
    let Some(model_id) = state.selected.clone() else {
        if let Some(active) = state.active.take() {
            free_textures(host, &active);
        }
        return;
    };
    let Some(index) = state.models.iter().position(|model| model.id == model_id) else {
        if let Some(active) = state.active.take() {
            free_textures(host, &active);
        }
        return;
    };
    let textures = state.models[index].textures.len();
    if textures == 0 {
        if let Some(active) = state.active.take() {
            free_textures(host, &active);
        }
        return;
    }
    if state.texture_index >= textures {
        state.texture_index = 0;
    }
    let texture_index = state.texture_index;
    let now = host.millis();
    if state.texture_retry.as_ref().is_some_and(|(model, texture, after)| {
        model == &model_id && *texture == texture_index && now < *after
    }) {
        return;
    }
    state.texture_retry = None;
    if let Some(active) = &state.active
        && active.model == model_id
        && active.texture == texture_index
    {
        return;
    }
    if let Some(active) = state.active.take() {
        free_textures(host, &active);
    }
    let (name, width, height, uses_mirror) = {
        let entry = &state.models[index];
        let texture = &entry.textures[texture_index];
        (
            texture.name.clone(),
            texture.width,
            texture.height,
            entry.geo.uses_mirror,
        )
    };
    if width > MAX_TEXTURE_SIDE || height > MAX_TEXTURE_SIDE {
        // Bad texture metadata must not generate a warning every client tick.
        state.texture_retry = Some((model_id.clone(), texture_index, now.saturating_add(2000)));
        log::warn!(
            "ysm: texture {name} of {model_id} is {width}x{height}, over the {MAX_TEXTURE_SIDE} cap"
        );
        state.import_status = Some(format!("贴图 {name} 尺寸过大"));
        return;
    }
    let decoded = {
        let entry = &mut state.models[index];
        let texture = &mut entry.textures[texture_index];
        if texture.rgba.is_none() {
            if let Err(error)=texture.ensure_decoded(){log::warn!("ysm: decode {name} of {model_id}: {error}");}
            // Upload on the next tick instead of doubling the decode stall.
            return;
        }
        texture.rgba.is_some()
    };
    if !decoded || state.models[index].textures[texture_index].width==0 || state.models[index].textures[texture_index].height==0 || state.models[index].textures[texture_index].width>MAX_TEXTURE_SIDE || state.models[index].textures[texture_index].height>MAX_TEXTURE_SIDE {
        return;
    }
    let sprite = model::sprite_id(&model_id, &name);
    // Feed the decoded buffer to the host without cloning all 16 MiB first.
    let upload = {
        let entry = &state.models[index];
        let texture = &entry.textures[texture_index];
        let rgba = texture.rgba.as_deref().unwrap_or(&[]);
        upload_selected_texture(
            host,
            &sprite,
            texture.width,
            texture.height,
            rgba,
            uses_mirror,
        )
    };
    match upload {
        Ok((_width, _height, mirror)) => {
            // The GPU owns the uploaded pixels; encoded skins can be decoded on demand.
            let texture=&mut state.models[index].textures[texture_index];
            if !texture.png.is_empty() {texture.rgba=None;}
            state.active = Some(ActiveTextures {
                model: model_id,
                texture: texture_index,
                sprite,
                mirror,
            });
            if state
                .import_status
                .as_deref()
                .is_some_and(|status| status.starts_with("贴图创建失败"))
            {
                state.import_status = None;
            }
        }
        Err(error) => {
            state.texture_retry = Some((model_id.clone(), texture_index, now.saturating_add(2000)));
            log::warn!("ysm: cannot create texture {sprite} for {model_id}: {error:?}");
            state.import_status = Some(format!("贴图创建失败：{error:?}"));
        }
    }
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

fn start_import(host: &dyn ClientHost) {
    let extensions = vec![
        "ysm".to_owned(),
        "mxc".to_owned(),
        "zip".to_owned(),
        "7z".to_owned(),
    ];
    if host.pick_data_files(MOD, &extensions) {
        with_state(|state| {
            state.import_poll = IMPORT_POLL_TICKS;
            state.import_status = Some("正在选择文件…".to_owned());
        });
    } else {
        with_state(|state| state.import_status = Some("无法打开文件选择器".to_owned()));
    }
}

// ---------------------------------------------------------------------------
// Screen layout — Yes Steve Model's `PlayerModelScreen` (420x235)
// ---------------------------------------------------------------------------

/// The whole picker: a 135-wide left strip, a 3-pixel gap and the main area.
/// Everything below is the original layout scaled down for phone screens.
const UI_SCALE: f32 = 0.9;
const PANEL_W: f32 = 500.0 * UI_SCALE;
const PANEL_H: f32 = 320.0 * UI_SCALE;
const CARD_W: f32 = 58.0 * UI_SCALE;
const CARD_H: f32 = 98.0 * UI_SCALE;
const CARD_STEP_X: f32 = 62.0 * UI_SCALE;
const CARD_STEP_Y: f32 = 102.0 * UI_SCALE;
const CARD_LABEL_H: f32 = 26.0 * UI_SCALE;
const CARDS_VISIBLE: usize = 10;
/// Card thumbnail dynamic texture size (about 1:1 with the physical card
/// image on tablet GUI scales, so the preview is sharp rather than blurred).
const CARD_PREVIEW_W: u32 = 176;
const CARD_PREVIEW_H: u32 = 256;

/// YSM's palette: charcoal panels, cream text and accents, dodger-blue
/// selection and dark card grey (`PlayerModelScreen`/`FlatColorButton`).
const OVERLAY: u32 = 0xC0_10_10_14;
const BG: u32 = 0xFF_22_22_22;
const CARD_BG: u32 = 0xFF_3C_3B_3B;
const CARD_LABEL_BG: u32 = 0xFF_4B_4A_4A;
const CARD_SELECTED: u32 = 0xFF_EE_6A_A8;
const CREAM: u32 = 0xFF_F3_EF_E0;
const GRAY: u32 = 0xFF_89_89_89;
const DEBUG_GRAY: u32 = 0xFF_6E_6E_6E;
const GAP_BG: u32 = 0xFF_16_16_16;

/// The icon sheet the screen's flat icons come from (the original mod's
/// `texture/icon.png`, shipped in the mod's assets).
const ICON_SHEET: &str = "ysm:texture/icon";
const ICON_FALLBACKS: [&str; 3] = ["ysm:texture/gui_icon", "ysm:gui_icon", "ysm:gui/icon"];

struct Layout {
    x: f32,
    y: f32,
}

fn layout(width: f32, height: f32) -> Layout {
    Layout {
        x: ((width - PANEL_W) / 2.0).floor().max(2.0),
        y: ((height - PANEL_H) / 2.0).floor().max(26.0 * UI_SCALE),
    }
}

impl Layout {
    /// A model card: 2 rows of 5, 55 apart, from the main area's top left.
    fn card(&self, index: usize) -> [f32; 4] {
        [
            self.x + 175.0 * UI_SCALE + CARD_STEP_X * (index % 5) as f32,
            self.y + 42.0 * UI_SCALE + CARD_STEP_Y * (index / 5) as f32,
            CARD_W,
            CARD_H,
        ]
    }

    fn preview_clip(&self) -> [f32; 4] {
        [self.x + 8.0 * UI_SCALE, self.y + 42.0 * UI_SCALE, 142.0 * UI_SCALE, 180.0 * UI_SCALE]
    }

    /// The entity preview's box, as `GuiEntityView` takes it (`[x0, y0, x1, y1]`).
    fn preview_box(&self) -> [f32; 4] {
        [self.x + 10.0 * UI_SCALE, self.y + 44.0 * UI_SCALE, self.x + 148.0 * UI_SCALE, self.y + 222.0 * UI_SCALE]
    }

    /// Destination `[x, y, w, h]` for the rendered preview image, fitted inside
    /// the preview clip without stretching or overflowing.
    fn preview_sprite_dst(&self, width: u32, height: u32) -> [f32; 4] {
        let clip = self.preview_clip();
        let pad = 6.0 * UI_SCALE;
        let avail_w = (clip[2] - pad * 2.0).max(1.0);
        let avail_h = (clip[3] - pad * 2.0).max(1.0);
        let scale = (avail_w / width as f32).min(avail_h / height as f32);
        let draw_w = width as f32 * scale;
        let draw_h = height as f32 * scale;
        [
            clip[0] + (clip[2] - draw_w) / 2.0,
            clip[1] + (clip[3] - draw_h) / 2.0,
            draw_w,
            draw_h,
        ]
    }

    /// The scroll/click region of the model grid.
    fn grid(&self) -> [f32; 4] {
        [self.x + 168.0 * UI_SCALE, self.y + 38.0 * UI_SCALE, 322.0 * UI_SCALE, 206.0 * UI_SCALE]
    }

    fn panel(&self) -> [f32; 4] {
        [self.x, self.y, PANEL_W, PANEL_H]
    }
}

struct Rects {
    /// "优先显示模型 ID" checkbox above the panel.
    prefer_id: [f32; 4],
    count: [f32; 4],
    texture: [f32; 4],
    star: [f32; 4],
    star_category: [f32; 4],
    all: [f32; 4],
    import: [f32; 4],
    actions: [f32; 4],
    parts: [f32; 4],
    settings: [f32; 4],
    debug: [f32; 4],
    search: [f32; 4],
    prev: [f32; 4],
    next: [f32; 4],
    vanilla: [f32; 4],
}

fn rects(at: &Layout) -> Rects {
    let (x, y) = (at.x, at.y);
    Rects {
        prefer_id: [x + 2.0 * UI_SCALE, y - 26.0 * UI_SCALE, 150.0 * UI_SCALE, 22.0 * UI_SCALE],
        count: [x + 8.0 * UI_SCALE, y + 8.0 * UI_SCALE, 28.0 * UI_SCALE, 26.0 * UI_SCALE],
        texture: [x + 40.0 * UI_SCALE, y + 8.0 * UI_SCALE, 80.0 * UI_SCALE, 26.0 * UI_SCALE],
        star: [x + 124.0 * UI_SCALE, y + 8.0 * UI_SCALE, 26.0 * UI_SCALE, 26.0 * UI_SCALE],
        star_category: [x + 308.0 * UI_SCALE, y + 8.0 * UI_SCALE, 25.0 * UI_SCALE, 26.0 * UI_SCALE],
        all: [x + 335.0 * UI_SCALE, y + 8.0 * UI_SCALE, 25.0 * UI_SCALE, 26.0 * UI_SCALE],
        import: [x + 362.0 * UI_SCALE, y + 8.0 * UI_SCALE, 25.0 * UI_SCALE, 26.0 * UI_SCALE],
        actions: [x + 389.0 * UI_SCALE, y + 8.0 * UI_SCALE, 25.0 * UI_SCALE, 26.0 * UI_SCALE],
        parts: [x + 416.0 * UI_SCALE, y + 8.0 * UI_SCALE, 25.0 * UI_SCALE, 26.0 * UI_SCALE],
        settings: [x + 443.0 * UI_SCALE, y + 8.0 * UI_SCALE, 25.0 * UI_SCALE, 26.0 * UI_SCALE],
        debug: [x + 470.0 * UI_SCALE, y + 8.0 * UI_SCALE, 25.0 * UI_SCALE, 26.0 * UI_SCALE],
        search: [x + 166.0 * UI_SCALE, y + 10.0 * UI_SCALE, 136.0 * UI_SCALE, 22.0 * UI_SCALE],
        prev: [x + 216.0 * UI_SCALE, y + 258.0 * UI_SCALE, 76.0 * UI_SCALE, 24.0 * UI_SCALE],
        next: [x + 364.0 * UI_SCALE, y + 258.0 * UI_SCALE, 76.0 * UI_SCALE, 24.0 * UI_SCALE],
        vanilla: [x + 8.0 * UI_SCALE, y + 274.0 * UI_SCALE, 142.0 * UI_SCALE, 24.0 * UI_SCALE],
    }
}

/// Rect of row `index` in the right-hand tab content area.
fn row_rect(at: &Layout, index: usize) -> [f32; 4] {
    [
        at.x + 170.0 * UI_SCALE,
        at.y + (44.0 + index as f32 * 26.0) * UI_SCALE,
        320.0 * UI_SCALE,
        24.0 * UI_SCALE,
    ]
}

/// Feature toggle rows shown on the settings tab.
const SETTING_KEYS: [(&str, &str, bool); 9] = [
    ("enabled", "启用玩家模型", true),
    ("hud", "左上角模型信息", true),
    ("arms", "第一人称手臂", true),
    ("body", "第一人称身体", false),
    ("sound", "动作音效", true),
    ("physics", "物理效果", true),
    ("physics_rec", "记录物理数据", true),
    ("strict_signature", "严格签名校验", true),
    ("debug", "调试追踪", true),
];

fn signature_label(status: Option<crate::signature::Status>) -> &'static str {
    match status {
        Some(crate::signature::Status::Unsigned) => "未签名",
        Some(crate::signature::Status::Untrusted) => "未信任",
        Some(crate::signature::Status::Verified) => "已验证",
        Some(crate::signature::Status::Malformed) => "格式错误",
        None => "未检查",
    }
}

/// Debug tracker lines for the debug tab.
fn debug_lines(state: &State, _host: &dyn ClientHost) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "模型数量={} 当前模型={}",
        state.models.len(),
        state.selected.as_deref().unwrap_or("原版")
    ));
    if let Some(entry)=state.selected.as_deref().and_then(|id|state.models.iter().find(|m|m.id==id)){
        lines.push(format!("动画资源：{} 个动作 / {} 个控制器",entry.anims.animations.len(),entry.controllers.controllers.len()));
    }
    lines.push(format!("Resident models: {}",state.models.iter().filter(|m|m.resident).count()));
    if !state.pending.is_empty(){lines.push(format!("待加载模型：{}",state.pending.len()));}
    lines.push(format!(
        "缓存：热={} 冷={} 已清理={}",
        state.cache_stats.hot, state.cache_stats.cold, state.cache_stats.swept
    ));
    lines.push(format!(
        "动作覆盖={}",
        state.anim_override.as_deref().unwrap_or("自动（按控制器）")
    ));
    if let Some((age, walk, ground, anim, tick)) = state.pose_debug.as_ref() {
        lines.push(format!(
            "姿态：时长={age:.1} 移动={walk:.2} 着地={}",
            if *ground { "是" } else { "否" }
        ));
        lines.push(format!("动作={anim} 进度={tick:.1}"));
    }
    lines.push(format!("姿态历史记录={}", state.pose_history.len()));
    lines.push(format!("物理帧数={}", state.physics_frames.len()));
    lines.push(format!(
        "签名状态={} 严格校验={}",
        signature_label(state.signature_status),
        if signature::strict() { "开" } else { "关" }
    ));
    lines
}

/// Animation choices for a model: the automatic state-machine entry (`None`)
/// followed by every animation name in sorted order.
fn animation_entries(entry: Option<&model::ModelEntry>) -> Vec<Option<String>> {
    let mut names: Vec<String> = entry
        .map(|e| e.anims.animations.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    let mut rows = vec![None];
    rows.extend(names.into_iter().map(Some));
    rows
}

fn page_count(items: usize, per_page: usize) -> usize {
    items.saturating_sub(1) / per_page.max(1) + 1
}

/// Draws the settings, animation roulette or debug tab in the right-hand area.
fn draw_tab_content(
    draw: &mut dyn mod_api::DrawContext,
    host: &dyn ClientHost,
    state: &State,
    at: &Layout,
    mouse: [f32; 2],
) {
    match state.tab {
        1 => {
            for (index, (key, label, default)) in SETTING_KEYS.iter().enumerate() {
                let rect = row_rect(at, index);
                let on = pref_bool(state, host, key, *default);
                flat_button(
                    draw,
                    rect,
                    &format!("{label}：{}", if on { "开" } else { "关" }),
                    inside(rect, mouse),
                    on,
                );
            }
        }
        2 => {
            let entry = state
                .selected
                .as_deref()
                .and_then(|id| state.models.iter().find(|m| m.id == id));
            let rows = animation_entries(entry);
            let pages = page_count(rows.len(), 7);
            let page = state.action_page.min(pages - 1);
            for slot in 0..7 {
                let Some(row) = rows.get(page * 7 + slot) else {
                    break;
                };
                let rect = row_rect(at, slot);
                let active = match row {
                    None => state.anim_override.is_none(),
                    Some(name) => state.anim_override.as_deref() == Some(name.as_str()),
                };
                let label = row.as_deref().unwrap_or("自动（按控制器）");
                flat_button(draw, rect, label, inside(rect, mouse), active);
            }
        }
        4 => {
            let entry = state
                .selected
                .as_deref()
                .and_then(|id| state.models.iter().find(|m| m.id == id));
            let parts = entry.map(|e| e.parts.as_slice()).unwrap_or(&[]);
            let enabled = entry.map(|e| enabled_parts(state, &e.id)).unwrap_or(&[]);
            let pages = page_count(parts.len(), 6);
            let page = state.part_page.min(pages - 1);
            for slot in 0..6 {
                let Some(part) = parts.get(page * 6 + slot) else {
                    break;
                };
                let rect = row_rect(at, slot);
                let on = enabled.iter().any(|key| key == &part.key);
                let label = fit_text(
                    draw,
                    &format!("{}：{}", part.label, if on { "开" } else { "关" }),
                    rect[2] - 10.0,
                );
                flat_button(draw, rect, &label, inside(rect, mouse), on);
            }
            let row = row_rect(at, 6);
            let half = (row[2] - 4.0) / 2.0;
            let only_character = [row[0], row[1], half, row[3]];
            let all_parts = [row[0] + half + 4.0, row[1], half, row[3]];
            let enabled_count = parts
                .iter()
                .filter(|part| enabled.iter().any(|key| key == &part.key))
                .count();
            flat_button(
                draw,
                only_character,
                "仅人物",
                inside(only_character, mouse),
                parts.is_empty() || enabled_count == 0,
            );
            flat_button(
                draw,
                all_parts,
                "全部开启",
                inside(all_parts, mouse),
                !parts.is_empty() && enabled_count == parts.len(),
            );
        }
        3 => {
            for (index, line) in debug_lines(state, host).iter().enumerate() {
                draw.text(
                    line,
                    [
                        at.x + 172.0 * UI_SCALE,
                        at.y + (48.0 + index as f32 * 15.0) * UI_SCALE,
                    ],
                    CREAM,
                    false,
                );
            }
            if !state.pose_history.is_empty() {
                let n = state.pose_history.len();
                let mut anims: Vec<(String, usize)> = Vec::new();
                let mut ground = 0usize;
                let mut walk_max = 0.0f32;
                for (anim, g, walk) in &state.pose_history {
                    match anims.iter_mut().find(|(a, _)| a == anim) {
                        Some((_, c)) => *c += 1,
                        None => anims.push((anim.clone(), 1)),
                    }
                    if *g {
                        ground += 1;
                    }
                    if *walk > walk_max {
                        walk_max = *walk;
                    }
                }
                anims.sort_by(|a, b| b.1.cmp(&a.1));
                let parts: Vec<String> = anims
                    .iter()
                    .map(|(a, c)| format!("{a} {}", c * 100 / n))
                    .collect();
                let hist = format!(
                    "历史({}秒)：{} | 着地 {}% | 最大移动 {:.2}",
                    n / 4,
                    parts.join(" "),
                    ground * 100 / n,
                    walk_max,
                );
                draw.text(
                    &hist,
                    [at.x + 172.0 * UI_SCALE, at.y + 232.0 * UI_SCALE],
                    DEBUG_GRAY,
                    false,
                );
            }
        }
        _ => {}
    }
}

fn inside(rect: [f32; 4], point: [f32; 2]) -> bool {
    point[0] >= rect[0]
        && point[0] < rect[0] + rect[2]
        && point[1] >= rect[1]
        && point[1] < rect[1] + rect[3]
}

// ---------------------------------------------------------------------------
// Screen drawing and state helpers
// ---------------------------------------------------------------------------

/// YSM's `FlatColorButton`: a dark block, a 1-px cream border while hovered,
/// a dodger-blue block while selected, and a centred cream label.
fn flat_button(
    draw: &mut dyn mod_api::DrawContext,
    rect: [f32; 4],
    label: &str,
    hovered: bool,
    selected: bool,
) {
    draw.fill(rect, if selected { CARD_SELECTED } else { CARD_BG });
    if hovered {
        let [x, y, w, h] = rect;
        draw.fill([x, y + 1.0, 1.0, h - 2.0], CREAM);
        draw.fill([x, y, w, 1.0], CREAM);
        draw.fill([x + w - 1.0, y + 1.0, 1.0, h - 2.0], CREAM);
        draw.fill([x, y + h - 1.0, w, 1.0], CREAM);
    }
    let width = draw.text_width(label);
    draw.text(
        label,
        [rect[0] + (rect[2] - width) / 2.0, rect[1] + (rect[3] - 8.0) / 2.0],
        CREAM,
        false,
    );
}

/// Truncates a label with an ellipsis so it fits inside `max_width` GUI pixels.
fn fit_text(draw: &dyn mod_api::DrawContext, text: &str, max_width: f32) -> String {
    if draw.text_width(text) <= max_width {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let candidate = format!("{out}{ch}…");
        if draw.text_width(&candidate) > max_width {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

/// Draws the shared list pager (previous / page / next) at the bottom of the
/// panel, used by the Y action tab and the compact quick menu.
fn draw_pager(
    draw: &mut dyn mod_api::DrawContext,
    at: &Layout,
    page: usize,
    pages: usize,
    mouse: [f32; 2],
    prev: [f32; 4],
    next: [f32; 4],
) {
    if pages <= 1 {
        return;
    }
    flat_button(draw, prev, "上一页", inside(prev, mouse), false);
    flat_button(draw, next, "后一页", inside(next, mouse), false);
    let info = format!("{}/{}", page + 1, pages);
    let width = draw.text_width(&info);
    draw.text(
        &info,
        [
            at.x + 328.0 * UI_SCALE - width / 2.0,
            at.y + 266.0 * UI_SCALE,
        ],
        CREAM,
        false,
    );
}

// ---------------------------------------------------------------------------
// Original YSM animation roulette (`AnimationRouletteScreen`)
//
// Replicates the 1.20 YSM wheel 1:1 in GUI-pixel coordinates: eight straight
// trapezoid fan sectors, translucent black fill with a gold hover highlight
// (radius 105 → 115), cyan inner wedges with a gold ⚙ for config entries,
// the center `锁定：开/关` toggle, the path / pager / 返回 column on the right,
// and the scrollable range / checkbox / radio config forms.
// ---------------------------------------------------------------------------

const RING_BUTTON_BG: u32 = 0xFF_43_42_42;
const RING_SELECT_BG: u32 = 0xFF_1E_90_FF;
const RING_TEXT: u32 = 0xFF_F3_EF_E0;
const RING_GOLD: u32 = 0xFF_FF_AA_00;
const RING_AQUA: u32 = 0xFF_55_FF_FF;

/// Geometry shared by rendering and hit-testing. `x`/`y` are the wheel center
/// in screen pixels (original `width / 2 - 70`, `height / 2 - 8`); all other
/// coordinates below are in the original's unscaled GUI pixels relative to it.
#[derive(Clone, Copy)]
struct RingLayout {
    scale: f32,
    x: f32,
    y: f32,
}

fn ring_layout(width: f32, height: f32) -> RingLayout {
    // Typical screens (>= 410x224) keep the original 1:1 scale; smaller
    // windows shrink proportionally so the right column stays on-screen.
    let scale = 1.0_f32
        .min(((width / 2.0 - 2.0) / 200.0).max(0.45))
        .min(((height / 2.0 - 2.0) / 110.0).max(0.45));
    RingLayout {
        scale,
        x: (width / 2.0 - 70.0 * scale).floor(),
        y: (height / 2.0 - 8.0 * scale).floor(),
    }
}

impl RingLayout {
    fn rect(&self, bx: f32, by: f32, bw: f32, bh: f32) -> [f32; 4] {
        [
            self.x + bx * self.scale,
            self.y + by * self.scale,
            bw * self.scale,
            bh * self.scale,
        ]
    }
    fn prev(&self) -> [f32; 4] { self.rect(125.0, -102.0, 30.0, 30.0) }
    fn next(&self) -> [f32; 4] { self.rect(240.0, -102.0, 30.0, 30.0) }
    fn return_button(&self) -> [f32; 4] { self.rect(125.0, -70.0, 145.0, 22.0) }
    fn lock_button(&self) -> [f32; 4] { self.rect(-20.0, -10.0, 40.0, 20.0) }
    fn page_box(&self) -> [f32; 4] { self.rect(157.0, -87.0, 81.0, 15.0) }
    fn scroll_up(&self) -> [f32; 4] { self.rect(242.0, -46.0, 28.0, 60.0) }
    fn scroll_down(&self) -> [f32; 4] { self.rect(242.0, 50.0, 28.0, 60.0) }
    fn config_clip(&self) -> [f32; 4] { self.rect(120.0, -46.0, 125.0, 156.0) }
}

#[derive(Clone, Copy)]
struct StyledChar {
    ch: char,
    color: u32,
    bold: bool,
}

fn mc_code_color(code: char) -> Option<u32> {
    let rgb: u32 = match code.to_ascii_lowercase() {
        '0' => 0x00_00_00,
        '1' => 0x00_00_AA,
        '2' => 0x00_AA_00,
        '3' => 0x00_AA_AA,
        '4' => 0xAA_00_00,
        '5' => 0xAA_00_AA,
        '6' => 0xFF_AA_00,
        '7' => 0xAA_AA_AA,
        '8' => 0x55_55_55,
        '9' => 0x55_55_FF,
        'a' => 0x55_FF_55,
        'b' => 0x55_FF_FF,
        'c' => 0xFF_55_55,
        'd' => 0xFF_55_FF,
        'e' => 0xFF_FF_55,
        'f' => 0xFF_FF_FF,
        _ => return None,
    };
    Some(0xFF_00_00_00 | rgb)
}

/// Strips legacy `§` formatting codes for width measurement and fallback text.
fn plain_mc_text(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '§' {
            let _ = chars.next();
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parses Minecraft legacy `§` colour/bold codes into styled characters.
fn styled_mc_chars(text: &str, default_color: u32, force_color: Option<u32>) -> Vec<StyledChar> {
    let mut color = force_color.unwrap_or(default_color);
    let mut bold = false;
    let mut out = Vec::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '§' {
            let Some(code) = chars.next() else { break };
            let lower = code.to_ascii_lowercase();
            if let Some(parsed) = mc_code_color(lower) {
                color = force_color.unwrap_or(parsed);
            } else {
                match lower {
                    'l' => bold = true,
                    'r' => {
                        bold = false;
                        color = force_color.unwrap_or(default_color);
                    }
                    'k' | 'm' | 'n' | 'o' => {}
                    _ => {}
                }
            }
            continue;
        }
        out.push(StyledChar { ch, color, bold });
    }
    out
}

fn styled_runs(chars: &[StyledChar]) -> Vec<(String, u32, bool)> {
    let mut runs: Vec<(String, u32, bool)> = Vec::new();
    for cell in chars {
        if let Some(last) = runs.last_mut()
            && last.1 == cell.color
            && last.2 == cell.bold
        {
            last.0.push(cell.ch);
            continue;
        }
        runs.push((cell.ch.to_string(), cell.color, cell.bold));
    }
    runs
}

fn draw_ui_text(
    draw: &mut dyn mod_api::DrawContext,
    text: &str,
    x: f32,
    y: f32,
    color: u32,
    scale: f32,
    shadow: bool,
    bold: bool,
) {
    if (scale - 1.0).abs() < 0.01 {
        draw.text(text, [x, y], color, shadow);
        if bold {
            draw.text(text, [x + 0.7, y], color, shadow);
        }
    } else {
        draw.text_scaled(text, [x, y], color, shadow, scale);
        if bold {
            draw.text_scaled(text, [x + 0.7 * scale, y], color, shadow, scale);
        }
    }
}

fn draw_ui_centered(
    draw: &mut dyn mod_api::DrawContext,
    text: &str,
    center_x: f32,
    y: f32,
    color: u32,
    scale: f32,
    shadow: bool,
) {
    let width = draw.text_width(text) * scale;
    draw_ui_text(draw, text, center_x - width / 2.0, y, color, scale, shadow, false);
}

fn styled_width(draw: &dyn mod_api::DrawContext, chars: &[StyledChar]) -> f32 {
    styled_runs(chars).iter().map(|(text, ..)| draw.text_width(text)).sum()
}

fn draw_styled_centered(
    draw: &mut dyn mod_api::DrawContext,
    chars: &[StyledChar],
    center_x: f32,
    y: f32,
    scale: f32,
) {
    let runs = styled_runs(chars);
    let total: f32 = runs.iter().map(|(text, ..)| draw.text_width(text) * scale).sum();
    let mut x = center_x - total / 2.0;
    for (text, color, bold) in runs {
        let width = draw.text_width(&text) * scale;
        draw_ui_text(draw, &text, x, y, color, scale, true, bold);
        x += width;
    }
}

fn wrap_styled_chars(
    draw: &dyn mod_api::DrawContext,
    chars: &[StyledChar],
    max_width: f32,
    max_lines: usize,
) -> Vec<Vec<StyledChar>> {
    let mut lines: Vec<Vec<StyledChar>> = vec![Vec::new()];
    let mut width = 0.0_f32;
    for cell in chars {
        let char_width = draw.text_width(&cell.ch.to_string());
        if width > 0.0 && width + char_width > max_width {
            if lines.len() >= max_lines {
                break;
            }
            lines.push(Vec::new());
            width = 0.0;
        }
        width += char_width;
        if let Some(line) = lines.last_mut() {
            line.push(*cell);
        }
    }
    lines
}

fn ui_text_approx_width(text: &str) -> f32 {
    plain_mc_text(text)
        .chars()
        .map(|ch| match ch {
            ' ' => 3.0,
            ':' | '.' | ',' | '!' | '|' | 'i' | 'l' | 'I' => 2.0,
            c if (c as u32) > 0x2E7F => 9.0,
            _ => 6.0,
        })
        .sum()
}

fn draw_ring_border(draw: &mut dyn mod_api::DrawContext, rect: [f32; 4], color: u32, scale: f32) {
    let thickness = (1.0 * scale).max(1.0);
    let [x, y, w, h] = rect;
    draw.fill([x, y, w, thickness], color);
    draw.fill([x, y + h - thickness, w, thickness], color);
    draw.fill([x, y + thickness, thickness, h - thickness * 2.0], color);
    draw.fill([x + w - thickness, y + thickness, thickness, h - thickness * 2.0], color);
}

/// YSM's dark flat button used on the roulette: #434242 fill, cream border on
/// hover and a centred cream label with shadow.
fn draw_ring_button(
    draw: &mut dyn mod_api::DrawContext,
    rect: [f32; 4],
    label: &str,
    hovered: bool,
    scale: f32,
) {
    draw.fill(rect, RING_BUTTON_BG);
    if hovered {
        draw_ring_border(draw, rect, RING_TEXT, scale);
    }
    let label_width = draw.text_width(label) * scale;
    let x = rect[0] + (rect[2] - label_width) / 2.0;
    let y = rect[1] + (rect[3] - 8.0 * scale) / 2.0;
    draw_ui_text(draw, label, x, y, RING_TEXT, scale, true, false);
}

/// Straight-edged trapezoid fan (the original uses a single four-vertex quad
/// per sector, not an arc), so the wheel's outer silhouette is an octagon.
fn draw_fan(
    draw: &mut dyn mod_api::DrawContext,
    rl: &RingLayout,
    r_in: f32,
    r_out: f32,
    start: f32,
    end: f32,
    argb: u32,
) {
    let point = |radius: f32, angle: f32| {
        [
            rl.x + radius * rl.scale * angle.cos(),
            rl.y + radius * rl.scale * angle.sin(),
        ]
    };
    let p1 = point(r_out, start);
    let p2 = point(r_in, start);
    let p3 = point(r_in, end);
    let p4 = point(r_out, end);
    let vertex = |p: [f32; 2]| mod_api::GuiVertex { pos: p, argb };
    draw.triangles(&[[vertex(p1), vertex(p2), vertex(p3)], [vertex(p1), vertex(p3), vertex(p4)]]);
}

/// Original `⚙` in the mod's bitmap font is a small gold gear; draw it with
/// eight spokes so it renders identically without depending on glyph coverage.
fn draw_gear(draw: &mut dyn mod_api::DrawContext, cx: f32, cy: f32, scale: f32, argb: u32) {
    let mut triangles = Vec::with_capacity(18);
    let vertex = |x: f32, y: f32| mod_api::GuiVertex { pos: [x, y], argb };
    for index in 0..8 {
        let angle = std::f32::consts::TAU * index as f32 / 8.0;
        let dir = [angle.cos(), angle.sin()];
        let perp = [-angle.sin(), angle.cos()];
        let inner = 1.4 * scale;
        let outer = 5.2 * scale;
        let half_inner = 1.5 * scale;
        let half_outer = 0.8 * scale;
        let p = |radius: f32, side: f32| {
            [
                cx + dir[0] * radius + perp[0] * side,
                cy + dir[1] * radius + perp[1] * side,
            ]
        };
        let a = p(inner, half_inner);
        let b = p(inner, -half_inner);
        let c = p(outer, -half_outer);
        let d = p(outer, half_outer);
        triangles.push([vertex(a[0], a[1]), vertex(b[0], b[1]), vertex(c[0], c[1])]);
        triangles.push([vertex(a[0], a[1]), vertex(c[0], c[1]), vertex(d[0], d[1])]);
    }
    draw.triangles(&triangles);
    let hub = 2.0 * scale;
    draw.fill([cx - hub, cy - hub, hub * 2.0, hub * 2.0], argb);
}

fn draw_key_prompt(draw: &mut dyn mod_api::DrawContext, center_x: f32, y: f32, scale: f32) {
    let parts: [(&str, u32); 3] = [("[ ", 0xFF_FF_FF_55), ("无", RING_TEXT), (" ]", 0xFF_FF_FF_55)];
    let total: f32 = parts.iter().map(|(text, _)| draw.text_width(text) * scale).sum();
    let mut x = center_x - total / 2.0;
    for (text, color) in parts {
        let width = draw.text_width(text) * scale;
        draw_ui_text(draw, text, x, y, color, scale, true, false);
        x += width;
    }
}

/// The current classification level's entries. Falls back to all model
/// animations when a model carries no `extra_animation` manifest at all, so
/// the Y wheel still works on older/simple models.
fn current_roulette_entries(entry: Option<&model::ModelEntry>, path: &[String]) -> Vec<model::RouletteEntry> {
    let Some(entry) = entry else {
        return Vec::new();
    };
    if let Some(last) = path.last() {
        if let Some(classify) = entry.roulette.classification(last) {
            return classify.entries.clone();
        }
    }
    if !entry.roulette.entries.is_empty() {
        return entry.roulette.entries.clone();
    }
    let mut names: Vec<String> = entry.anims.animations.keys().cloned().collect();
    names.sort();
    names
        .into_iter()
        .map(|name| model::RouletteEntry {
            key: name.clone(),
            label: name,
        })
        .collect()
}

fn ring_page_slot(state: &mut State, pages: usize) -> usize {
    if state.ring_pages.len() != state.ring_path.len() + 1 {
        state.ring_pages.resize(state.ring_path.len() + 1, 0);
    }
    let page = state
        .ring_pages
        .last()
        .copied()
        .unwrap_or(0)
        .min(pages.saturating_sub(1));
    if let Some(last) = state.ring_pages.last_mut() {
        *last = page;
    }
    page
}

fn form_variable(form: &model::RouletteForm) -> String {
    crate::molang::canonical(form.value.trim())
}

fn config_default_value(form: &model::RouletteForm) -> f64 {
    match form.kind.as_str() {
        "range" => {
            let (min, max) = (form.min as f64, form.max as f64);
            if min <= 0.0 && 0.0 <= max {
                0.0
            } else if min <= 1.0 && 1.0 <= max {
                1.0
            } else if min.is_finite() && max.is_finite() {
                min.clamp(min, max)
            } else {
                0.0
            }
        }
        _ => 0.0,
    }
}

fn config_value(state: &State, model_id: &str, form: &model::RouletteForm) -> f64 {
    let key = form_variable(form);
    state
        .config_values
        .get(model_id)
        .and_then(|values| values.get(&key))
        .copied()
        .unwrap_or_else(|| config_default_value(form))
}

fn set_config_value(state: &mut State, model_id: &str, form: &model::RouletteForm, value: f64) {
    let key = form_variable(form);
    if key.is_empty() {
        return;
    }
    state
        .config_values
        .entry(model_id.to_owned())
        .or_default()
        .insert(key, value);
    invalidate_preview(state);
}

fn format_decimal(value: f32) -> String {
    let mut text = format!("{:.2}", value);
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" {
        text = "0".to_owned();
    }
    text
}

fn radio_columns(form: &model::RouletteForm) -> (usize, f32) {
    if form.labels.is_empty() {
        return (1, 14.0);
    }
    let mut line_max = 0.0_f32;
    for (name, _) in &form.labels {
        line_max = line_max.max(ui_text_approx_width(name) + 16.0);
    }
    let columns = if line_max <= 0.0 {
        1
    } else {
        ((115.0 / line_max).floor() as usize).max(1)
    };
    let rows = form.labels.len().div_ceil(columns);
    let max_height = rows as f32 * 14.0 + 14.0;
    (columns, max_height)
}

#[derive(Clone)]
struct ConfigLayoutItem {
    index: usize,
    top: f32,
    height: f32,
    columns: usize,
    max_height: f32,
}

/// Lays out the active config button's forms in the original's unscaled
/// coordinates relative to `y` (first field at `-46`).
fn config_layout(forms: &[model::RouletteForm]) -> (Vec<ConfigLayoutItem>, f32) {
    let mut items = Vec::new();
    let mut cursor = -46.0_f32;
    for (index, form) in forms.iter().enumerate() {
        match form.kind.as_str() {
            "checkbox" => {
                items.push(ConfigLayoutItem {
                    index,
                    top: cursor,
                    height: 12.0,
                    columns: 1,
                    max_height: 12.0,
                });
                cursor += 14.0;
            }
            "range" => {
                items.push(ConfigLayoutItem {
                    index,
                    top: cursor,
                    height: 15.0,
                    columns: 1,
                    max_height: 15.0,
                });
                cursor += 17.0;
            }
            "radio" => {
                let (columns, max_height) = radio_columns(form);
                items.push(ConfigLayoutItem {
                    index,
                    top: cursor,
                    height: max_height,
                    columns,
                    max_height,
                });
                cursor += max_height + 3.0;
            }
            _ => {}
        }
    }
    let max_scroll = (cursor - 110.0).max(0.0);
    (items, max_scroll)
}

fn config_scroll_max(state: &State) -> f32 {
    let Some(model_id) = state.selected.as_deref() else { return 0.0 };
    let Some(button_id) = state.ring_config.as_deref() else { return 0.0 };
    let Some(entry) = state.models.iter().find(|model| model.id == model_id) else { return 0.0 };
    let Some(button) = entry.roulette.button(button_id) else { return 0.0 };
    config_layout(&button.forms).1
}

fn config_scroll_by(state: &mut State, delta: f32) {
    let max = config_scroll_max(state);
    state.ring_config_scroll = (state.ring_config_scroll + delta).clamp(0.0, max);
}

/// Executes a radio label's Molang instruction string (`v.type=0; ...`) into
/// the model's stored config variables.
fn apply_label_program(state: &mut State, model_id: &str, program: &str) {
    let mut values = state
        .config_values
        .get(model_id)
        .cloned()
        .unwrap_or_default();
    for statement in program.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        let Some((lhs, rhs)) = statement.split_once('=') else { continue };
        let key = crate::molang::canonical(lhs.trim());
        if key.is_empty() {
            continue;
        }
        let normalized = rhs
            .trim()
            .replace("v.", "variable.")
            .replace("q.", "query.")
            .replace("c.", "ctrl.");
        let mut vars = crate::molang::Vars::new(&[]);
        for (name, value) in &values {
            vars.set(name, *value);
        }
        if let Ok(program) = crate::molang::parse_cached(&normalized) {
            let value = program.eval(&mut vars);
            if value.is_finite() {
                values.insert(key, value);
            }
        }
    }
    state.config_values.insert(model_id.to_owned(), values);
    invalidate_preview(state);
}

fn apply_slider_value(state: &mut State, model_id: &str, form: &model::RouletteForm, mouse_base_x: f32) {
    let min = f64::from(form.min);
    let max = f64::from(form.max);
    let span = (max - min).max(0.0);
    let fraction = ((mouse_base_x - (125.0 + 4.0)) / (115.0 - 8.0)).clamp(0.0, 1.0) as f64;
    let raw = min + fraction * span;
    let step = f64::from(form.step);
    let value = if step > 0.0 && step.is_finite() {
        let steps = ((raw - min) / step).round();
        (min + steps * step).clamp(min, max)
    } else {
        raw.clamp(min, max)
    };
    set_config_value(state, model_id, form, value);
}

fn ring_text_center(draw: &mut dyn mod_api::DrawContext, text: &str, center_x: f32, y: f32, color: u32, scale: f32) {
    draw_ui_centered(draw, text, center_x, y, color, scale, true);
}

fn draw_flat_checkbox(
    draw: &mut dyn mod_api::DrawContext,
    rect: [f32; 4],
    label: &str,
    checked: bool,
    scale: f32,
    background: bool,
) {
    if background {
        draw.fill(rect, 0xEF_43_42_42);
    }
    let box_rect = [
        rect[0] + 2.0 * scale,
        rect[1] + 1.0 * scale,
        10.0 * scale,
        10.0 * scale,
    ];
    draw.fill(box_rect, if checked { RING_SELECT_BG } else { 0xFF_2B_2B_2B });
    draw_ring_border(
        draw,
        box_rect,
        if checked { 0xFF_BF_E4_FF } else { 0xFF_8A_8A_8A },
        scale,
    );
    if checked {
        let px = 1.2 * scale;
        for (ox, oy) in [(2.4, 5.0), (3.6, 6.2), (4.8, 7.4), (6.0, 6.2), (7.2, 5.0), (8.4, 3.8)] {
            draw.fill(
                [box_rect[0] + ox * scale, box_rect[1] + oy * scale, px, px],
                0xFF_FF_FF_FF,
            );
        }
    }
    draw_ui_text(
        draw,
        &plain_mc_text(label),
        rect[0] + 14.0 * scale,
        rect[1] + 2.0 * scale,
        0xFF_FF_FF_FF,
        scale,
        false,
        false,
    );
}

fn draw_config_forms(
    draw: &mut dyn mod_api::DrawContext,
    entry: &model::ModelEntry,
    state: &State,
    rl: &RingLayout,
    mouse: [f32; 2],
) -> bool {
    let Some(button_id) = state.ring_config.as_deref() else {
        return false;
    };
    let Some(button) = entry.roulette.button(button_id) else {
        return false;
    };
    let (items, _) = config_layout(&button.forms);
    let scale = rl.scale;
    let up = rl.scroll_up();
    let down = rl.scroll_down();
    draw_ring_button(draw, up, "↑", inside(up, mouse), scale);
    draw_ring_button(draw, down, "↓", inside(down, mouse), scale);

    let clip = rl.config_clip();
    let _ = draw.push_clip(clip);
    let scroll = state.ring_config_scroll;
    for item in &items {
        let Some(form) = button.forms.get(item.index) else { continue };
        let y_base = item.top - scroll;
        let top = rl.y + y_base * scale;
        let x = rl.x + 125.0 * scale;
        match form.kind.as_str() {
            "checkbox" => {
                let rect = [x, top, 115.0 * scale, 12.0 * scale];
                let checked = config_value(state, &entry.id, form) != 0.0;
                draw_flat_checkbox(draw, rect, &form.title, checked, scale, true);
            }
            "range" => {
                let rect = [x, top, 115.0 * scale, 15.0 * scale];
                draw.fill(rect, RING_BUTTON_BG);
                draw_ring_border(draw, rect, 0xFF_7A_7A_7A, scale);
                let value = config_value(state, &entry.id, form);
                let min = f64::from(form.min);
                let max = f64::from(form.max);
                let fraction = if (max - min).abs() > 1e-9 {
                    ((value - min) / (max - min)).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let handle_x = x + fraction * 107.0 * scale;
                let handle = [handle_x, top, 8.0 * scale, 15.0 * scale];
                draw.fill(handle, RING_SELECT_BG);
                draw_ring_border(draw, handle, 0xFF_BF_E4_FF, scale);
                let title = plain_mc_text(&form.title);
                draw_ui_text(
                    draw,
                    &title,
                    x + 2.0 * scale,
                    top + 3.5 * scale,
                    0xFF_FF_FF_FF,
                    scale,
                    false,
                    false,
                );
                let value_text = format_decimal(value as f32);
                let value_width = draw.text_width(&value_text) * scale;
                draw_ui_text(
                    draw,
                    &value_text,
                    x + rect[2] - value_width - 2.0 * scale,
                    top + 3.5 * scale,
                    0xFF_FF_FF_FF,
                    scale,
                    false,
                    false,
                );
            }
            "radio" => {
                let radio_rect = [x, top, 115.0 * scale, item.max_height * scale];
                draw.fill(radio_rect, 0xEF_43_42_42);
                let title = plain_mc_text(&form.title);
                draw_ui_text(
                    draw,
                    &title,
                    x + 2.0 * scale,
                    top + 3.5 * scale,
                    0xFF_FF_FF_FF,
                    scale,
                    false,
                    false,
                );
                let selected = (config_value(state, &entry.id, form).round() as i64).max(0) as usize;
                let columns = item.columns.max(1);
                let per_width = (110.0_f32 / columns as f32).round();
                for (label_index, (name, _)) in form.labels.iter().enumerate() {
                    let cell_x = x + (127.0 - 125.0 + per_width * (label_index % columns) as f32) * scale;
                    let cell_y = top + (14.0 + 14.0 * (label_index / columns) as f32) * scale;
                    let cell = [cell_x, cell_y, per_width * scale, 12.0 * scale];
                    draw_flat_checkbox(
                        draw,
                        cell,
                        name,
                        label_index == selected,
                        scale,
                        false,
                    );
                }
            }
            _ => {}
        }
    }
    let _ = draw.pop_clip();
    true
}

/// Draws the original animation roulette opened by holding Y.
fn draw_quick_menu(
    draw: &mut dyn mod_api::DrawContext,
    _host: &dyn ClientHost,
    state: &mut State,
    _at: &Layout,
    mouse: [f32; 2],
) {
    let [width, height] = draw.size();
    let rl = ring_layout(width, height);
    let scale = rl.scale;

    // Minecraft's screen background: blurred world under the dark overlay.
    draw.blur_behind();
    draw.fill([0.0, 0.0, width, height], OVERLAY);

    let pages = {
        let lookup = state
            .selected
            .as_deref()
            .and_then(|id| state.models.iter().find(|model| model.id == id));
        page_count(current_roulette_entries(lookup, &state.ring_path).len(), RING_SLOTS)
    };
    let page = ring_page_slot(state, pages);
    let selected_entry = state
        .selected
        .as_deref()
        .and_then(|id| state.models.iter().find(|model| model.id == id));
    let entries = current_roulette_entries(selected_entry, &state.ring_path);

    // Mouse in the roulette's unscaled coordinate space.
    let dx = (mouse[0] - rl.x) / scale;
    let dy = (mouse[1] - rl.y) / scale;
    let distance = (dx * dx + dy * dy).sqrt();
    let mut theta = dy.atan2(dx);
    if theta < 0.0 {
        theta += std::f32::consts::TAU;
    }

    let visible = entries.len().saturating_sub(page * RING_SLOTS).min(RING_SLOTS);
    let sector_step = std::f32::consts::TAU / RING_SLOTS as f32;
    let spacing = std::f32::consts::PI / 90.0;
    for slot in 0..visible {
        let index = page * RING_SLOTS + slot;
        let entry = &entries[index];
        let start = sector_step * slot as f32 + spacing;
        let end = sector_step * (slot + 1) as f32 - spacing;
        let has_config = entry.label.starts_with('#');
        let hovered = start < theta && theta < end && distance > 50.0 && distance < 100.0;
        if hovered {
            if has_config {
                draw_fan(draw, &rl, 50.0, 115.0, start, end, 0xF0_FF_B1_00);
                draw_fan(draw, &rl, 25.0, 50.0, start, end, 0x90_00_00_00);
            } else {
                draw_fan(draw, &rl, 25.0, 115.0, start, end, 0xF0_FF_B1_00);
            }
        } else {
            draw_fan(draw, &rl, 25.0, 105.0, start, end, 0x90_00_00_00);
        }
        if has_config {
            let config_hovered = start < theta && theta < end && distance > 20.0 && distance < 50.0;
            if config_hovered {
                draw_fan(draw, &rl, 15.0, 50.0, start, end, 0xF0_00_CE_FF);
            } else {
                draw_fan(draw, &rl, 25.0, 50.0, start, end, 0x70_00_CE_FF);
            }
        }
    }

    // Sector labels (original start angle is PI/8, radius 65, max width 50).
    let show_key = page == 0 && state.ring_path.is_empty();
    for slot in 0..visible {
        let index = page * RING_SLOTS + slot;
        let entry = &entries[index];
        let angle = std::f32::consts::PI / 8.0 + sector_step * slot as f32;
        let text_x = (rl.x + 65.0 * scale * angle.cos()).floor();
        let y_pos = (rl.y + 65.0 * scale * angle.sin() - 4.5 * scale).floor();
        let is_classify = entry.key.starts_with('#');
        let has_config = entry.label.starts_with('#');
        let mut label = entry.label.clone();
        let mut show_gear = false;
        if has_config {
            let button_id = entry.label.trim_start_matches('#');
            if let Some(button) = selected_entry.and_then(|model| model.roulette.button(button_id)) {
                label = button.name.clone();
                show_gear = true;
            }
        }
        if label.trim().is_empty() {
            label = index.to_string();
        }
        if show_gear {
            let gear_x = (rl.x + 35.0 * scale * angle.cos()).floor();
            let gear_y = (rl.y + 35.0 * scale * angle.sin() - 4.5 * scale).floor();
            draw_gear(draw, gear_x, gear_y, scale, RING_GOLD);
        }
        let force_red = if is_classify { Some(0xFF_FF_55_55) } else { None };
        let chars = styled_mc_chars(&label, RING_TEXT, force_red);
        let lines = wrap_styled_chars(draw, &chars, 50.0, 3);
        let line_height = 9.0 * scale;
        let mut y_offset = y_pos - lines.len() as f32 * line_height + 2.0 * scale;
        if !show_key {
            y_offset += line_height;
        }
        for line in &lines {
            draw_styled_centered(draw, line, text_x, y_offset, scale);
            y_offset += line_height;
        }
        if show_key {
            draw_key_prompt(draw, text_x, y_pos + 4.0 * scale, scale);
        }
    }

    // Center lock button (original `PlayerMoveEvent.switchLock()`).
    let lock_rect = rl.lock_button();
    let lock_label = if state.roulette_locked { "锁定：开" } else { "锁定：关" };
    draw_ring_button(draw, lock_rect, lock_label, inside(lock_rect, mouse), scale);

    // Path line and pager / return column on the right.
    let path_text = if state.ring_path.is_empty() {
        "路径：根目录".to_owned()
    } else {
        format!("路径：根目录 > {}", state.ring_path.join(" > "))
    };
    ring_text_center(
        draw,
        &path_text,
        rl.x + 195.0 * scale,
        rl.y - 100.0 * scale,
        0xFF_FF_FF_FF,
        scale,
    );
    draw_ring_button(draw, rl.prev(), "<", inside(rl.prev(), mouse), scale);
    draw_ring_button(draw, rl.next(), ">", inside(rl.next(), mouse), scale);
    let page_box = rl.page_box();
    draw.fill(page_box, 0xCF_00_00_00);
    let page_text = format!("{}/{}", page + 1, pages);
    ring_text_center(
        draw,
        &page_text,
        rl.x + 197.0 * scale,
        rl.y - 83.0 * scale,
        RING_AQUA,
        scale,
    );
    draw_ring_button(
        draw,
        rl.return_button(),
        "返回",
        inside(rl.return_button(), mouse),
        scale,
    );

    // Configuration widgets under the return button, clipped like the
    // original scissor box.
    if let Some(entry) = selected_entry {
        let _ = draw_config_forms(draw, entry, state, &rl, mouse);
    }
}

fn ring_return(state: &mut State) {
    if !state.ring_path.is_empty() {
        state.ring_path.pop();
        state.ring_pages.pop();
        state.ring_config = None;
        state.ring_config_scroll = 0.0;
        state.ring_drag = None;
    } else {
        CLOSE_REQUIRED.store(true, Ordering::Relaxed);
    }
}

fn ring_toggle_page(state: &mut State, entries_len: usize, direction: i32) {
    let pages = page_count(entries_len, RING_SLOTS);
    let page = ring_page_slot(state, pages);
    let next = if direction < 0 {
        page.saturating_sub(1)
    } else {
        (page + 1).min(pages.saturating_sub(1))
    };
    if let Some(last) = state.ring_pages.last_mut() {
        *last = next;
    }
}

/// Handles clicks on the original roulette screen. Empty space does nothing,
/// matching the original screen (only Y/Esc/返回 close it).
fn quick_menu_click(
    state: &mut State,
    _host: &dyn ClientHost,
    _at: &Layout,
    width: f32,
    height: f32,
    mouse: [f32; 2],
) -> bool {
    let rl = ring_layout(width, height);
    let scale = rl.scale;
    let model_id = state.selected.clone().unwrap_or_default();
    let entry_data = state
        .selected
        .as_deref()
        .and_then(|id| state.models.iter().find(|model| model.id == id));
    let entries = current_roulette_entries(entry_data, &state.ring_path);
    let pages = page_count(entries.len(), RING_SLOTS);
    let page = ring_page_slot(state, pages);
    let visible = entries.len().saturating_sub(page * RING_SLOTS).min(RING_SLOTS);

    if inside(rl.lock_button(), mouse) {
        state.roulette_locked = !state.roulette_locked;
        return true;
    }
    if inside(rl.prev(), mouse) {
        ring_toggle_page(state, entries.len(), -1);
        return true;
    }
    if inside(rl.next(), mouse) {
        ring_toggle_page(state, entries.len(), 1);
        return true;
    }
    if inside(rl.return_button(), mouse) {
        ring_return(state);
        return true;
    }

    // Config panel buttons and form widgets.
    let active_forms = state
        .ring_config
        .clone()
        .and_then(|button_id| {
            state
                .models
                .iter()
                .find(|model| model.id == model_id)
                .and_then(|model| model.roulette.button(&button_id))
                .map(|button| (button_id, button.forms.clone()))
        });
    if let Some((button_id, forms)) = active_forms {
        if inside(rl.scroll_up(), mouse) {
            config_scroll_by(state, -50.0);
            return true;
        }
        if inside(rl.scroll_down(), mouse) {
            config_scroll_by(state, 50.0);
            return true;
        }
        let clip = rl.config_clip();
        if inside(clip, mouse) {
            let base_x = (mouse[0] - rl.x) / scale;
            let base_y = (mouse[1] - rl.y) / scale;
            let local_y = base_y + state.ring_config_scroll;
            if base_x >= 125.0 && base_x <= 240.0 {
                let (items, _) = config_layout(&forms);
                for item in &items {
                    let Some(form) = forms.get(item.index) else { continue };
                    if local_y < item.top || local_y >= item.top + item.height {
                        continue;
                    }
                    match form.kind.as_str() {
                        "checkbox" => {
                            let current = config_value(state, &model_id, form);
                            set_config_value(state, &model_id, form, if current != 0.0 { 0.0 } else { 1.0 });
                            return true;
                        }
                        "range" => {
                            apply_slider_value(state, &model_id, form, base_x);
                            state.ring_drag = Some((button_id.clone(), item.index));
                            return true;
                        }
                        "radio" => {
                            let columns = item.columns.max(1);
                            let per_width = (110.0_f32 / columns as f32).round();
                            let local_x = base_x - 127.0;
                            let rel_y = local_y - item.top - 14.0;
                            if rel_y < 0.0 {
                                return true;
                            }
                            let row = (rel_y / 14.0).floor() as usize;
                            let cell_offset = rel_y - row as f32 * 14.0;
                            if cell_offset > 12.0 {
                                return true;
                            }
                            let column = if local_x >= 0.0 {
                                ((local_x / per_width).floor() as usize).min(columns.saturating_sub(1))
                            } else {
                                columns.saturating_sub(1)
                            };
                            // Only accept clicks inside the label grid's actual width.
                            let in_width = local_x >= 0.0 && local_x <= per_width * columns as f32;
                            let label_index = row * columns + column;
                            if in_width && label_index < form.labels.len() {
                                let (_, program) = form.labels[label_index].clone();
                                apply_label_program(state, &model_id, &program);
                                let key = form_variable(form);
                                let touched = state
                                    .config_values
                                    .get(&model_id)
                                    .is_some_and(|values| values.contains_key(&key));
                                if !touched {
                                    set_config_value(state, &model_id, form, label_index as f64);
                                }
                            }
                            return true;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // Wheel sectors: outer ring selects an animation / classification /
    // config animation, inner cyan wedge opens a config button.
    let dx = (mouse[0] - rl.x) / scale;
    let dy = (mouse[1] - rl.y) / scale;
    let distance = (dx * dx + dy * dy).sqrt();
    let mut theta = dy.atan2(dx);
    if theta < 0.0 {
        theta += std::f32::consts::TAU;
    }
    let sector_step = std::f32::consts::TAU / RING_SLOTS as f32;
    let spacing = std::f32::consts::PI / 90.0;
    for slot in 0..visible {
        let start = sector_step * slot as f32 + spacing;
        let end = sector_step * (slot + 1) as f32 - spacing;
        let index = page * RING_SLOTS + slot;
        let entry = &entries[index];
        if distance > 50.0 && distance < 100.0 && start < theta && theta < end {
            let key = entry.key.clone();
            if key == "#return" {
                ring_return(state);
            } else if key.starts_with('#') {
                // The original screen caps nested classification screens at 5
                // levels below the root.
                if state.ring_path.len() >= 5 {
                    return true;
                }
                let id = key.trim_start_matches('#').to_owned();
                let exists = state
                    .models
                    .iter()
                    .find(|model| model.id == model_id)
                    .and_then(|model| model.roulette.classification(&id))
                    .is_some();
                if exists {
                    state.ring_path.push(id);
                    state.ring_pages.push(0);
                    state.ring_config = None;
                    state.ring_config_scroll = 0.0;
                    state.ring_drag = None;
                }
            } else {
                // Config entries still play their own animation on the outer
                // ring, exactly like the original screen.
                let mut animation_key = key.clone();
                let label = entry.label.clone();
                if !label.starts_with('#') {
                    let model_has = |name: &str| {
                        state
                            .models
                            .iter()
                            .find(|model| model.id == model_id)
                            .is_some_and(|model| model.anims.animations.contains_key(name))
                    };
                    if !model_has(&animation_key) && model_has(&label) {
                        animation_key = label;
                    }
                }
                let exists = state
                    .models
                    .iter()
                    .find(|model| model.id == model_id)
                    .is_some_and(|model| model.anims.animations.contains_key(&animation_key));
                if exists {
                    state.anim_override = Some(animation_key);
                }
                state.roulette_anim = true;
                invalidate_preview(state);
                state.dirty = true;
                CLOSE_REQUIRED.store(true, Ordering::Relaxed);
            }
            return true;
        }
        let has_config = entry.label.starts_with('#');
        if has_config && distance > 20.0 && distance < 50.0 && start < theta && theta < end {
            let id = entry.label.trim_start_matches('#').to_owned();
            let exists = state
                .models
                .iter()
                .find(|model| model.id == model_id)
                .and_then(|model| model.roulette.button(&id))
                .is_some();
            if exists {
                state.ring_config = Some(id);
                state.ring_config_scroll = 0.0;
                state.ring_drag = None;
            }
            return true;
        }
    }
    true
}

/// Mouse wheel on the roulette: left of `x + 110` it turns wheel pages, on
/// the right column it scrolls the active config forms (step 20).
fn quick_menu_scroll(
    state: &mut State,
    width: f32,
    height: f32,
    mouse: [f32; 2],
    wheel: f64,
) -> bool {
    if wheel == 0.0 {
        return true;
    }
    let rl = ring_layout(width, height);
    let entry_data = state
        .selected
        .as_deref()
        .and_then(|id| state.models.iter().find(|model| model.id == id));
    let entries_len = current_roulette_entries(entry_data, &state.ring_path).len();
    let over_wheel = mouse[0] < rl.x + 110.0 * rl.scale;
    if over_wheel {
        if wheel > 0.0 {
            ring_toggle_page(state, entries_len, -1);
        } else {
            ring_toggle_page(state, entries_len, 1);
        }
    } else if wheel > 0.0 {
        config_scroll_by(state, -20.0);
    } else {
        config_scroll_by(state, 20.0);
    }
    true
}

/// Processes a mouse drag while the roulette is open (slider dragging).
fn quick_menu_drag(state: &mut State, width: f32, height: f32, mouse: [f32; 2]) {
    let Some((button_id, form_index)) = state.ring_drag.clone() else { return };
    let rl = ring_layout(width, height);
    let scale = rl.scale;
    let model_id = state.selected.clone().unwrap_or_default();
    let form = state
        .models
        .iter()
        .find(|model| model.id == model_id)
        .and_then(|model| model.roulette.button(&button_id))
        .and_then(|button| button.forms.get(form_index))
        .cloned();
    let Some(form) = form else { return };
    let base_x = (mouse[0] - rl.x) / scale;
    apply_slider_value(state, &model_id, &form, base_x);
}
/// One 16x16 icon from the mod's icon sheet; false when no atlas has it, so
/// the caller can fall back to a text label.
fn icon(draw: &mut dyn mod_api::DrawContext, dst: [f32; 4], uv: (f32, f32)) -> bool {
    let src = [uv.0, uv.1, 16.0, 16.0];
    if draw.sprite(ICON_SHEET, src, dst, None) {
        return true;
    }
    ICON_FALLBACKS
        .iter()
        .any(|name| draw.sprite(name, src, dst, None))
}

/// A solid border of the given thickness inside `rect`.
fn draw_border(draw: &mut dyn mod_api::DrawContext, rect: [f32; 4], color: u32, thickness: f32) {
    let [x, y, w, h] = rect;
    draw.fill([x, y, w, thickness], color);
    draw.fill([x, y + h - thickness, w, thickness], color);
    draw.fill([x, y + thickness, thickness, h - thickness * 2.0], color);
    draw.fill([x + w - thickness, y + thickness, thickness, h - thickness * 2.0], color);
}

fn ensure_widgets<'a>(
    _host: &'a dyn ClientHost,
    state: &'a mut State,
    screen_rect: [f32; 4],
) -> (&'a mut Widgets, WidgetId, WidgetId, WidgetId) {
    let needs_build = state
        .widgets
        .as_ref()
        .is_none_or(|widgets| widgets.rect != screen_rect);
    if needs_build {
        let at = layout(screen_rect[2], screen_rect[3]);
        let areas = rects(&at);
        let mut group = Widgets::new();
        let mut field = TextField::new(areas.search, 64);
        field.message = "搜索模型".to_owned();
        field.text_color = CREAM;
        let search = group.add_text_field(field);
        let prev = group.add_button(Button::new(areas.prev, Text::literal("前一页")));
        let next = group.add_button(Button::new(areas.next, Text::literal("后一页")));
        state.widgets = Some(ScreenWidgets {
            group,
            search,
            prev,
            next,
            rect: screen_rect,
        });
    }
    let widgets = state.widgets.as_mut().expect("widgets just built");
    (
        &mut widgets.group,
        widgets.search,
        widgets.prev,
        widgets.next,
    )
}

/// The models the screen lists: sorted by id (the load order), filtered by
/// the star category and the search box (id or display name).
fn filtered(state: &State) -> Vec<usize> {
    let search = state
        .widgets
        .as_ref()
        .and_then(|widgets| widgets.group.text_field(widgets.search))
        .map(|field| field.value().to_lowercase())
        .unwrap_or_default();
    state
        .models
        .iter()
        .enumerate()
        .filter(|(_, model)| !state.star_only || state.stars.iter().any(|id| id == &model.id))
        .filter(|(_, model)| {
            search.is_empty()
                || model.id.contains(&search)
                || model.display.to_lowercase().contains(&search)
        })
        .map(|(index, _)| index)
        .collect()
}

fn max_page(count: usize) -> usize {
    count.saturating_sub(1) / CARDS_VISIBLE
}

fn toggle_star(state: &mut State, id: &str) {
    if let Some(at) = state.stars.iter().position(|star| star == id) {
        state.stars.remove(at);
    } else {
        state.stars.push(id.to_owned());
    }
    state.dirty = true;
}

fn select_model(state: &mut State, id: &str) {
    // Picking a model is an explicit request to use it; if rendering was
    // switched off in the settings tab, turn it back on so the click works.
    state.settings.insert("enabled".to_owned(), true);
    state.anim_override = None;
    state.roulette_anim = false;
    if state.selected.as_deref() != Some(id) {
        state.selected = Some(id.to_owned());
        state.texture_index = 0;
        state.anims.clear();
        invalidate_preview(state);
    }
    state.dirty = true;
}

/// Cycles the selected model's texture (the left strip's texture buttons).
fn cycle_texture(state: &mut State) {
    let count = state
        .selected
        .as_deref()
        .and_then(|id| state.models.iter().find(|model| &model.id == id))
        .map_or(0, |model| model.textures.len());
    if count > 0 {
        state.settings.insert("enabled".to_owned(), true);
        state.anim_override = None;
        state.roulette_anim = false;
        state.texture_index = (state.texture_index + 1) % count;
        invalidate_preview(state);
        state.dirty = true;
    }
}

/// Word-wraps `text` to lines no wider than `limit` GUI pixels, at most
/// `max_lines` of them (`font.split`).
fn wrap_lines(
    draw: &dyn mod_api::DrawContext,
    text: &str,
    limit: f32,
    max_lines: usize,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let candidate = match lines.last() {
            None => word.to_owned(),
            Some(last) => format!("{last} {word}"),
        };
        if draw.text_width(&candidate) <= limit || lines.is_empty() {
            match lines.last_mut() {
                Some(last) => *last = candidate,
                None => lines.push(candidate),
            }
        } else if lines.len() >= max_lines {
            break;
        } else {
            lines.push(word.to_owned());
        }
    }
    if lines.is_empty() {
        lines.push(text.to_owned());
    }
    lines
}

// ---------------------------------------------------------------------------
// Hooks
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Ysm;

#[mod_api::horizon_mod]
impl Hooks for Ysm {
    fn register(&self, registrar: &mut dyn Registrar, _: &RegistrationContext) {
        let _ = registrar.register_key_mapping(
            KeyRegistration::new(KEY_MENU, "key.keyboard.y")
                .label("玩家模型界面（长按动画圆环）"),
        );
        let _ = registrar.register_setting(
            SettingSpec::toggle("enabled", "启用玩家模型", true)
                .tooltip("关闭后恢复原版玩家外观，不卸载模组。"),
        );
        let _ = registrar.register_setting(
            SettingSpec::toggle("debug", "调试模式", false)
                .tooltip("输出模型与动画调试信息，普通使用无需开启。"),
        );
    }

    fn client_tick_pre(&self, host: &mut dyn ClientHost, _: &mut ClientTickPreEvent) {
        // Heartbeat: a 1 Hz tick log that runs whether or not the player model
        // renders, so the log can tell a dead group from a silent render hook.
        let now = host.millis();
        let work_tick=with_state(|s|{s.work_tick=s.work_tick.wrapping_add(1);s.work_tick});
        if now.saturating_sub(state_heartbeat().load(Ordering::Relaxed)) >= 1000 {
            state_heartbeat().store(now, Ordering::Relaxed);
            let fired = with_state(|s| s.pose_debug.is_some());
            log::info!("ysm tick: alive, render_hook_fired={fired}");
        }
        // Track the local player's attack charge: an attack resets it in one
        // tick, which is our only client-visible "swinging" signal for YSM's
        // `swing:sword` / `v.swing_sword` combo animations.
        if host.playing() {
            if let Some(strength) = host.local_attack_strength_scale(0.0) {
                with_state(|state| {
                    if state.swing_prev_strength > 0.25
                        && strength + 0.08 < state.swing_prev_strength
                    {
                        state.swing_until = now.saturating_add(250);
                    }
                    state.swing_prev_strength = strength;
                });
            }
        }
        // The menu's model preview: (re)raster the selected model's current
        // animation frame into the GUI atlas while the menu is open, free it
        // when the menu closes. All the work runs here — in the tick, never
        // per render frame.
        if CLOSE_REQUIRED.swap(false, Ordering::Relaxed) {
            host.mod_screen_close(MOD);
        }
        if host.mod_screen() == Some(MOD) {
            // The menu's preview/card textures share the same 16 MiB
            // per-mod dynamic-texture budget as the world model's skin. A
            // 2048x2048 skin alone fills all of it, so give the budget to
            // the menu while it is open and restore the world skin on close.
            let active = with_state(|state| state.active.take());
            if let Some(active) = active {
                free_textures(host, &active);
            }
            if work_tick%5!=0 && with_state(|state| !state.quick_menu) {
                if work_tick%2==0 || with_state(|s|s.tab!=0){ensure_preview_uploaded(host);}else{ensure_card_previews(host);}
            }
        } else {
            if with_state(|state| state.preview_uploaded.take().is_some()) {
                let _ = host.free_dynamic_texture(&Identifier::parse("ysm:preview/selected").unwrap());
            }
            release_card_previews(host);
            with_state(|state| {
                state.quick_menu = false;
                // Keep `preview_cache`: reopening the picker reuses the last
                // frame instantly; only the in-flight job is discarded.
                state.preview_last = 0;
                state.preview_job = None;
                state.card_job = None;
                state.ring_config = None;
                state.ring_config_scroll = 0.0;
                state.ring_drag = None;
                state.ring_path.clear();
                state.ring_pages.clear();
                state.ring_pages.push(0);
            });
        }
        // An unlocked roulette animation is interrupted as soon as the player
        // moves; with 锁定：开 it keeps playing until another animation is
        // chosen (matching YSM's PlayerMoveEvent.switchLock handling).
        with_state(|state| {
            if state.roulette_anim
                && !state.roulette_locked
                && state.anim_override.is_some()
                && state.preview_pose.as_ref().is_some_and(|pose| pose.walk_speed > 0.05)
            {
                state.anim_override = None;
                state.roulette_anim = false;
                invalidate_preview(state);
                state.dirty = true;
            }
        });
        // Two-pool cache sweep, bounded to one small batch every 10 seconds.
        if !host.playing() && now.saturating_sub(with_state(|state| state.last_cache_sweep)) >= 10_000 {
            let stats = storage::maintain(&*host, now);
            with_state(|state| {
                state.last_cache_sweep = now;
                state.cache_stats = stats;
            });
        }
        if let Some((model, texture)) = events::take_selection_request() {
            with_state(|state| {
                if state.models.iter().any(|m| m.id == model) {
                    state.selected = Some(model.clone());
                    state.texture_index = texture;
                    state.settings.insert("enabled".to_owned(), true);
                    state.dirty = true;
                }
            });
        }
        // Y toggles the model picker on a short press; holding it for 450 ms
        // opens the radial animation selector instead. Short presses fire on
        // release so holding can be told apart from a tap. While a screen is
        // open, the screen's own key handler closes it on Y/Esc; clicks are
        // drained here so a long-press release cannot immediately reopen or
        // close the ring.
        if host.mod_screen() == Some(MOD) {
            let _ = host.consume_click(MOD, KEY_MENU);
            with_state(|state| {
                state.y_down_seen = false;
                state.y_hold_start = None;
                state.y_hold_fired = false;
                state.y_click_pending = false;
            });
        } else {
            let menu_clicked = host.consume_click(MOD, KEY_MENU);
            let menu_down = host.playing() && host.is_down(MOD, KEY_MENU);
            let mut open_ring = false;
            let mut toggle_picker = false;
            with_state(|state| {
                if menu_down {
                    if !state.y_down_seen {
                        state.y_down_seen = true;
                        state.y_hold_start = Some(now);
                        state.y_hold_fired = false;
                        state.y_click_pending = false;
                    }
                    if menu_clicked {
                        state.y_click_pending = true;
                    }
                    if !state.y_hold_fired {
                        let start = *state.y_hold_start.get_or_insert(now);
                        if now.saturating_sub(start) >= LONG_PRESS_MS {
                            state.y_hold_fired = true;
                            state.y_click_pending = false;
                            state.quick_menu = true;
                            state.action_page = 0;
                            state.part_page = 0;
                            state.ring_path.clear();
                            state.ring_pages.clear();
                            state.ring_pages.push(0);
                            state.ring_config = None;
                            state.ring_config_scroll = 0.0;
                            state.ring_drag = None;
                            open_ring = true;
                        }
                    }
                } else if state.y_down_seen {
                    if menu_clicked {
                        state.y_click_pending = true;
                    }
                    if !state.y_hold_fired && state.y_click_pending {
                        toggle_picker = true;
                    }
                    state.y_down_seen = false;
                    state.y_hold_start = None;
                    state.y_hold_fired = false;
                    state.y_click_pending = false;
                } else if menu_clicked {
                    toggle_picker = true;
                }
            });
            if open_ring {
                let _ = host.mod_screen_open(MOD);
            } else if toggle_picker {
                with_state(|state| state.quick_menu = false);
                let _ = host.mod_screen_open(MOD);
            }
        }
        // First tick: initial selection scan, still cheap. Pop one queued model
        // under the lock, then run the heavy decode with the lock released: an
        // engine budget overrun cannot re-enter a held mutex, so an interrupted
        // import degrades to a retry instead of killing the whole group.
        if !with_state(|state| state.loaded) {
            signature::load_trusted_keys(&*host);
        }
        let job = with_state(|state| {
            if !state.loaded {
                state.loaded = true;
                let prefs = load_selection(&*host);
                state.selected = prefs.model;
                // Old schema stored a texture index into the alphabetically
                // sorted list, so a 32x32 `arrow` icon could sit at slot 0.
                // Reset once on migration to the model's real default texture.
                state.texture_index = if prefs.legacy_texture { 0 } else { prefs.texture };
                state.stars = prefs.stars;
                state.settings = prefs.settings;
                state.parts_enabled = prefs.parts_enabled;
                state.anim_override = prefs.anim_override;
                state.roulette_anim = false;
                signature::set_strict(
                    state.settings.get("strict_signature").copied().unwrap_or(false),
                );
                let files = sources::scan(&*host);
                queue_files(state, files);
            }
            let full_catalog = host.mod_screen() == Some(MOD) && !state.quick_menu;
            let visible=visible_cards(state,full_catalog);
            let card=prune_residents(state,&visible);
            pop_import(&mut state.pending, state.selected.as_deref(), card.as_deref(), work_tick)
        });
        let stale=with_state(|state| {
            if state.active.as_ref().is_some_and(|a|state.selected.as_deref()!=Some(a.model.as_str()) ||
                !state.models.iter().any(|m|m.id==a.model && m.resident)) {
                state.anims.clear();
                state.active.take()
            } else {None}
        });
        if let Some(active)=stale {free_textures(host,&active);}
        let did_import=job.is_some();
        if let Some(name) = job {
            let id = sources::model_id_of(&name);
            signature::clear_last();
            let started = host.millis();
            let read = sources::read(&*host, &name);
            let after_read = host.millis();
            let outcome = read.and_then(|bytes| sources::load(&*host, &name, &bytes));
            let after_parse = host.millis();
            log::info!("ysm import {id}: read={}ms decode_parse={}ms success={}",
                after_read.saturating_sub(started), after_parse.saturating_sub(after_read), outcome.is_ok());
            if outcome.is_ok() {
                let stale=with_state(|s|{
                    if s.active.as_ref().is_some_and(|active|active.model==id){s.anims.clear();s.active.take()}else{None}
                });
                if let Some(active)=stale{free_textures(host,&active);}
                storage::touch(&*host, &name, now);
                if let Some(status) = signature::last_status() {
                    with_state(|state| state.signature_status = Some(status));
                    events::emit(
                        &*host,
                        events::SIGNATURE,
                        &serde_json::json!({"model": id, "status": format!("{status:?}")}).to_string(),
                    );
                }
            }
            with_state(|state| match outcome {
                Ok(entry) => {
                    log::info!(
                        "ysm: loaded model {} ({}) from {name}, {} bones, {} textures, {} animation clips, {} controllers",
                        entry.id,
                        entry.display,
                        entry.geo.bones.len(),
                        entry.textures.len(),
                        entry.anims.animations.len(),
                        entry.controllers.controllers.len()
                    );
                    let id = entry.id.clone();
                    state.models.retain(|model| model.id != id);
                    state.models.push(entry);
                    state.models.sort_by(|a, b| a.id.cmp(&b.id));
                    if state.preview_cache.as_ref().is_some_and(|cache| cache.model == id) {
                        state.preview_cache = None;
                    }
                    if state.card_job.as_ref().is_some_and(|job| job.model == id) {
                        state.card_job = None;
                    }
                    if state.preview_job.as_ref().is_some_and(|job| job.model == id) {
                        invalidate_preview(state);
                    }
                }
                Err(error) => {
                    state.card_failures.insert(id.clone());
                    log::warn!("ysm: cannot load {name}: {error}");
                    state.import_status = Some(format!("导入 {name} 失败：{error}"));
                }
            });
        }
        with_state(|state| {
            // Poll the native picker's outcome.
            if state.import_poll > 0 {
                state.import_poll -= 1;
                match host.data_file_import(MOD) {
                    DataFileImport::Picking => {}
                    DataFileImport::Done { copied } => {
                        state.import_poll = 0;
                        state.import_status = Some(format!("已导入 {copied} 个文件"));
                        if copied > 0 {
                            let files = sources::scan(&*host);
                            queue_files(state, files);
                        }
                    }
                    DataFileImport::Unavailable => {
                        state.import_poll = 0;
                        state.import_status = Some("无法打开文件选择器".to_owned());
                    }
                    _ => {
                        state.import_poll = 0;
                    }
                }
            }
            // A new texture upload and native mesh creation must not stack
            // in the same tick. A catalog import also owns its tick budget.
            if work_tick%5!=0&&!did_import{activate_textures(&mut *host,state);}
            // Retained meshes were slower on the user's iOS device; do not
            // allocate or submit them. The original quad path is restored.

            if work_tick%10==0 && host.mod_screen()!=Some(MOD){trim_decoded_textures(state);}
            if work_tick % 100 == 0 {
                let now = host.millis();
                state.anims.retain(|id, memory| *id <= 2 || now.saturating_sub(memory.last_used_millis) <= 30_000);
            }
            if state.dirty && host.millis().saturating_sub(state.saved_at) > 400 {
                state.dirty = false;
                state.saved_at = host.millis();
                save_selection(&*host, state);
            }
        });
    }

    fn register_client_commands(&self, _host: &mut dyn ClientHost, event: &mut mod_api::RegisterClientCommandsEvent<'_>) {
        ysm_commands::register(event);
    }

    fn command(&self, host: &mut dyn ClientHost, event: &mut mod_api::CommandEvent<'_>) -> Flow {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_mut()
            && ysm_commands::run(host, state, event.command)
        {
            event.cancelled = true;
            return Flow::Cancel;
        }
        Flow::Continue
    }

    fn mod_event(&self, host: &dyn ClientHost, event: &mut mod_api::ModEventEvent<'_>) {
        match event.name {
            events::STATUS => {
                let status = with_state(|state| {
                    serde_json::json!({
                        "model": state.selected,
                        "animation": state.anim_override,
                        "cache": {
                            "hot": state.cache_stats.hot,
                            "cold": state.cache_stats.cold,
                            "swept": state.cache_stats.swept,
                        },
                    })
                    .to_string()
                });
                *event.response = status;
            }
            events::SET_ANIMATION => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(event.payload) {
                    let anim = value
                        .get("animation")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    with_state(|state| {
                        state.anim_override = anim;
                        state.roulette_anim = false;
                        invalidate_preview(state);
                        state.dirty = true;
                    });
                    *event.response = "{\"cancel\":false}".into();
                } else {
                    *event.response = "{\"cancel\":true}".into();
                }
            }
            events::PLAY_SOUND => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(event.payload)
                    && let Some(effect) = value.get("effect").and_then(serde_json::Value::as_str)
                    && with_state(|state| pref_bool(state, host, "sound", true))
                {
                    crate::sound::play(host, effect, host.millis());
                }
                *event.response = "{\"cancel\":false}".into();
            }
            _ => {}
        }
        events::on_event(host, event.name, event.payload, event.response);
    }

    fn camera_pose(&self, host: &dyn ClientHost, event: &mut mod_api::CameraPoseEvent<'_>) {
        if !host.camera_type().is_first_person() {
            return;
        }
        if !with_state(|state| {
            enabled(state, host) && pref_bool(state, host, "body", false)
        }) {
            return;
        }
        let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.as_ref() else { return };
        let Some(entry) = state
            .active
            .as_ref()
            .and_then(|active| state.models.iter().find(|model| model.id == active.model))
        else {
            return;
        };
        // YSM's ViewLocator (or Head pivot fallback) replaces the vanilla
        // 1.62-block eye height; keep stance/swim offsets relative to vanilla.
        let desired = render::view_eye_height(&entry.geo);
        if desired.is_finite() {
            event.position[1] += f64::from(desired - 1.62);
        }
    }

    fn render_hand(&self, host: &dyn ClientHost, event: &mut RenderHandEvent<'_, '_>) -> Flow {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_mut() {
            render_ext::background(host, event, state);
        }
        Flow::Continue
    }

    fn render_arm(&self, host: &dyn ClientHost, event: &mut mod_api::RenderArmEvent<'_>) -> Flow {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_mut() {
            render_ext::arm(host, event, state);
            if event.cancelled { return Flow::Cancel; }
        }
        Flow::Continue
    }

    fn render_worn_equipment(&self, host: &dyn ClientHost, event: &mut mod_api::RenderWornEquipmentEvent<'_>) {
        let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_ref() {
            render_ext::worn_equipment(host, event, state);
        }
    }

    fn render_first_person_body(&self, host: &dyn ClientHost, event: &mut mod_api::RenderFirstPersonBodyEvent<'_>) {
        let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_ref() {
            render_ext::first_person_body(host, event, state);
        }
    }

    fn entity_outline(&self, host: &dyn ClientHost, event: &mut mod_api::EntityOutlineEvent<'_>) {
        let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_ref() {
            render_ext::outline(host, event, state);
        }
    }

    fn render_player_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut RenderPlayerPreEvent<'_>,
    ) -> Flow {
        if !with_state(|state| pref_bool(state, host, "enabled", true)) {
            return Flow::Continue;
        }
        let player = event.player;
        let mut pose = player_pose(host, &player);
        if event.who.local {
            let now = host.millis();
            let until = with_state(|state| state.swing_until);
            pose.swing_sword = now < until && pose.hold_kind == "sword";
        }
        let mut guard = STATE.lock().unwrap_or_else(|error| error.into_inner());
        let Some(state) = guard.as_mut() else {
            return Flow::Continue;
        };
        pose.extra_vars = extra_vars_for_state(state);
        if event.who.local {
            state.preview_pose = Some(pose.clone());
        }
        let Some(model_id) = state.selected.as_deref() else {
            return Flow::Continue;
        };
        let Some(index) = state.models.iter().position(|model| model.id == model_id) else {
            return Flow::Continue;
        };
        let Some(active) = state.active.as_ref() else {
            return Flow::Continue;
        };
        if active.model != model_id {
            return Flow::Continue;
        }
        // Standard YSM does not render the world-space player body in first
        // person unless first-person-body is explicitly enabled. Previously
        // this path still evaluated every Molang channel and submitted every
        // visible quad only to hide AllHead, doubling/tripling the arm's work
        // each frame. Keep `preview_pose` updated above so the first-person
        // arm still receives the real player pose, cancel the vanilla body,
        // and skip the whole-model pass.
        if event.who.local
            && host.camera_type().is_first_person()
            && !pref_bool(state, host, "body", false)
        {
            event.cancelled = true;
            return Flow::Cancel;
        }
        let sprite = active.sprite.clone();
        let mirror = active.mirror.clone();
        let entry = &state.models[index];
        let mut hidden = hidden_part_roots(state, entry);
        if event.who.local && host.camera_type().is_first_person() {
            hidden.extend(render::find_bones(&entry.geo, &["allhead"]));
        }
        let memory = state.anims.entry(player.id).or_default();
        if memory.physics.is_empty() && !entry.physics.is_empty() {
            memory.physics = entry.physics.clone();
        }
        let now = host.millis();
        memory.last_used_millis = now;
        let values = render::base_vars(&pose, pose.age - memory.start);
        let mut vars = crate::molang::Vars::new(&values);
        render::apply_extra_vars(&mut vars, &pose);
        let animation = choose_with_override(entry, memory, &pose, &mut vars, now as f64, state.anim_override.as_deref());
        let frame_tick = animation
            .iter()
            .find(|layer| layer.animation.name == memory.name)
            .or_else(|| animation.first())
            .map_or(0.0, |layer| layer.tick);
        state.pose_debug = Some((
            pose.age,
            pose.walk_speed,
            pose.on_ground,
            memory.name.clone(),
            frame_tick,
        ));
        // Log the pose twice a second: the player cannot read the menu's debug
        // line while walking, but the log captures the walk afterward.
        if now - state.last_pose_log >= 250 {
            state.last_pose_log = now;
            state.pose_history.push((
                memory.name.clone(),
                pose.on_ground,
                pose.walk_speed,
            ));
            if state.pose_history.len() > 64 {
                state.pose_history.remove(0);
            }
        }
        let cues = render::frame_cues(memory, &animation);
        if hidden.is_empty() {
            render::draw(
                &entry.geo,
                &animation,
                &pose,
                &sprite,
                mirror.as_deref(),
                &mut memory.physics,
                &mut *event.draw,
            )
        } else {
            render::draw_bones_hiding(
                &entry.geo,
                &animation,
                &pose,
                &sprite,
                mirror.as_deref(),
                &mut memory.physics,
                &mut *event.draw,
                &hidden,
            )
        };
        memory.last_tick = frame_tick;
        let record = state
            .settings
            .get("physics_rec")
            .copied()
            .or_else(|| host.setting_bool("physics_rec"))
            .unwrap_or(false);
        if record
            && now.saturating_sub(state.last_physics_record) >= 250
            && !memory.physics.is_empty()
        {
            state.last_physics_record = now;
            if let Ok(line) = serde_json::to_string(&memory.physics.snapshot(pose.age)) {
                state.physics_frames.push(line);
                if state.physics_frames.len() > 64 {
                    state.physics_frames.remove(0);
                }
            }
        }
        for (kind, effect) in cues {
            if kind == "sound" && pref_bool(state, host, "sound", true) {
                crate::sound::play(host, &effect, now);
            }
            events::emit(
                host,
                events::CUE,
                &format!("{{\"kind\":\"{kind}\",\"effect\":\"{effect}\",\"model\":\"{}\",\"uuid\":\"{:?}\"}}", entry.id, player.id),
            );
        }
        event.cancelled = true;
        Flow::Cancel
    }

    fn screen_render_post(&self, host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
        if host.mod_screen() != Some(MOD) {
            return;
        }
        let [width, height] = event.draw.size();
        let mouse = event.screen.mouse;
        let mut guard = STATE.lock().unwrap_or_else(|error| error.into_inner());
        let Some(state) = guard.as_mut() else {
            return;
        };
        let draw = &mut *event.draw;
        let at = layout(width, height);
        let areas = rects(&at);
        if state.quick_menu {
            draw_quick_menu(draw, host, state, &at, mouse);
            return;
        }
        let show_id = pref_bool(state, host, "show_id", false);

        // Page clamp and the widget group (search, previous/next page).
        let listed = filtered(state);
        let pages = max_page(listed.len()) + 1;
        if state.page >= pages {
            state.page = pages - 1;
        }
        ensure_widgets(host, state, event.screen.rect);
        if let Some(widgets) = state.widgets.as_mut() {
            if let Some(button) = widgets.group.button_mut(widgets.prev) {
                button.active = state.page > 0;
            }
            if let Some(button) = widgets.group.button_mut(widgets.next) {
                button.active = state.page + 1 < pages;
            }
            if let Some(field) = widgets.group.text_field_mut(widgets.search) {
                field.suggestion = if field.value().is_empty() {
                    Some("搜索模型...".to_owned())
                } else {
                    None
                };
            }
        }

        // The original YSM picker: two charcoal panels separated by a dark gap.
        draw.fill([0.0, 0.0, width, height], OVERLAY);
        draw.fill([at.x, at.y, PANEL_W, PANEL_H], GAP_BG);
        draw.fill([at.x, at.y, 158.0 * UI_SCALE, PANEL_H], BG);
        draw.fill(
            [at.x + 164.0 * UI_SCALE, at.y, PANEL_W - 164.0 * UI_SCALE, PANEL_H],
            BG,
        );

        // Checkbox above the panel, as in Yes Steve Model's model picker.
        let check_box = [
            areas.prefer_id[0] + 2.0 * UI_SCALE,
            areas.prefer_id[1] + (areas.prefer_id[3] - 13.0 * UI_SCALE) / 2.0,
            13.0 * UI_SCALE,
            13.0 * UI_SCALE,
        ];
        draw.fill(check_box, if show_id { CARD_SELECTED } else { CARD_BG });
        if show_id {
            // Tiny pixel tick so it works with the game's bitmap font.
            let u = check_box[2] / 13.0;
            draw.fill([check_box[0] + 3.0 * u, check_box[1] + 6.0 * u, 2.0 * u, 2.0 * u], CREAM);
            draw.fill([check_box[0] + 5.0 * u, check_box[1] + 8.0 * u, 2.0 * u, 2.0 * u], CREAM);
            draw.fill([check_box[0] + 7.0 * u, check_box[1] + 5.0 * u, 2.0 * u, 2.0 * u], CREAM);
            draw.fill([check_box[0] + 9.0 * u, check_box[1] + 3.0 * u, 2.0 * u, 2.0 * u], CREAM);
        } else {
            draw_border(draw, check_box, GRAY, 1.0);
        }
        draw.text(
            "优先显示模型 ID",
            [
                check_box[0] + check_box[2] + 4.0 * UI_SCALE,
                areas.prefer_id[1] + (areas.prefer_id[3] - 8.0) / 2.0,
            ],
            CREAM,
            false,
        );

        // Left strip, top row: texture count, texture switcher, star.
        let selected_entry = state
            .selected
            .as_deref()
            .and_then(|id| state.models.iter().find(|model| &model.id == id));
        let count_label = selected_entry
            .map(|entry| entry.textures.len().to_string())
            .unwrap_or_default();
        flat_button(draw, areas.count, &count_label, inside(areas.count, mouse), false);
        let texture_label = selected_entry
            .and_then(|entry| entry.textures.get(state.texture_index))
            .map(|texture| texture.name.clone())
            .unwrap_or_else(|| "贴图".to_owned());
        flat_button(draw, areas.texture, &texture_label, inside(areas.texture, mouse), false);
        let starred = state
            .selected
            .as_deref()
            .is_some_and(|id| state.stars.iter().any(|star| star == id));
        flat_button(
            draw,
            areas.star,
            if starred { "已藏" } else { "藏" },
            inside(areas.star, mouse),
            false,
        );

        // Preview: the animated software render, or the vanilla player entity.
        let _ = draw.push_clip(at.preview_clip());
        let preview = state
            .preview_uploaded
            .as_ref()
            .map(|(_id, _texture, width, height)| (*width, *height));
        match preview {
            Some((width, height)) => {
                draw.sprite(
                    PREVIEW_ID,
                    [0.0, 0.0, width as f32, height as f32],
                    at.preview_sprite_dst(width, height),
                    None,
                );
            }
            None => {
                if selected_entry.is_some() && !enabled(state, host) {
                    let box_rect = at.preview_box();
                    let line1 = "模型渲染已关闭";
                    let line2 = "到“设置”页打开启用开关";
                    let w1 = draw.text_width(line1);
                    let w2 = draw.text_width(line2);
                    let cx = (box_rect[0] + box_rect[2]) / 2.0;
                    let cy = (box_rect[1] + box_rect[3]) / 2.0;
                    draw.text(line1, [cx - w1 / 2.0, cy - 10.0], GRAY, false);
                    draw.text(line2, [cx - w2 / 2.0, cy + 2.0], DEBUG_GRAY, false);
                } else if let Some(player) = host.local_player() {
                    let view = GuiEntityView::new(
                        at.preview_box(),
                        74.0 * UI_SCALE,
                        0.0625 * UI_SCALE,
                        GuiEntityLook::At(mouse),
                    );
                    let _ = draw.entity(&GuiEntity::existing(player.entity()), view);
                }
            }
        }
        let _ = draw.pop_clip();

        // Model name, version and the vanilla-skin button under the preview.
        if let Some(entry) = selected_entry {
            let name = if show_id { entry.id.as_str() } else { entry.display.as_str() };
            let lines = wrap_lines(draw, name, 140.0 * UI_SCALE, 2);
            let mut line_y = at.y + 230.0 * UI_SCALE;
            for line in &lines {
                let line_width = draw.text_width(line);
                draw.text(
                    line,
                    [at.x + (158.0 * UI_SCALE - line_width) / 2.0, line_y],
                    CREAM,
                    false,
                );
                line_y += 11.0 * UI_SCALE;
            }
        }
        draw.text(
            &format!("ysm {}", env!("CARGO_PKG_VERSION")),
            [at.x + 10.0 * UI_SCALE, at.y + 254.0 * UI_SCALE],
            DEBUG_GRAY,
            false,
        );
        flat_button(
            draw,
            areas.vanilla,
            "原版",
            inside(areas.vanilla, mouse),
            state.selected.is_none(),
        );

        // Top toolbar: categories, import, actions, parts, settings, debug.
        flat_button(
            draw,
            areas.star_category,
            "收藏",
            inside(areas.star_category, mouse),
            state.tab == 0 && state.star_only,
        );
        flat_button(
            draw,
            areas.all,
            "模型",
            inside(areas.all, mouse),
            state.tab == 0 && !state.star_only,
        );
        flat_button(draw, areas.import, "导入", inside(areas.import, mouse), false);
        flat_button(
            draw,
            areas.actions,
            "动作",
            inside(areas.actions, mouse),
            state.tab == 2,
        );
        flat_button(
            draw,
            areas.parts,
            "部件",
            inside(areas.parts, mouse),
            state.tab == 4,
        );
        flat_button(
            draw,
            areas.settings,
            "设置",
            inside(areas.settings, mouse),
            state.tab == 1,
        );
        flat_button(
            draw,
            areas.debug,
            "调试",
            inside(areas.debug, mouse),
            state.tab == 3,
        );

        if state.tab == 0 {
            // Model cards: thumbnail on top, name strip at the bottom and a
            // pink border on the selected model, matching the original UI.
            let first = state.page * CARDS_VISIBLE;
            for index in 0..CARDS_VISIBLE {
                let Some(model_index) = listed.get(first + index) else {
                    break;
                };
                let entry = &state.models[*model_index];
                let rect = at.card(index);
                let is_selected = state.selected.as_deref() == Some(entry.id.as_str());
                draw.fill(rect, CARD_BG);
                let label_y = rect[1] + rect[3] - CARD_LABEL_H;
                let image_rect = [
                    rect[0] + 2.0,
                    rect[1] + 2.0,
                    rect[2] - 4.0,
                    rect[3] - CARD_LABEL_H - 4.0,
                ];
                let preview = state
                    .card_previews
                    .get(index)
                    .and_then(|preview| preview.as_ref())
                    .filter(|preview| preview.model == entry.id);
                if let Some(preview) = preview {
                    draw.sprite(
                        &card_preview_id(index),
                        [0.0, 0.0, preview.width as f32, preview.height as f32],
                        image_rect,
                        None,
                    );
                } else {
                    let name = if show_id { entry.id.as_str() } else { entry.display.as_str() };
                    let lines = wrap_lines(draw, name, rect[2] - 8.0, 3);
                    let total_height = lines.len() as f32 * 10.0;
                    let mut line_y = rect[1] + (rect[3] - CARD_LABEL_H - total_height) / 2.0;
                    for line in &lines {
                        let line_width = draw.text_width(line);
                        draw.text(
                            line,
                            [rect[0] + (rect[2] - line_width) / 2.0, line_y],
                            DEBUG_GRAY,
                            false,
                        );
                        line_y += 10.0;
                    }
                }
                draw.fill(
                    [rect[0] + 1.0, label_y, rect[2] - 2.0, CARD_LABEL_H - 1.0],
                    CARD_LABEL_BG,
                );
                let name = if show_id { entry.id.as_str() } else { entry.display.as_str() };
                let lines = wrap_lines(draw, name, rect[2] - 8.0, 2);
                if lines.len() > 1 {
                    let line_height = 9.5;
                    let total_height = line_height * lines.len() as f32;
                    let mut line_y = label_y + (CARD_LABEL_H - total_height) / 2.0 - 1.0;
                    for line in &lines {
                        let line_width = draw.text_width(line);
                        draw.text(
                            line,
                            [rect[0] + (rect[2] - line_width) / 2.0, line_y],
                            CREAM,
                            false,
                        );
                        line_y += line_height;
                    }
                } else {
                    let line_width = draw.text_width(&lines[0]);
                    draw.text(
                        &lines[0],
                        [
                            rect[0] + (rect[2] - line_width) / 2.0,
                            label_y + (CARD_LABEL_H - 8.0) / 2.0,
                        ],
                        CREAM,
                        false,
                    );
                }
                if is_selected {
                    draw_border(draw, rect, CARD_SELECTED, 1.5);
                } else if inside(rect, mouse) {
                    draw_border(draw, rect, CREAM, 1.0);
                }
            }

            // Search field and the previous/next page widgets.
            if let Some(widgets) = state.widgets.as_mut() {
                let _ = widgets.group.draw(draw, host, mouse);
            }
            let info = format!("{}/{}", state.page + 1, pages);
            let info_width = draw.text_width(&info);
            draw.text(
                &info,
                [
                    at.x + 328.0 * UI_SCALE - info_width / 2.0,
                    at.y + 266.0 * UI_SCALE,
                ],
                CREAM,
                false,
            );
        } else {
            draw_tab_content(draw, host, state, &at, mouse);
            if state.tab == 2 {
                let selected = state
                    .selected
                    .as_deref()
                    .and_then(|id| state.models.iter().find(|model| model.id == id));
                let pages = page_count(animation_entries(selected).len(), 7);
                let page = state.action_page.min(pages - 1);
                draw_pager(draw, &at, page, pages, mouse, areas.prev, areas.next);
            } else if state.tab == 4 {
                let parts = state
                    .selected
                    .as_deref()
                    .and_then(|id| state.models.iter().find(|model| model.id == id))
                    .map(|entry| entry.parts.len())
                    .unwrap_or(0);
                let pages = page_count(parts, 6);
                let page = state.part_page.min(pages - 1);
                draw_pager(draw, &at, page, pages, mouse, areas.prev, areas.next);
            }
        }
        if let Some(status) = state.import_status.as_deref() {
            draw.text(
                status,
                [at.x + 170.0 * UI_SCALE, at.y + 298.0 * UI_SCALE],
                GRAY,
                false,
            );
        } else if state.tab == 2 {
            draw.text(
                "长按 Y 打开动画圆环菜单",
                [at.x + 170.0 * UI_SCALE, at.y + 298.0 * UI_SCALE],
                DEBUG_GRAY,
                false,
            );
        } else if state.tab == 4 {
            let selected_entry = state
                .selected
                .as_deref()
                .and_then(|id| state.models.iter().find(|model| model.id == id));
            let parts = selected_entry.map(|entry| entry.parts.as_slice()).unwrap_or(&[]);
            let status = if parts.is_empty() {
                "当前模型没有额外模型".to_owned()
            } else {
                let enabled = selected_entry
                    .map(|entry| enabled_parts(state, &entry.id))
                    .unwrap_or(&[]);
                let enabled_count = parts
                    .iter()
                    .filter(|part| enabled.iter().any(|key| key == &part.key))
                    .count();
                format!("已开启 {enabled_count}/{} 个部件（默认仅人物）", parts.len())
            };
            draw.text(
                &status,
                [at.x + 170.0 * UI_SCALE, at.y + 298.0 * UI_SCALE],
                GRAY,
                false,
            );
        }
    }

    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        if host.mod_screen() != Some(MOD) || event.screen.id != "mod" {
            return Flow::Continue;
        }
        let mouse = event.screen.mouse;
        let button = event.button;
        let screen_rect = event.screen.rect;
        let at = layout(screen_rect[2], screen_rect[3]);
        let quick = with_state(|state| state.quick_menu);
        if quick {
            if button == 0 {
                with_state(|state| {
                    quick_menu_click(
                        state,
                        host,
                        &at,
                        screen_rect[2],
                        screen_rect[3],
                        mouse,
                    );
                });
            }
            return Flow::Cancel;
        }
        let mut do_import = false;
        let consumed = with_state(|state| {
            let at = layout(screen_rect[2], screen_rect[3]);
            let areas = rects(&at);
            if inside(areas.prefer_id, mouse) {
                let current = pref_bool(state, host, "show_id", false);
                state.settings.insert("show_id".to_owned(), !current);
                state.dirty = true;
                return true;
            }
            if !inside(at.panel(), mouse) {
                return false;
            }
            // Toolbar buttons work on every tab.
            if inside(areas.star_category, mouse) {
                state.tab = 0;
                state.star_only = true;
                state.page = 0;
                return true;
            }
            if inside(areas.all, mouse) {
                state.tab = 0;
                state.star_only = false;
                state.page = 0;
                return true;
            }
            if inside(areas.import, mouse) {
                do_import = true;
                return true;
            }
            if inside(areas.actions, mouse) {
                state.tab = 2;
                return true;
            }
            if inside(areas.parts, mouse) {
                state.tab = 4;
                return true;
            }
            if inside(areas.settings, mouse) {
                state.tab = 1;
                return true;
            }
            if inside(areas.debug, mouse) {
                state.tab = 3;
                return true;
            }
            // Left strip controls: texture switcher, star, vanilla.
            if inside(areas.count, mouse) || inside(areas.texture, mouse) {
                cycle_texture(state);
                return true;
            }
            if inside(areas.star, mouse) {
                if let Some(id) = state.selected.clone() {
                    toggle_star(state, &id);
                }
                return true;
            }
            if inside(areas.vanilla, mouse) {
                state.selected = None;
                state.texture_index = 0;
                state.dirty = true;
                return true;
            }
            if state.tab != 0 {
                match state.tab {
                    1 => {
                        for (index, (key, _, default)) in SETTING_KEYS.iter().enumerate() {
                            if inside(row_rect(&at, index), mouse) {
                                let current = pref_bool(state, host, key, *default);
                                state.settings.insert((*key).to_owned(), !current);
                                if *key == "strict_signature" {
                                    signature::set_strict(!current);
                                    signature::load_trusted_keys(host);
                                }
                                state.dirty = true;
                                break;
                            }
                        }
                    }
                    2 => {
                        let entry = state
                            .selected
                            .as_deref()
                            .and_then(|id| state.models.iter().find(|m| m.id == id));
                        let rows = animation_entries(entry);
                        let pages = page_count(rows.len(), 7);
                        let page = state.action_page.min(pages - 1);
                        if inside(areas.prev, mouse) {
                            if page > 0 {
                                state.action_page = page - 1;
                            }
                        } else if inside(areas.next, mouse) {
                            if page + 1 < pages {
                                state.action_page = page + 1;
                            }
                        } else {
                            for slot in 0..7 {
                                if !inside(row_rect(&at, slot), mouse) {
                                    continue;
                                }
                                let Some(row) = rows.get(page * 7 + slot) else {
                                    break;
                                };
                                state.anim_override = row.clone();
                                state.roulette_anim = false;
                                invalidate_preview(state);
                                state.dirty = true;
                                break;
                            }
                        }
                    }
                    4 => {
                        let selected = state
                            .selected
                            .clone()
                            .and_then(|id| state.models.iter().position(|m| m.id == id));
                        let Some(model_index) = selected else {
                            return true;
                        };
                        let model_id = state.models[model_index].id.clone();
                        let part_count = state.models[model_index].parts.len();
                        let pages = page_count(part_count, 6);
                        let page = state.part_page.min(pages - 1);
                        if inside(areas.prev, mouse) {
                            if page > 0 {
                                state.part_page = page - 1;
                            }
                        } else if inside(areas.next, mouse) {
                            if page + 1 < pages {
                                state.part_page = page + 1;
                            }
                        } else {
                            let mut toggled = false;
                            for slot in 0..6 {
                                if !inside(row_rect(&at, slot), mouse) {
                                    continue;
                                }
                                let index = page * 6 + slot;
                                if let Some(part) = state.models[model_index].parts.get(index) {
                                    let key = part.key.clone();
                                    toggle_part(state, &model_id, &key);
                                }
                                toggled = true;
                                break;
                            }
                            if !toggled {
                                let row = row_rect(&at, 6);
                                let half = (row[2] - 4.0) / 2.0;
                                let only_character = [row[0], row[1], half, row[3]];
                                let all_parts = [row[0] + half + 4.0, row[1], half, row[3]];
                                if inside(only_character, mouse) {
                                    set_model_parts(state, &model_id, Vec::new());
                                } else if inside(all_parts, mouse) {
                                    let keys = state.models[model_index]
                                        .parts
                                        .iter()
                                        .map(|part| part.key.clone())
                                        .collect();
                                    set_model_parts(state, &model_id, keys);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                return true;
            }
            let (group, _search, prev, next) = ensure_widgets(host, state, screen_rect);
            let outcome = group.mouse_pressed(host, mouse, button, event.modifiers);
            if outcome.handled() {
                if let Outcome::Pressed(id) = outcome {
                    if id == prev && state.page > 0 {
                        state.page -= 1;
                    }
                    if id == next {
                        let pages = max_page(filtered(state).len()) + 1;
                        if state.page + 1 < pages {
                            state.page += 1;
                        }
                    }
                }
                return true;
            }
            // A model card: left click selects, right click cycles its texture.
            let listed = filtered(state);
            let listed_len = listed.len();
            let pages = max_page(listed_len) + 1;
            if state.page >= pages {
                state.page = pages - 1;
            }
            let first = state.page * CARDS_VISIBLE;
            for index in 0..CARDS_VISIBLE {
                let Some(model_index) = listed.get(first + index) else {
                    break;
                };
                let rect = at.card(index);
                if !inside(rect, mouse) {
                    continue;
                }
                let id = state.models[*model_index].id.clone();
                if button == 1 && state.selected.as_deref() == Some(id.as_str()) {
                    cycle_texture(state);
                } else {
                    select_model(state, &id);
                }
                return true;
            }
            // The rest of the panel swallows the click, like a plain screen.
            true
        });
        if do_import {
            start_import(host);
        }
        if consumed {
            Flow::Cancel
        } else {
            Flow::Continue
        }
    }

    fn screen_mouse_button_released_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonReleasedPreEvent<'_>,
    ) -> Flow {
        if host.mod_screen() != Some(MOD) || event.screen.id != "mod" {
            return Flow::Continue;
        }
        if with_state(|state| state.quick_menu) {
            with_state(|state| {
                state.ring_drag = None;
            });
            return Flow::Cancel;
        }
        let handled = with_state(|state| {
            state
                .widgets
                .as_mut()
                .map(|widgets| widgets.group.mouse_released(event.button).handled())
                .unwrap_or(false)
        });
        if handled {
            Flow::Cancel
        } else {
            Flow::Continue
        }
    }

    fn screen_mouse_dragged_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseDraggedPreEvent<'_>,
    ) -> Flow {
        if host.mod_screen() != Some(MOD) || event.screen.id != "mod" {
            return Flow::Continue;
        }
        if with_state(|state| state.quick_menu) {
            let rect = event.screen.rect;
            let mouse = event.screen.mouse;
            with_state(|state| quick_menu_drag(state, rect[2], rect[3], mouse));
            return Flow::Cancel;
        }
        let handled = with_state(|state| {
            state
                .widgets
                .as_mut()
                .map(|widgets| {
                    widgets
                        .group
                        .mouse_dragged(host, event.screen.mouse, event.button)
                        .handled()
                })
                .unwrap_or(false)
        });
        if handled {
            Flow::Cancel
        } else {
            Flow::Continue
        }
    }

    fn screen_mouse_scrolled_pre(
        &self,
        _host: &dyn ClientHost,
        event: &mut ScreenMouseScrolledPreEvent<'_>,
    ) -> Flow {
        if event.screen.id != "mod" {
            return Flow::Continue;
        }
        let mouse = event.screen.mouse;
        let screen_rect = event.screen.rect;
        let at = layout(screen_rect[2], screen_rect[3]);
        let quick = with_state(|state| state.quick_menu);
        if quick {
            let consumed = with_state(|state| {
                quick_menu_scroll(state, screen_rect[2], screen_rect[3], mouse, event.scroll[1])
            });
            return if consumed {
                Flow::Cancel
            } else {
                Flow::Continue
            };
        }
        let consumed = with_state(|state| {
            if !inside(at.grid(), mouse) {
                return false;
            }
            match state.tab {
                0 => {
                    let pages = max_page(filtered(state).len()) + 1;
                    if event.scroll[1] > 0.0 && state.page > 0 {
                        state.page -= 1;
                    } else if event.scroll[1] < 0.0 && state.page + 1 < pages {
                        state.page += 1;
                    }
                }
                2 => {
                    let selected = state
                        .selected
                        .as_deref()
                        .and_then(|id| state.models.iter().find(|model| model.id == id));
                    let pages = page_count(animation_entries(selected).len(), 7);
                    if event.scroll[1] > 0.0 && state.action_page > 0 {
                        state.action_page -= 1;
                    } else if event.scroll[1] < 0.0 && state.action_page + 1 < pages {
                        state.action_page += 1;
                    }
                }
                4 => {
                    let parts = state
                        .selected
                        .as_deref()
                        .and_then(|id| state.models.iter().find(|model| model.id == id))
                        .map(|entry| entry.parts.len())
                        .unwrap_or(0);
                    let pages = page_count(parts, 6);
                    if event.scroll[1] > 0.0 && state.part_page > 0 {
                        state.part_page -= 1;
                    } else if event.scroll[1] < 0.0 && state.part_page + 1 < pages {
                        state.part_page += 1;
                    }
                }
                _ => {}
            }
            true
        });
        if consumed {
            Flow::Cancel
        } else {
            Flow::Continue
        }
    }

    fn screen_key_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenKeyPressedPreEvent<'_>,
    ) -> Flow {
        if host.mod_screen() != Some(MOD) || event.screen.id != "mod" {
            return Flow::Continue;
        }
        if with_state(|state| state.quick_menu) {
            return match event.key {
                "key.keyboard.escape" | "key.keyboard.y" => {
                    CLOSE_REQUIRED.store(true, Ordering::Relaxed);
                    Flow::Cancel
                }
                _ => Flow::Continue,
            };
        }
        let screen_rect = event.screen.rect;
        let mut consumed = false;
        with_state(|state| {
            let (group, search, _, _) = ensure_widgets(host, state, screen_rect);
            let outcome = group.key_pressed(host, event.key, event.modifiers);
            if outcome.handled() {
                consumed = true;
                return;
            }
            // While the search box has the focus, keys must not close the
            // screen or trigger shortcuts; only Esc keeps its way out.
            if group.focused() == Some(search) && event.key != "key.keyboard.escape" {
                consumed = true;
            }
        });
        if consumed {
            return Flow::Cancel;
        }
        match event.key {
            "key.keyboard.i" => {
                start_import(host);
                Flow::Cancel
            }
            "key.keyboard.y" => {
                CLOSE_REQUIRED.store(true, Ordering::Relaxed);
                Flow::Cancel
            }
            _ => Flow::Continue,
        }
    }

    fn screen_char_typed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenCharTypedPreEvent<'_>,
    ) -> Flow {
        if host.mod_screen() != Some(MOD) || event.screen.id != "mod" {
            return Flow::Continue;
        }
        if with_state(|state| state.quick_menu) {
            return Flow::Continue;
        }
        let screen_rect = event.screen.rect;
        let mut search_changed = false;
        let consumed = with_state(|state| {
            let (group, search, _, _) = ensure_widgets(host, state, screen_rect);
            let outcome = group.char_typed(host, event.c);
            if let Outcome::Changed(id) = outcome {
                if id == search {
                    search_changed = true;
                }
            }
            outcome.handled()
        });
        if search_changed {
            with_state(|state| state.page = 0);
        }
        if consumed {
            Flow::Cancel
        } else {
            Flow::Continue
        }
    }
}

