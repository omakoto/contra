use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;

use ab_glyph::{Font as _, FontRef};
use eframe::egui::{self, FontData, FontDefinitions, FontFamily, FontId, Ui};

use crate::settings::{DEFAULT_UI_FONT_SIZE, MIN_FONT_SIZE};

const CUSTOM_MONO_FONT_KEY: &str = "contra_user_mono";
const CUSTOM_TREE_FONT_KEY: &str = "contra_user_tree";
const CUSTOM_UI_FONT_KEY: &str = "contra_user_ui";
const SYSTEM_FALLBACK_FONT_KEY: &str = "contra_system_fallback";
const TREE_FONT_FAMILY: &str = "contra_tree";
const FC_FIELD_SEP: u8 = 0x1f;
const FC_RECORD_SEP: u8 = 0x1e;
/// Fontconfig's `FcPatternFormat` does not interpret `\0` as a NUL byte, so use
/// ASCII Unit/Record Separators (`\x1f` / `\x1e`) that pass through verbatim.
const FC_LIST_FORMAT: &str = "%{index}\x1f%{family}\x1f%{style}\x1f%{spacing}\x1f%{file}\x1e";
const FC_MATCH_FORMAT: &str = "%{index}\x1f%{file}\x1e";
/// Fontconfig `FC_MONO` spacing value (`100`; `FC_CHARCELL` is `110`).
const FC_SPACING_MONO: u32 = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemFont {
    pub family: String,
    pub path: PathBuf,
    pub index: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontCatalog {
    pub monospace: Vec<SystemFont>,
    pub all: Vec<SystemFont>,
}

impl FontCatalog {
    pub fn for_slot(&self, slot: FontSlot) -> &[SystemFont] {
        match slot {
            FontSlot::Editor => &self.monospace,
            FontSlot::Tree | FontSlot::Ui => &self.all,
        }
    }
}

/// Shared asynchronous system font discovery state used by both the Settings
/// dialog and the diff toolbar font picker.
#[derive(Default)]
pub struct FontCatalogState {
    catalog: Option<FontCatalog>,
    scan_rx: Option<Receiver<Result<FontCatalog, String>>>,
    scan_error: Option<String>,
}

impl FontCatalogState {
    #[cfg(test)]
    pub(crate) fn from_catalog(catalog: FontCatalog) -> Self {
        Self {
            catalog: Some(catalog),
            scan_rx: None,
            scan_error: None,
        }
    }

    pub fn ensure_scan_started(&mut self, ctx: &egui::Context) {
        if self.catalog.is_none() && self.scan_rx.is_none() && self.scan_error.is_none() {
            self.scan_rx = Some(spawn_font_scan(ctx.clone()));
        }
    }

    pub fn retry_if_failed(&mut self, ctx: &egui::Context) {
        if self.catalog.is_none() && self.scan_rx.is_none() && self.scan_error.is_some() {
            self.scan_error = None;
            self.scan_rx = Some(spawn_font_scan(ctx.clone()));
        }
    }

    pub fn poll(&mut self) {
        let Some(rx) = &self.scan_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(catalog)) => {
                self.scan_rx = None;
                self.scan_error = None;
                self.catalog = Some(catalog);
            }
            Ok(Err(err)) => {
                self.scan_rx = None;
                self.scan_error = Some(err);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.scan_rx = None;
                self.scan_error = Some("Font discovery thread terminated unexpectedly.".into());
            }
        }
    }

    pub fn fonts_for(&self, slot: FontSlot) -> Option<&[SystemFont]> {
        self.catalog.as_ref().map(|c| c.for_slot(slot))
    }

    pub fn is_scanning(&self) -> bool {
        self.scan_rx.is_some()
    }

    pub fn scan_error(&self) -> Option<&str> {
        self.scan_error.as_deref()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontSlot {
    Editor,
    Tree,
    Ui,
}

impl FontSlot {
    pub const ALL: [Self; 3] = [Self::Editor, Self::Tree, Self::Ui];

    pub const fn index(self) -> usize {
        match self {
            Self::Editor => 0,
            Self::Tree => 1,
            Self::Ui => 2,
        }
    }
}

/// Validated font data paired with its on-disk `(path, index)` identity so
/// multiple slots or the system fallback share a single `Arc<FontData>` buffer.
#[derive(Clone)]
pub struct LoadedFontFace {
    pub path: PathBuf,
    pub index: u32,
    pub data: Arc<FontData>,
}

/// Asynchronous startup font resolution event emitted in two stages:
/// configured user slot fonts first (so UI text can appear as soon as custom
/// faces are ready), followed by the probed non-Latin/CJK system fallback face.
pub enum StartupFontEvent {
    Slots([Option<(String, Result<LoadedFontFace, String>)>; 3]),
    Fallback(Option<LoadedFontFace>),
}

/// Holds the currently validated user font faces for the editor, tree views, and
/// UI chrome plus an optional system CJK/Unicode fallback so changing (or failing
/// to load) one slot leaves the others untouched without re-reading font files.
#[derive(Clone, Default)]
pub struct FontState {
    editor: Option<LoadedFontFace>,
    tree: Option<LoadedFontFace>,
    ui: Option<LoadedFontFace>,
    fallback: Option<LoadedFontFace>,
}

impl FontState {
    fn find_loaded_face(&self, path: &Path, index: u32) -> Option<LoadedFontFace> {
        [&self.editor, &self.tree, &self.ui, &self.fallback]
            .into_iter()
            .flatten()
            .find(|face| face.path == path && face.index == index)
            .cloned()
    }

    pub fn set_slot_face(&mut self, slot: FontSlot, face: Option<LoadedFontFace>) {
        match slot {
            FontSlot::Editor => self.editor = face,
            FontSlot::Tree => self.tree = face,
            FontSlot::Ui => self.ui = face,
        }
    }

    pub fn set_fallback(&mut self, fallback: Option<LoadedFontFace>) {
        self.fallback = fallback;
    }

    /// Resolves, reads, and validates `family` for `slot` without publishing to
    /// `egui` yet; on failure, the slot retains its previous face.
    pub fn load_slot(
        &mut self,
        slot: FontSlot,
        family: Option<&str>,
        known_fonts: Option<&[SystemFont]>,
    ) -> Result<(), String> {
        let loaded = match family {
            None => None,
            Some(name) => {
                let entry = resolve_font_entry(name, known_fonts)?;
                if let Some(existing) = self.find_loaded_face(&entry.path, entry.index) {
                    Some(existing)
                } else {
                    Some(read_and_validate_face(&entry.path, entry.index)?)
                }
            }
        };
        self.set_slot_face(slot, loaded);
        Ok(())
    }

    /// Loads `family` into `slot` and installs the updated font definitions into `ctx`.
    pub fn set_slot(
        &mut self,
        ctx: &egui::Context,
        slot: FontSlot,
        family: Option<&str>,
        known_fonts: Option<&[SystemFont]>,
    ) -> Result<(), String> {
        self.load_slot(slot, family, known_fonts)?;
        self.install(ctx);
        Ok(())
    }

    /// Installs the configured editor (`Monospace`), UI (`Proportional`), and
    /// dedicated tree font families into `ctx`, sharing a single `FontData` key
    /// across slots or fallback whenever `(path, index)` matches.
    pub fn install(&self, ctx: &egui::Context) {
        ctx.set_fonts(self.build_definitions());
    }

    fn build_definitions(&self) -> FontDefinitions {
        let mut defs = FontDefinitions::default();
        let mut inserted: HashMap<(PathBuf, u32), String> = HashMap::new();
        let mut register = |preferred_key: &str, face: &LoadedFontFace| -> String {
            let id = (face.path.clone(), face.index);
            if let Some(existing_key) = inserted.get(&id) {
                return existing_key.clone();
            }
            let key = preferred_key.to_owned();
            defs.font_data.insert(key.clone(), Arc::clone(&face.data));
            inserted.insert(id, key.clone());
            key
        };

        if let Some(face) = &self.editor {
            let key = register(CUSTOM_MONO_FONT_KEY, face);
            defs.families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, key);
        }
        // Snapshot the bundled proportional fallback chain before applying the UI face
        // so leaving the tree font on default stays independent of UI font customization.
        let mut tree_chain = defs
            .families
            .get(&FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        if let Some(face) = &self.ui {
            let key = register(CUSTOM_UI_FONT_KEY, face);
            defs.families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, key);
        }
        if let Some(face) = &self.tree {
            let key = register(CUSTOM_TREE_FONT_KEY, face);
            tree_chain.insert(0, key);
        }
        if let Some(face) = &self.fallback {
            let key = register(SYSTEM_FALLBACK_FONT_KEY, face);
            for family in [FontFamily::Monospace, FontFamily::Proportional] {
                let chain = defs.families.entry(family).or_default();
                if !chain.contains(&key) {
                    chain.push(key.clone());
                }
            }
            if !tree_chain.contains(&key) {
                tree_chain.push(key);
            }
        }
        defs.families.insert(tree_font_family(), tree_chain);
        defs
    }
}

