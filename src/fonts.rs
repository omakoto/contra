use std::collections::BTreeMap;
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
const TREE_FONT_FAMILY: &str = "contra_tree";
const FC_NUL_FORMAT: &str = "%{index}\\0%{family}\\0%{style}\\0%{file}\\0";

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

/// Holds the currently validated user font faces for the editor, tree views, and
/// UI chrome so changing (or failing to load) one slot leaves the others untouched
/// without re-reading their font files from disk.
#[derive(Default)]
pub struct FontState {
    editor: Option<Arc<FontData>>,
    tree: Option<Arc<FontData>>,
    ui: Option<Arc<FontData>>,
}

impl FontState {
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
            Some(name) => Some(load_font_data(name, known_fonts)?),
        };
        match slot {
            FontSlot::Editor => self.editor = loaded,
            FontSlot::Tree => self.tree = loaded,
            FontSlot::Ui => self.ui = loaded,
        }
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
    /// dedicated tree font families into `ctx`, always registering the tree family
    /// with egui's bundled proportional fallback chain.
    pub fn install(&self, ctx: &egui::Context) {
        ctx.set_fonts(self.build_definitions());
    }

    fn build_definitions(&self) -> FontDefinitions {
        let mut defs = FontDefinitions::default();
        if let Some(data) = &self.editor {
            defs.font_data
                .insert(CUSTOM_MONO_FONT_KEY.into(), Arc::clone(data));
            defs.families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, CUSTOM_MONO_FONT_KEY.into());
        }
        // Snapshot the bundled proportional fallback chain before applying the UI face
        // so leaving the tree font on default stays independent of UI font customization.
        let mut tree_chain = defs
            .families
            .get(&FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        if let Some(data) = &self.ui {
            defs.font_data
                .insert(CUSTOM_UI_FONT_KEY.into(), Arc::clone(data));
            defs.families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, CUSTOM_UI_FONT_KEY.into());
        }
        if let Some(data) = &self.tree {
            defs.font_data
                .insert(CUSTOM_TREE_FONT_KEY.into(), Arc::clone(data));
            tree_chain.insert(0, CUSTOM_TREE_FONT_KEY.into());
        }
        defs.families.insert(tree_font_family(), tree_chain);
        defs
    }
}

/// Scales egui's built-in text styles across both dark and light themes relative
/// to egui's default body size while preserving the hierarchy between styles.
pub fn apply_ui_font_size(ctx: &egui::Context, body_size: f32) {
    let scale = body_size / DEFAULT_UI_FONT_SIZE;
    let mut styles = egui::style::default_text_styles();
    for font_id in styles.values_mut() {
        font_id.size = (font_id.size * scale).max(6.0);
    }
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
    let line_h = ui.fonts(|f| f.row_height(&primary).max(f.row_height(&mono)));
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
    ui.fonts(|f| f.glyph_width(font, '>').max(f.glyph_width(font, 'v')))
        .max(10.0)
        + 6.0
}

/// Enumerates installed scalable, non-color monospace and general fonts via `fc-list`
/// on a background thread so opening the Settings dialog stays responsive.
pub fn spawn_font_scan(ctx: egui::Context) -> Receiver<Result<FontCatalog, String>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("contra-font-scan".into())
        .spawn(move || {
            let result = (|| {
                let monospace = query_fc_list(":mono:scalable=true:color=false")?;
                let all = query_fc_list(":scalable=true:color=false")?;
                Ok(FontCatalog { monospace, all })
            })();
            let _ = tx.send(result);
            ctx.request_repaint();
        })
        .expect("failed to spawn font scan thread");
    rx
}

fn load_font_data(name: &str, known_fonts: Option<&[SystemFont]>) -> Result<Arc<FontData>, String> {
    let needle = name.to_lowercase();
    let entry = known_fonts
        .and_then(|list| list.iter().find(|f| f.family.to_lowercase() == needle).cloned())
        .map(Ok)
        .unwrap_or_else(|| resolve_single_font(name))?;
    let bytes = fs::read(&entry.path)
        .map_err(|err| format!("Failed to read font '{}': {err}", entry.path.display()))?;
    validate_font_bytes(&bytes, entry.index, &entry.path)?;
    let mut data = FontData::from_owned(bytes);
    data.index = entry.index;
    Ok(Arc::new(data))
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
    let matches = query_fc_list(&pattern)?;
    matches
        .into_iter()
        .find(|entry| entry.family.to_lowercase() == needle)
        .ok_or_else(|| {
            format!(
                "Font '{family}' is unavailable as a scalable TrueType/OpenType font; keeping current font."
            )
        })
}

fn query_fc_list(pattern: &str) -> Result<Vec<SystemFont>, String> {
    let mut cmd = Command::new("fc-list");
    crate::clear_inherited_gl_fallback(&mut cmd);
    let output = cmd
        .args([pattern, "-f", FC_NUL_FORMAT])
        .output()
        .map_err(|err| format!("Failed to run fc-list to discover fonts: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("fc-list failed: {}", stderr.trim()));
    }
    Ok(parse_fc_list_nul(&output.stdout))
}

fn parse_fc_list_nul(stdout: &[u8]) -> Vec<SystemFont> {
    let mut best: BTreeMap<String, (u8, SystemFont)> = BTreeMap::new();
    let mut fields = stdout.split(|&b| b == 0);
    while let (Some(idx_b), Some(fam_b), Some(style_b), Some(file_b)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    {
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
        let families = String::from_utf8_lossy(fam_b);
        let styles = String::from_utf8_lossy(style_b);
        let path = path_from_bytes(file_b);
        if path.as_os_str().is_empty() || !is_supported_font_path(&path) {
            continue;
        }
        let rank = face_rank(&styles, &path);
        for raw_family in families.split(',') {
            let family = raw_family.trim();
            if family.is_empty() {
                continue;
            }
            let key = family.to_lowercase();
            let replace = best.get(&key).is_none_or(|(prev, _)| rank < *prev);
            if replace {
                best.insert(
                    key,
                    (
                        rank,
                        SystemFont {
                            family: family.to_owned(),
                            path: path.clone(),
                            index,
                        },
                    ),
                );
            }
        }
    }
    best.into_values().map(|(_, font)| font).collect()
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

/// Lower ranks prefer upright regular faces (checking every localized style alias)
/// and single-face TTF/OTF files over collections.
fn face_rank(styles: &str, path: &Path) -> u8 {
    let style_score = styles
        .split(',')
        .map(|raw| single_style_score(raw.trim()))
        .min()
        .unwrap_or(4);
    let ext_penalty = u8::from(
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ttc" | "otc")),
    );
    style_score * 2 + ext_penalty
}

fn single_style_score(style: &str) -> u8 {
    let lower = style.to_ascii_lowercase();
    match lower.as_str() {
        "regular" => 0,
        "book" | "normal" | "roman" => 1,
        "medium" => 2,
        other => {
            let mut penalty = 4u8;
            if other.contains("italic") || other.contains("oblique") {
                penalty += 8;
            }
            if other.contains("bold") || other.contains("black") || other.contains("heavy") {
                penalty += 4;
            }
            if other.contains("light") || other.contains("thin") || other.contains("condensed") {
                penalty += 2;
            }
            penalty
        }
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
    fn parse_fc_list_handles_variable_indices_localized_styles_and_collections() {
        let raw = concat!(
            "0\0DejaVu Sans Mono\0Bold\0/fonts/DejaVuSansMono-Bold.ttf\0",
            "0\0DejaVu Sans Mono\0Standard,Regular\0/fonts/DejaVu\tSansMono.ttf\0",
            "0\0Courier 10 Pitch\0Regular\0/fonts/c0419bt_.pfb\0",
            "131072\0Inter Mono\0Regular\0/fonts/InterMono-VF.ttf\0",
            "bad\0Broken Font\0Regular\0/fonts/Broken.ttc\0",
            "2\0Noto Sans Mono CJK\0Regular\0/fonts/NotoCJK.otc\0",
        );
        let fonts = parse_fc_list_nul(raw.as_bytes());
        assert_eq!(fonts.len(), 3);
        assert_eq!(fonts[0].family, "DejaVu Sans Mono");
        assert_eq!(fonts[0].path, PathBuf::from("/fonts/DejaVu\tSansMono.ttf"));
        assert_eq!(fonts[1].family, "Inter Mono");
        assert_eq!(fonts[1].index, 0);
        assert_eq!(fonts[2].family, "Noto Sans Mono CJK");
        assert_eq!(fonts[2].index, 2);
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
        let state = FontState {
            ui: Some(Arc::new(FontData::from_owned(Vec::new()))),
            ..FontState::default()
        };
        let defs = state.build_definitions();
        let ui_chain = &defs.families[&FontFamily::Proportional];
        let tree_chain = &defs.families[&tree_font_family()];
        assert_eq!(ui_chain[0], CUSTOM_UI_FONT_KEY);
        assert_eq!(tree_chain.as_slice(), &ui_chain[1..]);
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
}