/// Applies `body_size` as the body text size across both dark and light themes and
/// scales the other text styles with it, preserving the hierarchy between styles.
///
/// The base sizes are contra's own rather than egui's defaults so that the "UI font
/// size" setting always equals the rendered body size, whichever egui version is used.
pub fn apply_ui_font_size(ctx: &egui::Context, body_size: f32) {
    use egui::{FontFamily::Monospace, FontFamily::Proportional, TextStyle};
    let scale = body_size / DEFAULT_UI_FONT_SIZE;
    let styles: std::collections::BTreeMap<TextStyle, FontId> = [
        (TextStyle::Small, 9.0, Proportional),
        (TextStyle::Body, DEFAULT_UI_FONT_SIZE, Proportional),
        (TextStyle::Button, DEFAULT_UI_FONT_SIZE, Proportional),
        (TextStyle::Heading, 18.0, Proportional),
        (TextStyle::Monospace, 12.0, Monospace),
    ]
    .into_iter()
    .map(|(style, size, family)| (style, FontId::new((size * scale).max(6.0), family)))
    .collect();
    ctx.all_styles_mut(|style| {
        style.text_styles = styles.clone();
    });
}

pub struct TreeFontMetrics {
    pub primary: FontId,
    pub secondary: FontId,
    pub mono: FontId,
    pub mono_small: FontId,
    pub row_height: f32,
}

fn tree_font_family() -> FontFamily {
    FontFamily::Name(Arc::from(TREE_FONT_FAMILY))
}

pub fn tree_font_metrics(ui: &Ui, size: f32) -> TreeFontMetrics {
    let small_size = (size * 0.85).max(MIN_FONT_SIZE);
    let primary = FontId::new(size, tree_font_family());
    let secondary = FontId::new(small_size, tree_font_family());
    let mono = FontId::monospace(size);
    let mono_small = FontId::monospace(small_size);
    let line_h = ui.fonts_mut(|f| f.row_height(&primary).max(f.row_height(&mono)));
    let row_height = (line_h + 6.0).ceil().max(18.0);
    TreeFontMetrics {
        primary,
        secondary,
        mono,
        mono_small,
        row_height,
    }
}

pub fn tree_arrow_width(ui: &Ui, font: &FontId) -> f32 {
    ui.fonts_mut(|f| f.glyph_width(font, '>').max(f.glyph_width(font, 'v')))
        .max(10.0)
        + 6.0
}

/// Enumerates installed scalable, non-color monospace and general fonts in a
/// single `fc-list` call on a background thread so opening Settings stays responsive.
pub fn spawn_font_scan(ctx: egui::Context) -> Receiver<Result<FontCatalog, String>> {
    let (tx, rx) = mpsc::channel();
    let spawn_res = thread::Builder::new()
        .name("contra-font-scan".into())
        .spawn(move || {
            let result = query_fc_list_catalog(":scalable=true:color=false");
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    if let Err(err) = spawn_res {
        let (err_tx, err_rx) = mpsc::channel();
        let _ = err_tx.send(Err(format!("Failed to start font scan thread: {err}")));
        return err_rx;
    }
    rx
}

/// Resolves configured startup custom slot fonts and probes a system CJK/Unicode
/// fallback font asynchronously so window startup never blocks on `fc-list` or
/// font file reads. Custom slot fonts are emitted first so UI text can appear
/// without waiting for the CJK fallback probe.
pub fn spawn_startup_font_load(
    notifier: crate::RepaintNotifier,
    families: [Option<String>; 3],
) -> Option<Receiver<StartupFontEvent>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("contra-font-init".into())
        .spawn(move || {
            let mut face_cache: HashMap<(PathBuf, u32), LoadedFontFace> = HashMap::new();
            if families.iter().any(Option::is_some) {
                let resolved_cache = resolve_distinct_families(&families);
                let mut slots: [Option<(String, Result<LoadedFontFace, String>)>; 3] =
                    [None, None, None];
                for (slot_idx, family_opt) in families.into_iter().enumerate() {
                    let Some(family) = family_opt else {
                        continue;
                    };
                    let key = family.to_lowercase();
                    let entry_res = resolved_cache
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(|| resolve_single_font(&family));
                    let face_res = entry_res.and_then(|entry| {
                        load_or_reuse_face(&entry.path, entry.index, &mut face_cache)
                    });
                    slots[slot_idx] = Some((family, face_res));
                }
                let _ = tx.send(StartupFontEvent::Slots(slots));
                notifier.request_repaint();
            }
            let fallback = probe_system_fallback_font(&mut face_cache);
            let _ = tx.send(StartupFontEvent::Fallback(fallback));
            notifier.request_repaint();
        })
        .ok()
        .map(|_| rx)
}

fn resolve_distinct_families(
    families: &[Option<String>; 3],
) -> HashMap<String, Result<SystemFont, String>> {
    let mut distinct: Vec<(String, &str)> = Vec::new();
    for family in families.iter().flatten() {
        let key = family.to_lowercase();
        if !distinct.iter().any(|(existing, _)| *existing == key) {
            distinct.push((key, family.as_str()));
        }
    }
    if distinct.len() <= 1 {
        return distinct
            .into_iter()
            .map(|(key, family)| (key, resolve_single_font(family)))
            .collect();
    }
    thread::scope(|s| {
        enum ResolveTask<'scope> {
            Spawned(thread::ScopedJoinHandle<'scope, Result<SystemFont, String>>),
            Inline(Result<SystemFont, String>),
        }
        let tasks: Vec<_> = distinct
            .into_iter()
            .map(|(key, family)| {
                let task = match thread::Builder::new()
                    .name("contra-font-resolve".into())
                    .spawn_scoped(s, move || resolve_single_font(family))
                {
                    Ok(handle) => ResolveTask::Spawned(handle),
                    Err(_) => ResolveTask::Inline(resolve_single_font(family)),
                };
                (key, task)
            })
            .collect();
        tasks
            .into_iter()
            .map(|(key, task)| {
                let res = match task {
                    ResolveTask::Spawned(handle) => handle
                        .join()
                        .unwrap_or_else(|_| Err("Font resolution thread panicked.".into())),
                    ResolveTask::Inline(res) => res,
                };
                (key, res)
            })
            .collect()
    })
}

fn load_or_reuse_face(
    path: &Path,
    index: u32,
    cache: &mut HashMap<(PathBuf, u32), LoadedFontFace>,
) -> Result<LoadedFontFace, String> {
    let id = (path.to_path_buf(), index);
    if let Some(existing) = cache.get(&id) {
        return Ok(existing.clone());
    }
    let face = read_and_validate_face(path, index)?;
    cache.insert(id, face.clone());
    Ok(face)
}

fn resolve_font_entry(
    name: &str,
    known_fonts: Option<&[SystemFont]>,
) -> Result<SystemFont, String> {
    let needle = name.to_lowercase();
    known_fonts
        .and_then(|list| list.iter().find(|f| f.family.to_lowercase() == needle).cloned())
        .map(Ok)
        .unwrap_or_else(|| resolve_single_font(name))
}

fn read_and_validate_face(path: &Path, index: u32) -> Result<LoadedFontFace, String> {
    let bytes = fs::read(path)
        .map_err(|err| format!("Failed to read font '{}': {err}", path.display()))?;
    validate_font_bytes(&bytes, index, path)?;
    let mut data = FontData::from_owned(bytes);
    data.index = index;
    Ok(LoadedFontFace {
        path: path.to_path_buf(),
        index,
        data: Arc::new(data),
    })
}

fn probe_system_fallback_font(
    cache: &mut HashMap<(PathBuf, u32), LoadedFontFace>,
) -> Option<LoadedFontFace> {
    const PROBES: &[&str] = &[
        "sans-serif:charset=4e2d:scalable=true:color=false",
        ":lang=ja:scalable=true:color=false",
        ":lang=zh-cn:scalable=true:color=false",
        ":lang=ko:scalable=true:color=false",
    ];
    let mut tried = Vec::new();
    for pattern in PROBES {
        let Some((path, index)) = query_fc_match(pattern) else {
            continue;
        };
        if !is_supported_font_path(&path) {
            continue;
        }
        let id = (path.clone(), index);
        if tried.contains(&id) {
            continue;
        }
        tried.push(id.clone());
        let Ok(face) = load_or_reuse_face(&path, index, cache) else {
            continue;
        };
        if font_data_has_cjk_glyphs(&face.data) {
            return Some(face);
        }
    }
    None
}

fn query_fc_match(pattern: &str) -> Option<(PathBuf, u32)> {
    let mut cmd = Command::new("fc-match");
    crate::clear_inherited_gl_fallback(&mut cmd);
    let output = cmd.args(["-f", FC_MATCH_FORMAT, "--", pattern]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_fc_match_output(&output.stdout)
}

fn parse_fc_match_output(stdout: &[u8]) -> Option<(PathBuf, u32)> {
    let record = stdout
        .split(|&b| b == FC_RECORD_SEP)
        .find(|r| !r.is_empty())?;
    let mut fields = record.splitn(2, |&b| b == FC_FIELD_SEP);
    let idx_b = fields.next()?;
    let file_b = fields.next()?;
    let raw_index: u32 = std::str::from_utf8(idx_b).ok()?.trim().parse().ok()?;
    let path = path_from_bytes(file_b);
    if path.as_os_str().is_empty() {
        return None;
    }
    Some((path, raw_index & 0xffff))
}

fn font_data_has_cjk_glyphs(data: &FontData) -> bool {
    let Ok(font) = FontRef::try_from_slice_and_index(data.font.as_ref(), data.index) else {
        return false;
    };
    ['中', 'あ', '한']
        .into_iter()
        .any(|ch| font.glyph_id(ch).0 != 0)
}

fn validate_font_bytes(bytes: &[u8], index: u32, path: &Path) -> Result<(), String> {
    let font = FontRef::try_from_slice_and_index(bytes, index).map_err(|_| {
        format!(
            "Font '{}' (face {index}) could not be parsed; keeping current font.",
            path.display()
        )
    })?;
    if font.units_per_em().is_none() {
        return Err(format!(
            "Font '{}' (face {index}) reports invalid units-per-em metadata; keeping current font.",
            path.display()
        ));
    }
    Ok(())
}

fn resolve_single_font(family: &str) -> Result<SystemFont, String> {
    // Use fc-list (hard filter) rather than fc-match (soft fallback) so bitmap,
    // color emoji, and unsupported Type1 faces cannot shadow a valid outline face.
    let pattern = format!("{}:scalable=true:color=false", escape_fc_pattern(family));
    let needle = family.to_lowercase();
    let catalog = query_fc_list_catalog(&pattern)?;
    catalog
        .all
        .into_iter()
        .find(|entry| entry.family.to_lowercase() == needle)
        .ok_or_else(|| {
            format!(
                "Font '{family}' is unavailable as a scalable TrueType/OpenType font; keeping current font."
            )
        })
}

fn query_fc_list_catalog(pattern: &str) -> Result<FontCatalog, String> {
    let mut cmd = Command::new("fc-list");
    crate::clear_inherited_gl_fallback(&mut cmd);
    let output = cmd
        .args(["-f", FC_LIST_FORMAT, "--", pattern])
        .output()
        .map_err(|err| format!("Failed to run fc-list to discover fonts: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("fc-list failed: {}", stderr.trim()));
    }
    Ok(parse_fc_list_catalog(&output.stdout))
}

fn parse_fc_list_catalog(stdout: &[u8]) -> FontCatalog {
    let mut best_all: BTreeMap<String, (u16, SystemFont)> = BTreeMap::new();
    let mut best_mono: BTreeMap<String, (u16, SystemFont)> = BTreeMap::new();
    for record in stdout.split(|&b| b == FC_RECORD_SEP) {
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(5, |&b| b == FC_FIELD_SEP);
        let (Some(idx_b), Some(fam_b), Some(style_b), Some(spacing_b), Some(file_b)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        let Ok(raw_index) = std::str::from_utf8(idx_b)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .ok_or(())
        else {
            continue;
        };
        // FreeType stores variable-font named-instance indices in the upper 16 bits,
        // while ttf-parser expects only the collection face index in the lower 16 bits.
        let index = raw_index & 0xffff;
        let spacing = std::str::from_utf8(spacing_b)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let is_mono = spacing >= FC_SPACING_MONO;
        let families = String::from_utf8_lossy(fam_b);
        let styles = String::from_utf8_lossy(style_b);
        let path = path_from_bytes(file_b);
        if path.as_os_str().is_empty() || !is_supported_font_path(&path) {
            continue;
        }
        let rank = face_rank(&styles, &path, raw_index);
        for raw_family in families.split(',') {
            let family = raw_family.trim();
            if family.is_empty() {
                continue;
            }
            let key = family.to_lowercase();
            let font = SystemFont {
                family: family.to_owned(),
                path: path.clone(),
                index,
            };
            if best_all.get(&key).is_none_or(|(prev, _)| rank < *prev) {
                best_all.insert(key.clone(), (rank, font.clone()));
            }
            if is_mono && best_mono.get(&key).is_none_or(|(prev, _)| rank < *prev) {
                best_mono.insert(key, (rank, font));
            }
        }
    }
    FontCatalog {
        monospace: best_mono.into_values().map(|(_, font)| font).collect(),
        all: best_all.into_values().map(|(_, font)| font).collect(),
    }
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

fn is_supported_font_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "ttf" | "otf" | "ttc" | "otc"
        )
    })
}

/// Lower ranks prefer upright regular base faces (checking every localized style
/// alias and filename cues for variable fonts whose `%{style}` is empty) and
/// single-face TTF/OTF files over collections and named variable instances.
fn face_rank(styles: &str, path: &Path, raw_index: u32) -> u16 {
    let stem_lower = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let style_score = styles
        .split(',')
        .map(|raw| single_style_score(raw.trim(), &stem_lower))
        .min()
        .unwrap_or(6);
    let var_instance_penalty = if (raw_index >> 16) != 0 { 16 } else { 0 };
    let ext_penalty = u16::from(
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ttc" | "otc")),
    );
    var_instance_penalty + u16::from(style_score) * 2 + ext_penalty
}

fn single_style_score(style: &str, stem_lower: &str) -> u8 {
    let stem_italic = stem_lower.contains("italic") || stem_lower.contains("oblique");
    if style.is_empty() {
        let mut penalty = 6u8;
        if stem_italic {
            penalty += 12;
        }
        if stem_lower.contains("bold")
            || stem_lower.contains("black")
            || stem_lower.contains("heavy")
        {
            penalty += 4;
        }
        if stem_lower.contains("light")
            || stem_lower.contains("thin")
            || stem_lower.contains("condensed")
        {
            penalty += 2;
        }
        return penalty;
    }
    let lower = style.to_ascii_lowercase();
    let base = match lower.as_str() {
        "regular" => 0,
        "book" | "normal" | "roman" => 1,
        "medium" => 2,
        other => {
            let mut penalty = 4u8;
            if other.contains("italic") || other.contains("oblique") {
                penalty += 12;
            }
            if other.contains("bold") || other.contains("black") || other.contains("heavy") {
                penalty += 4;
            }
            if other.contains("light") || other.contains("thin") || other.contains("condensed") {
                penalty += 2;
            }
            penalty
        }
    };
    if stem_italic && !lower.contains("italic") && !lower.contains("oblique") {
        base + 12
    } else {
        base
    }
}

fn escape_fc_pattern(family: &str) -> String {
    let mut out = String::with_capacity(family.len());
    for ch in family.chars() {
        if matches!(ch, '\\' | ':' | '-' | ',') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_fc_list_handles_variable_indices_localized_styles_spacing_and_collections() {
        let raw = concat!(
            "truncated\x1fonly_two\x1e",
            "0\x1fDejaVu Sans Mono\x1fBold\x1f100\x1f/fonts/DejaVuSansMono-Bold.ttf\x1e",
            "0\x1fDejaVu Sans Mono\x1fStandard,Regular\x1f100\x1f/fonts/DejaVu\tSansMono.ttf\x1e",
            "0\x1fCourier 10 Pitch\x1fRegular\x1f100\x1f/fonts/c0419bt_.pfb\x1e",
            "131072\x1fInter Mono\x1fRegular\x1f100\x1f/fonts/InterMono-VF.ttf\x1e",
            "bad\x1fBroken Font\x1fRegular\x1f100\x1f/fonts/Broken.ttc\x1e",
            "2\x1fNoto Sans Mono CJK\x1fRegular\x1f100\x1f/fonts/NotoCJK.otc\x1e",
            "0\x1fUbuntu Sans Mono\x1f\x1f100\x1f/fonts/UbuntuSansMono-Italic[wght].ttf\x1e",
            "0\x1fUbuntu Sans Mono\x1f\x1f100\x1f/fonts/UbuntuSansMono[wght].ttf\x1e",
            "65536\x1fUbuntu Sans Mono\x1fRegular\x1f100\x1f/fonts/UbuntuSansMono[wght].ttf\x1e",
            "0\x1fProportional Sans\x1fRegular\x1f\x1f/fonts/Proportional.ttf\x1e",
        );
        let catalog = parse_fc_list_catalog(raw.as_bytes());
        assert_eq!(catalog.all.len(), 5);
        assert_eq!(catalog.monospace.len(), 4);
        assert_eq!(catalog.monospace[0].family, "DejaVu Sans Mono");
        assert_eq!(
            catalog.monospace[0].path,
            PathBuf::from("/fonts/DejaVu\tSansMono.ttf")
        );
        assert_eq!(catalog.monospace[1].family, "Inter Mono");
        assert_eq!(catalog.monospace[1].index, 0);
        assert_eq!(catalog.monospace[2].family, "Noto Sans Mono CJK");
        assert_eq!(catalog.monospace[2].index, 2);
        // Upright base variable font must beat empty-style Italic file and named instances.
        assert_eq!(catalog.monospace[3].family, "Ubuntu Sans Mono");
        assert_eq!(
            catalog.monospace[3].path,
            PathBuf::from("/fonts/UbuntuSansMono[wght].ttf")
        );
        assert_eq!(catalog.monospace[3].index, 0);
        assert!(catalog.all.iter().any(|f| f.family == "Proportional Sans"));
        assert!(!catalog.monospace.iter().any(|f| f.family == "Proportional Sans"));
    }

    #[test]
    fn validate_font_bytes_rejects_corrupt_data() {
        assert!(validate_font_bytes(b"not a real font", 0, Path::new("bad.ttf")).is_err());
    }

    #[test]
    fn escape_fc_pattern_escapes_delimiters() {
        assert_eq!(escape_fc_pattern(r"Foo-Bar:Baz,Qux\"), r"Foo\-Bar\:Baz\,Qux\\");
    }

    #[test]
    fn default_font_state_registers_tree_family_independent_of_ui_override() {
        let ui_face = LoadedFontFace {
            path: PathBuf::from("/fonts/ui.ttf"),
            index: 0,
            data: Arc::new(FontData::from_owned(Vec::new())),
        };
        let state = FontState {
            ui: Some(ui_face),
            ..FontState::default()
        };
        let defs = state.build_definitions();
        let ui_chain = &defs.families[&FontFamily::Proportional];
        let tree_chain = &defs.families[&tree_font_family()];
        assert_eq!(ui_chain[0], CUSTOM_UI_FONT_KEY);
        assert_eq!(tree_chain.as_slice(), &ui_chain[1..]);
    }

    #[test]
    fn build_definitions_deduplicates_shared_font_buffers_and_appends_fallback() {
        let shared = LoadedFontFace {
            path: PathBuf::from("/fonts/NotoSansCJK.ttc"),
            index: 1,
            data: Arc::new(FontData::from_owned(vec![1, 2, 3])),
        };
        let fallback = LoadedFontFace {
            path: PathBuf::from("/fonts/FallbackCJK.ttf"),
            index: 0,
            data: Arc::new(FontData::from_owned(vec![4, 5, 6])),
        };
        let state = FontState {
            editor: Some(shared.clone()),
            tree: Some(shared.clone()),
            ui: Some(shared),
            fallback: Some(fallback),
        };
        let defs = state.build_definitions();
        // All three slots point to the same (path, index) -> only one custom key in font_data.
        assert!(defs.font_data.contains_key(CUSTOM_MONO_FONT_KEY));
        assert!(!defs.font_data.contains_key(CUSTOM_UI_FONT_KEY));
        assert!(!defs.font_data.contains_key(CUSTOM_TREE_FONT_KEY));
        assert!(defs.font_data.contains_key(SYSTEM_FALLBACK_FONT_KEY));

        for fam in [
            FontFamily::Monospace,
            FontFamily::Proportional,
            tree_font_family(),
        ] {
            let chain = &defs.families[&fam];
            assert_eq!(chain.first().map(String::as_str), Some(CUSTOM_MONO_FONT_KEY));
            assert_eq!(chain.last().map(String::as_str), Some(SYSTEM_FALLBACK_FONT_KEY));
        }
    }

    #[test]
    fn apply_ui_font_size_updates_both_dark_and_light_styles() {
        let ctx = egui::Context::default();
        apply_ui_font_size(&ctx, DEFAULT_UI_FONT_SIZE * 2.0);
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let style = ctx.style_of(theme);
            assert_eq!(style.text_styles[&egui::TextStyle::Body].size, 25.0);
            assert_eq!(style.text_styles[&egui::TextStyle::Heading].size, 36.0);
        }
    }

    #[test]
    fn font_catalog_state_does_not_respawn_after_scan_failure() {
        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        let mut state = FontCatalogState {
            catalog: None,
            scan_rx: Some(rx),
            scan_error: None,
        };
        assert!(state.is_scanning());

        tx.send(Err("fc-list not found".into())).unwrap();
        state.poll();
        assert!(!state.is_scanning());
        assert_eq!(state.scan_error(), Some("fc-list not found"));
        assert!(state.fonts_for(FontSlot::Editor).is_none());

        // Subsequent per-frame calls must not re-spawn background scans once an error is recorded.
        state.ensure_scan_started(&ctx);
        assert!(!state.is_scanning());
        assert_eq!(state.scan_error(), Some("fc-list not found"));
    }

    #[test]
    fn parse_fc_match_output_extracts_path_and_masks_named_instance_index() {
        assert_eq!(
            parse_fc_match_output(b"2\x1f/usr/share/fonts/NotoCJK.ttc\x1e"),
            Some((PathBuf::from("/usr/share/fonts/NotoCJK.ttc"), 2))
        );
        // Named variable-font instance bits in the upper 16 bits are masked off.
        assert_eq!(
            parse_fc_match_output(b"131073\x1f/usr/share/fonts/VarCJK.ttc\x1e"),
            Some((PathBuf::from("/usr/share/fonts/VarCJK.ttc"), 1))
        );
        assert_eq!(parse_fc_match_output(b"0\x1f\x1e"), None);
        assert_eq!(parse_fc_match_output(b"0\x1e"), None);
        assert_eq!(parse_fc_match_output(b"bad\x1f/fonts/a.ttf\x1e"), None);
        assert_eq!(parse_fc_match_output(b""), None);
    }

    #[test]
    fn live_fontconfig_format_parses_real_fc_match_and_fc_list() {
        // Probe plain `fc-list` independently so a format/parser regression cannot silently pass.
        let Ok(raw_probe) = Command::new("fc-list")
            .args([":scalable=true:color=false", "file"])
            .output()
        else {
            return;
        };
        if !raw_probe.status.success() {
            return;
        }
        let has_supported_host_font = String::from_utf8_lossy(&raw_probe.stdout)
            .lines()
            .filter_map(|line| line.split(':').next())
            .any(|p| is_supported_font_path(Path::new(p.trim())));
        if !has_supported_host_font {
            return;
        }

        let catalog = query_fc_list_catalog(":scalable=true:color=false")
            .expect("fc-list with FC_LIST_FORMAT must succeed");
        assert!(
            !catalog.all.is_empty(),
            "FC_LIST_FORMAT must parse installed scalable host fonts"
        );
        assert!(
            catalog.all[0].path.is_file(),
            "parsed fc-list font path must point to a real file: {:?}",
            catalog.all[0].path
        );
        let (matched_path, _) = query_fc_match("sans-serif:scalable=true:color=false")
            .expect("fc-match with FC_MATCH_FORMAT must parse a real system font path");
        assert!(
            matched_path.is_file(),
            "parsed fc-match font path must point to a real file: {:?}",
            matched_path
        );
    }
}
