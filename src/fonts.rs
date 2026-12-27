#[cfg(any(unix, test))]
use std::collections::BTreeMap;
use std::collections::HashMap;
#[cfg(test)]
use std::fs;
use std::fs::File;
#[cfg(unix)]
use std::io::{self, Read};
#[cfg(not(unix))]
use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

use ab_glyph::{Font as _, FontRef};
use eframe::egui::{self, FontData, FontDefinitions, FontFamily, FontId, FontTweak, Ui};

#[cfg(unix)]
use crate::git_vcs::{
    configure_isolated_process_group, finish_stderr, spawn_stderr_collector, LfsCancelToken,
    SUBPROCESS_STDERR_CAP, SUBPROCESS_STDERR_DRAIN_WAIT,
};
use crate::settings::{DEFAULT_UI_FONT_SIZE, MIN_FONT_SIZE};

const CUSTOM_MONO_FONT_KEY: &str = "contra_user_mono";
const CUSTOM_TREE_FONT_KEY: &str = "contra_user_tree";
const CUSTOM_UI_FONT_KEY: &str = "contra_user_ui";
const SYSTEM_FALLBACK_FONT_KEY: &str = "contra_system_fallback";
const TREE_FONT_FAMILY: &str = "contra_tree";
const MARKDOWN_PROP_FONT_FAMILY: &str = "contra_md_prop";
const MARKDOWN_MONO_FONT_FAMILY: &str = "contra_md_mono";
const MARKDOWN_PROP_METRICS_KEY: &str = "contra_md_prop_metrics";
const MARKDOWN_MONO_METRICS_KEY: &str = "contra_md_mono_metrics";
/// Line-height multiplier applied to rendered Markdown views via a zero-glyph
/// metric-spacer font prepended to the Markdown font families.
pub const MARKDOWN_LINE_HEIGHT_SCALE: f32 = 1.2;
const MAX_FONT_FILE_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(unix)]
const MAX_FONTCONFIG_STDOUT_BYTES: u64 = 32 * 1024 * 1024;
#[cfg(unix)]
const FONTCONFIG_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const FONTCONFIG_POLL_INTERVAL: Duration = Duration::from_millis(10);
#[cfg(not(unix))]
const FONTCONFIG_UNAVAILABLE_ERROR: &str =
    "Custom system font discovery requires fontconfig (not available on this platform).";
#[cfg(any(unix, test))]
const FC_FIELD_SEP: u8 = 0x1f;
#[cfg(any(unix, test))]
const FC_RECORD_SEP: u8 = 0x1e;
/// Fontconfig's `FcPatternFormat` does not interpret `\0` as a NUL byte, so use
/// ASCII Unit/Record Separators (`\x1f` / `\x1e`) that pass through verbatim.
#[cfg(unix)]
const FC_LIST_FORMAT: &str = "%{index}\x1f%{family}\x1f%{style}\x1f%{spacing}\x1f%{file}\x1e";
#[cfg(unix)]
const FC_MATCH_FORMAT: &str = "%{index}\x1f%{file}\x1e";
/// Fontconfig `FC_MONO` spacing value (`100`; `FC_CHARCELL` is `110`).
#[cfg(any(unix, test))]
const FC_SPACING_MONO: u32 = 100;

fn next_catalog_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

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
    generation: u64,
}

impl FontCatalogState {
    #[cfg(test)]
    pub(crate) fn from_catalog(catalog: FontCatalog) -> Self {
        Self {
            catalog: Some(catalog),
            scan_rx: None,
            scan_error: None,
            generation: next_catalog_generation(),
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
                self.generation = next_catalog_generation();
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

    /// Monotonically unique identifier for the currently stored catalog snapshot
    /// (`0` before any catalog has been loaded).
    pub fn generation(&self) -> u64 {
        self.generation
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

/// Completion message produced by [`spawn_font_slot_load`].
pub struct FontSlotLoadResult {
    pub slot: FontSlot,
    pub request_id: u64,
    pub family: Option<String>,
    pub result: Result<Option<LoadedFontFace>, String>,
}

/// Holds the currently validated user font faces for the editor, tree views, and
/// UI chrome plus an optional system CJK/Unicode fallback so changing (or failing
/// to load) one slot leaves the others untouched without re-reading font files.
#[derive(Default)]
pub struct FontState {
    editor: Option<LoadedFontFace>,
    tree: Option<LoadedFontFace>,
    ui: Option<LoadedFontFace>,
    fallback: Option<LoadedFontFace>,
}

impl FontState {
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
        register_markdown_line_height_family(
            &mut defs,
            FontFamily::Proportional,
            markdown_proportional_font_family(),
            MARKDOWN_PROP_METRICS_KEY,
        );
        register_markdown_line_height_family(
            &mut defs,
            FontFamily::Monospace,
            markdown_monospace_font_family(),
            MARKDOWN_MONO_METRICS_KEY,
        );
        defs
    }
}

pub fn markdown_proportional_font_family() -> FontFamily {
    FontFamily::Name(Arc::from(MARKDOWN_PROP_FONT_FAMILY))
}

pub fn markdown_monospace_font_family() -> FontFamily {
    FontFamily::Name(Arc::from(MARKDOWN_MONO_FONT_FAMILY))
}

/// Registers a Markdown-specific font family that mirrors `base_family` while
/// prepending a zero-glyph metric-spacer font scaled by [`MARKDOWN_LINE_HEIGHT_SCALE`].
/// `epaint` reads row height from the family's first font and falls through to
/// the real font for every glyph, yielding 1.2x line height at 1.0x glyph size.
fn register_markdown_line_height_family(
    defs: &mut FontDefinitions,
    base_family: FontFamily,
    target_family: FontFamily,
    metrics_key: &str,
) {
    let mut chain = defs.families.get(&base_family).cloned().unwrap_or_default();
    if let Some(primary_data) = chain.first().and_then(|key| defs.font_data.get(key)) {
        if let Some(spacer) = build_scaled_metrics_font(primary_data, MARKDOWN_LINE_HEIGHT_SCALE) {
            defs.font_data
                .insert(metrics_key.to_owned(), Arc::new(spacer));
            chain.insert(0, metrics_key.to_owned());
        }
    }
    defs.families.insert(target_family, chain);
}

fn build_scaled_metrics_font(primary: &FontData, line_height_scale: f32) -> Option<FontData> {
    if !primary.tweak.scale.is_finite()
        || primary.tweak.scale <= 0.0
        || !line_height_scale.is_finite()
        || line_height_scale <= 0.0
    {
        return None;
    }
    let font = FontRef::try_from_slice_and_index(&primary.font, primary.index).ok()?;
    let raw_ascent = font.ascent_unscaled();
    let raw_descent = font.descent_unscaled();
    let raw_line_gap = font.line_gap_unscaled();
    let raw_height = raw_ascent - raw_descent;
    let raw_row_height = raw_height + raw_line_gap;
    if !raw_height.is_finite()
        || raw_height <= 0.0
        || !raw_row_height.is_finite()
        || raw_row_height <= 0.0
    {
        return None;
    }
    let units_per_em = font.units_per_em()?.round().clamp(16.0, 16384.0) as u16;
    // Shift `ascent` down by half the extra leading while keeping
    // `spacer_ascent - spacer_descent == raw_height` so total row height equals
    // `line_height_scale * raw_row_height` and `Glyph::logical_rect()` stays
    // centered in the scaled row (aligning strikethrough and inline-code fills).
    let extra_leading = (line_height_scale - 1.0) * raw_row_height;
    let mut spacer_ascent = raw_ascent + 0.5 * extra_leading;
    let mut spacer_descent = spacer_ascent - raw_height;
    let mut spacer_line_gap = raw_line_gap + extra_leading;
    let mut tweak_scale = primary.tweak.scale;
    let max_abs = spacer_ascent
        .abs()
        .max(spacer_descent.abs())
        .max(spacer_line_gap.abs());
    if max_abs > 16384.0 {
        let shrink = 16384.0 / max_abs;
        spacer_ascent *= shrink;
        spacer_descent *= shrink;
        spacer_line_gap *= shrink;
        // Compensate `tweak.scale` because `epaint` scales metrics by
        // `font_size * tweak.scale / units_per_em`.
        tweak_scale /= shrink;
    }
    let ascent = spacer_ascent.round() as i16;
    let descent = spacer_descent.round() as i16;
    let line_gap = spacer_line_gap.round() as i16;
    if ascent <= descent {
        return None;
    }
    let bytes = build_metric_spacer_ttf(units_per_em, ascent, descent, line_gap);
    // Validate the generated bytes so `epaint` can never panic when parsing them.
    FontRef::try_from_slice(&bytes).ok()?;
    Some(FontData::from_owned(bytes).tweak(FontTweak {
        scale: tweak_scale,
        ..Default::default()
    }))
}

/// Builds a minimal valid TrueType font containing only `.notdef` (no Unicode
/// mappings in `cmap`) with the given vertical metrics in `head` and `hhea`.
fn build_metric_spacer_ttf(units_per_em: u16, ascent: i16, descent: i16, line_gap: i16) -> Vec<u8> {
    // `cmap`: format 4 subtable (24 bytes) with only the 0xFFFF sentinel segment
    // (0 mapped codepoints), preceded by the 12-byte cmap header + encoding record.
    let mut cmap = Vec::with_capacity(36);
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
    cmap.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
    cmap.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
    cmap.extend_from_slice(&12u32.to_be_bytes()); // subtable offset
    cmap.extend_from_slice(&4u16.to_be_bytes()); // format 4
    cmap.extend_from_slice(&24u16.to_be_bytes()); // length
    cmap.extend_from_slice(&0u16.to_be_bytes()); // language
    cmap.extend_from_slice(&2u16.to_be_bytes()); // segCountX2 (1 segment)
    cmap.extend_from_slice(&2u16.to_be_bytes()); // searchRange
    cmap.extend_from_slice(&0u16.to_be_bytes()); // entrySelector
    cmap.extend_from_slice(&0u16.to_be_bytes()); // rangeShift
    cmap.extend_from_slice(&0xFFFFu16.to_be_bytes()); // endCode[0]
    cmap.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
    cmap.extend_from_slice(&0xFFFFu16.to_be_bytes()); // startCode[0]
    cmap.extend_from_slice(&1i16.to_be_bytes()); // idDelta[0]
    cmap.extend_from_slice(&0u16.to_be_bytes()); // idRangeOffset[0]

    // `glyf`: empty glyph data for `.notdef`.
    let glyf = vec![0u8; 4];

    // `head`: 54-byte header table carrying `unitsPerEm` and bounds.
    let mut head = Vec::with_capacity(54);
    head.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // version 1.0
    head.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // fontRevision 1.0
    head.extend_from_slice(&0u32.to_be_bytes()); // checksumAdjustment (patched below)
    head.extend_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magicNumber
    head.extend_from_slice(&0u16.to_be_bytes()); // flags
    head.extend_from_slice(&units_per_em.to_be_bytes());
    head.extend_from_slice(&0u64.to_be_bytes()); // created
    head.extend_from_slice(&0u64.to_be_bytes()); // modified
    head.extend_from_slice(&0i16.to_be_bytes()); // xMin
    head.extend_from_slice(&descent.min(ascent).to_be_bytes()); // yMin
    head.extend_from_slice(&0i16.to_be_bytes()); // xMax
    head.extend_from_slice(&ascent.max(descent).to_be_bytes()); // yMax
    head.extend_from_slice(&0u16.to_be_bytes()); // macStyle
    head.extend_from_slice(&8u16.to_be_bytes()); // lowestRecPPEM
    head.extend_from_slice(&2i16.to_be_bytes()); // fontDirectionHint
    head.extend_from_slice(&0i16.to_be_bytes()); // indexToLocFormat (short)
    head.extend_from_slice(&0i16.to_be_bytes()); // glyphDataFormat

    // `hhea`: 36-byte horizontal header carrying ascender, descender, and lineGap.
    let mut hhea = Vec::with_capacity(36);
    hhea.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // version 1.0
    hhea.extend_from_slice(&ascent.to_be_bytes());
    hhea.extend_from_slice(&descent.to_be_bytes());
    hhea.extend_from_slice(&line_gap.to_be_bytes());
    hhea.extend_from_slice(&0u16.to_be_bytes()); // advanceWidthMax
    hhea.extend_from_slice(&0i16.to_be_bytes()); // minLeftSideBearing
    hhea.extend_from_slice(&0i16.to_be_bytes()); // minRightSideBearing
    hhea.extend_from_slice(&0i16.to_be_bytes()); // xMaxExtent
    hhea.extend_from_slice(&1i16.to_be_bytes()); // caretSlopeRise
    hhea.extend_from_slice(&0i16.to_be_bytes()); // caretSlopeRun
    hhea.extend_from_slice(&0i16.to_be_bytes()); // caretOffset
    hhea.extend_from_slice(&[0u8; 8]); // reserved
    hhea.extend_from_slice(&0i16.to_be_bytes()); // metricDataFormat
    hhea.extend_from_slice(&1u16.to_be_bytes()); // numberOfHMetrics

    // `hmtx`: 1 horizontal metric record for `.notdef`.
    let hmtx = vec![0u8; 4];

    // `loca`: short format with 2 offsets for 1 glyph (both 0 -> empty outline).
    let loca = vec![0u8; 4];

    // `maxp`: TrueType v1.0 (32 bytes) with `numGlyphs = 1`.
    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&1u16.to_be_bytes());

    let tables: [([u8; 4], &[u8]); 7] = [
        (*b"cmap", &cmap),
        (*b"glyf", &glyf),
        (*b"head", &head),
        (*b"hhea", &hhea),
        (*b"hmtx", &hmtx),
        (*b"loca", &loca),
        (*b"maxp", &maxp),
    ];

    let num_tables = tables.len() as u16;
    let search_range = 4u16 * 16; // max power-of-2 <= 7 is 4
    let entry_selector = 2u16; // log2(4)
    let range_shift = num_tables * 16 - search_range;

    let mut out = Vec::with_capacity(320);
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // sfntVersion
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());

    let mut offset = 12usize + tables.len() * 16;
    let mut head_offset = 0usize;
    for (tag, data) in tables {
        if tag == *b"head" {
            head_offset = offset;
        }
        let checksum = ttf_table_checksum(data);
        out.extend_from_slice(&tag);
        out.extend_from_slice(&checksum.to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += (data.len() + 3) & !3;
    }
    for (_, data) in tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    let checksum_adjustment = 0xB1B0_AFBAu32.wrapping_sub(ttf_table_checksum(&out));
    out[head_offset + 8..head_offset + 12].copy_from_slice(&checksum_adjustment.to_be_bytes());
    out
}

fn ttf_table_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    for chunk in data.chunks(4) {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(word));
    }
    sum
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

/// Resolves, reads, and validates `family` for `slot` on a background thread so
/// interactive font selection never blocks the UI thread on fontconfig or disk I/O.
pub fn spawn_font_slot_load(
    slot: FontSlot,
    request_id: u64,
    family: Option<String>,
    known_fonts: Option<Vec<SystemFont>>,
    notifier: crate::RepaintNotifier,
    tx: mpsc::Sender<FontSlotLoadResult>,
) {
    if family.is_none() {
        let _ = tx.send(FontSlotLoadResult {
            slot,
            request_id,
            family: None,
            result: Ok(None),
        });
        notifier.request_repaint();
        return;
    }
    let family_for_err = family.clone();
    let tx_for_err = tx.clone();
    let notifier_for_err = notifier.clone();
    let spawn_res = thread::Builder::new()
        .name("contra-font-slot".into())
        .spawn(move || {
            let result = match family.as_deref() {
                None => Ok(None),
                Some(name) => resolve_font_entry(name, known_fonts.as_deref())
                    .and_then(|entry| read_and_validate_face(&entry.path, entry.index))
                    .map(Some),
            };
            let _ = tx.send(FontSlotLoadResult {
                slot,
                request_id,
                family,
                result,
            });
            notifier.request_repaint();
        });
    if let Err(err) = spawn_res {
        let _ = tx_for_err.send(FontSlotLoadResult {
            slot,
            request_id,
            family: family_for_err,
            result: Err(format!("Failed to start font loader thread: {err}")),
        });
        notifier_for_err.request_repaint();
    }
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
    read_and_validate_face_with_limit(path, index, MAX_FONT_FILE_BYTES)
}

fn read_and_validate_face_with_limit(
    path: &Path,
    index: u32,
    max_bytes: u64,
) -> Result<LoadedFontFace, String> {
    let file = File::open(path)
        .map_err(|err| format!("Failed to read font '{}': {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("Failed to read font '{}': {err}", path.display()))?;
    if meta.len() > max_bytes {
        return Err(format!(
            "Font '{}' is too large ({} bytes; maximum supported is {max_bytes} bytes); keeping current font.",
            path.display(),
            meta.len(),
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Failed to read font '{}': {err}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "Font '{}' exceeds maximum supported size ({max_bytes} bytes); keeping current font.",
            path.display(),
        ));
    }
    validate_font_bytes(&bytes, index, path)?;
    let mut data = FontData::from_owned(bytes);
    data.index = index;
    Ok(LoadedFontFace {
        path: path.to_path_buf(),
        index,
        data: Arc::new(data),
    })
}

#[derive(Debug, PartialEq, Eq)]
enum FcMatchOutcome {
    #[cfg_attr(not(unix), allow(dead_code))]
    Found(PathBuf, u32),
    #[cfg_attr(not(unix), allow(dead_code))]
    NoMatch,
    Abort,
}

fn probe_system_fallback_font(
    cache: &mut HashMap<(PathBuf, u32), LoadedFontFace>,
) -> Option<LoadedFontFace> {
    probe_system_fallback_font_with(cache, query_fc_match)
}

fn probe_system_fallback_font_with(
    cache: &mut HashMap<(PathBuf, u32), LoadedFontFace>,
    mut query: impl FnMut(&str) -> FcMatchOutcome,
) -> Option<LoadedFontFace> {
    const PROBES: &[&str] = &[
        "sans-serif:charset=4e2d:scalable=true:color=false",
        ":lang=ja:scalable=true:color=false",
        ":lang=zh-cn:scalable=true:color=false",
        ":lang=ko:scalable=true:color=false",
    ];
    let mut tried = Vec::new();
    for pattern in PROBES {
        let (path, index) = match query(pattern) {
            FcMatchOutcome::Found(path, index) => (path, index),
            FcMatchOutcome::NoMatch => continue,
            FcMatchOutcome::Abort => return None,
        };
        if !is_supported_font_path(&path) {
            continue;
        }
        let id = (path.clone(), index);
        if tried.contains(&id) {
            continue;
        }
        tried.push(id);
        let Ok(face) = load_or_reuse_face(&path, index, cache) else {
            continue;
        };
        if font_data_has_cjk_glyphs(&face.data) {
            return Some(face);
        }
    }
    None
}

#[cfg(unix)]
#[derive(Debug)]
enum SubprocessError {
    NotFound,
    Spawn(io::Error),
    TimedOut,
    Wait(io::Error),
    Stdout(io::Error),
    OutputTooLarge,
}

/// Runs `cmd` inside an isolated process group, killing and reaping the whole
/// group if `timeout` elapses while the child is still running, and draining
/// stdout and stderr concurrently to prevent pipe-buffer deadlocks. After the
/// direct child exits, stdout drain is still bounded by the remaining timeout
/// (or at least `SUBPROCESS_STDERR_DRAIN_WAIT`).
#[cfg(unix)]
fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<Output, SubprocessError> {
    crate::clear_inherited_gl_fallback(&mut cmd);
    configure_isolated_process_group(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            SubprocessError::NotFound
        } else {
            SubprocessError::Spawn(err)
        }
    })?;

    let cancel = LfsCancelToken::new();
    if !cancel.register_pid(child.id()) {
        cancel.terminate_and_clear(&mut child);
        return Err(SubprocessError::TimedOut);
    }

    let stdout_rx = if let Some(pipe) = child.stdout.take() {
        let (tx, rx) = mpsc::channel();
        let spawn_res = thread::Builder::new()
            .name("contra-fc-stdout".into())
            .spawn(move || {
                let mut buf = Vec::new();
                let res = pipe
                    .take(MAX_FONTCONFIG_STDOUT_BYTES.saturating_add(1))
                    .read_to_end(&mut buf)
                    .map(|_| buf);
                let _ = tx.send(res);
            });
        if spawn_res.is_err() {
            cancel.terminate_and_clear(&mut child);
            return Err(SubprocessError::Spawn(io::Error::other(
                "failed to spawn stdout reader thread",
            )));
        }
        Some(rx)
    } else {
        None
    };
    let stderr_collector = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, SUBPROCESS_STDERR_CAP));

    let started = Instant::now();
    let status = loop {
        match cancel.try_wait_and_clear(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let elapsed = started.elapsed();
                if elapsed >= timeout {
                    cancel.terminate_and_clear(&mut child);
                    return Err(SubprocessError::TimedOut);
                }
                let remaining = timeout.saturating_sub(elapsed);
                thread::sleep(FONTCONFIG_POLL_INTERVAL.min(remaining));
            }
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                return Err(SubprocessError::Wait(err));
            }
        }
    };

    let drain_wait = timeout
        .saturating_sub(started.elapsed())
        .max(SUBPROCESS_STDERR_DRAIN_WAIT);
    let stdout = match stdout_rx {
        Some(rx) => match rx.recv_timeout(drain_wait) {
            Ok(Ok(buf)) => buf,
            Ok(Err(err)) => return Err(SubprocessError::Stdout(err)),
            Err(_) => return Err(SubprocessError::TimedOut),
        },
        None => Vec::new(),
    };
    if stdout.len() as u64 > MAX_FONTCONFIG_STDOUT_BYTES {
        return Err(SubprocessError::OutputTooLarge);
    }
    let stderr = finish_stderr(
        stderr_collector,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(unix)]
fn query_fc_match(pattern: &str) -> FcMatchOutcome {
    let mut cmd = Command::new("fc-match");
    cmd.args(["-f", FC_MATCH_FORMAT, "--", pattern]);
    match run_command_with_timeout(cmd, FONTCONFIG_TIMEOUT) {
        Ok(output) if output.status.success() => match parse_fc_match_output(&output.stdout) {
            Some((path, index)) => FcMatchOutcome::Found(path, index),
            None => FcMatchOutcome::NoMatch,
        },
        Err(SubprocessError::NotFound | SubprocessError::TimedOut) => FcMatchOutcome::Abort,
        Ok(_) | Err(_) => FcMatchOutcome::NoMatch,
    }
}

#[cfg(not(unix))]
fn query_fc_match(_pattern: &str) -> FcMatchOutcome {
    FcMatchOutcome::Abort
}

#[cfg(any(unix, test))]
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

#[cfg(unix)]
fn query_fc_list_catalog(pattern: &str) -> Result<FontCatalog, String> {
    let mut cmd = Command::new("fc-list");
    cmd.args(["-f", FC_LIST_FORMAT, "--", pattern]);
    let output = run_command_with_timeout(cmd, FONTCONFIG_TIMEOUT).map_err(|err| match err {
        SubprocessError::NotFound => {
            "Failed to run fc-list to discover fonts: executable not found".into()
        }
        SubprocessError::Spawn(e) => format!("Failed to run fc-list to discover fonts: {e}"),
        SubprocessError::TimedOut => format!(
            "fc-list timed out after {}s while discovering fonts",
            FONTCONFIG_TIMEOUT.as_secs()
        ),
        SubprocessError::Wait(e) => format!("Failed while waiting for fc-list: {e}"),
        SubprocessError::Stdout(e) => format!("Failed to read fc-list output: {e}"),
        SubprocessError::OutputTooLarge => "fc-list output exceeded size limit".into(),
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("fc-list failed: {}", stderr.trim()));
    }
    Ok(parse_fc_list_catalog(&output.stdout))
}

#[cfg(not(unix))]
fn query_fc_list_catalog(_pattern: &str) -> Result<FontCatalog, String> {
    Err(FONTCONFIG_UNAVAILABLE_ERROR.into())
}

#[cfg(any(unix, test))]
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

#[cfg(all(not(unix), test))]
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
#[cfg(any(unix, test))]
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

#[cfg(any(unix, test))]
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
            generation: 0,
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

    #[cfg(unix)]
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
        let FcMatchOutcome::Found(matched_path, _) =
            query_fc_match("sans-serif:scalable=true:color=false")
        else {
            panic!("fc-match with FC_MATCH_FORMAT must parse a real system font path");
        };
        assert!(
            matched_path.is_file(),
            "parsed fc-match font path must point to a real file: {:?}",
            matched_path
        );
    }

    #[test]
    fn read_and_validate_face_rejects_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.ttf");
        fs::write(&path, vec![0u8; 64]).unwrap();
        let err = match read_and_validate_face_with_limit(&path, 0, 32) {
            Ok(_) => panic!("oversized font file must be rejected"),
            Err(err) => err,
        };
        assert!(err.contains("too large"), "unexpected error: {err}");
    }

    #[test]
    fn probe_system_fallback_font_stops_immediately_on_abort() {
        let mut cache = HashMap::new();
        let mut calls = 0usize;
        let found = probe_system_fallback_font_with(&mut cache, |_| {
            calls += 1;
            FcMatchOutcome::Abort
        });
        assert!(found.is_none());
        assert_eq!(calls, 1);

        let mut no_match_calls = 0usize;
        let none = probe_system_fallback_font_with(&mut cache, |_| {
            no_match_calls += 1;
            FcMatchOutcome::NoMatch
        });
        assert!(none.is_none());
        assert_eq!(no_match_calls, 4);
    }

    #[test]
    fn font_catalog_state_updates_generation_on_load() {
        let (tx, rx) = mpsc::channel();
        let mut state = FontCatalogState {
            scan_rx: Some(rx),
            ..FontCatalogState::default()
        };
        assert_eq!(state.generation(), 0);
        tx.send(Ok(FontCatalog::default())).unwrap();
        state.poll();
        let gen1 = state.generation();
        assert_ne!(gen1, 0);

        let other = FontCatalogState::from_catalog(FontCatalog::default());
        assert_ne!(other.generation(), 0);
        assert_ne!(other.generation(), gen1);
    }

    #[test]
    fn spawn_font_slot_load_delivers_clear_and_error_results() {
        let (tx, rx) = mpsc::channel();
        let notifier = crate::RepaintNotifier::new();

        spawn_font_slot_load(FontSlot::Editor, 7, None, None, notifier.clone(), tx.clone());
        let cleared = rx.recv().unwrap();
        assert!(cleared.slot == FontSlot::Editor);
        assert_eq!(cleared.request_id, 7);
        assert_eq!(cleared.family, None);
        assert!(matches!(cleared.result, Ok(None)));

        let dir = tempfile::tempdir().unwrap();
        let known = vec![SystemFont {
            family: "MissingFont".into(),
            path: dir.path().join("missing.ttf"),
            index: 0,
        }];
        spawn_font_slot_load(
            FontSlot::Ui,
            8,
            Some("MissingFont".into()),
            Some(known),
            notifier,
            tx,
        );
        let failed = rx.recv().unwrap();
        assert!(failed.slot == FontSlot::Ui);
        assert_eq!(failed.request_id, 8);
        assert_eq!(failed.family.as_deref(), Some("MissingFont"));
        assert!(failed.result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn run_command_with_timeout_handles_missing_timeout_and_large_stdout() {
        let missing = run_command_with_timeout(
            Command::new("contra-nonexistent-fontconfig-binary"),
            Duration::from_secs(1),
        );
        assert!(matches!(missing, Err(SubprocessError::NotFound)));

        let mut slow = Command::new("sleep");
        slow.arg("10");
        let started = Instant::now();
        let timed_out = run_command_with_timeout(slow, Duration::from_millis(100));
        assert!(matches!(timed_out, Err(SubprocessError::TimedOut)));
        assert!(started.elapsed() < Duration::from_secs(3));

        let mut large = Command::new("dd");
        large.args(["if=/dev/zero", "bs=1024", "count=256"]);
        let output = run_command_with_timeout(large, Duration::from_secs(5))
            .expect("large stdout should drain without deadlocking");
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 256 * 1024);
    }

    #[test]
    fn markdown_font_families_scale_line_height_by_1_2x_while_preserving_glyph_width() {
        let ctx = egui::Context::default();
        FontState::default().install(&ctx);
        // Run one pass so `ctx.set_fonts` activates the installed definitions.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                for (base_fam, md_fam) in [
                    (FontFamily::Proportional, markdown_proportional_font_family()),
                    (FontFamily::Monospace, markdown_monospace_font_family()),
                ] {
                    let base_id = FontId::new(14.0, base_fam);
                    let md_id = FontId::new(14.0, md_fam);
                    let base_h = fonts.row_height(&base_id);
                    let md_h = fonts.row_height(&md_id);
                    let ratio = md_h / base_h;
                    assert!(
                        (ratio - MARKDOWN_LINE_HEIGHT_SCALE).abs() < 0.08,
                        "expected ~{MARKDOWN_LINE_HEIGHT_SCALE}x row height for {md_id:?}, got base={base_h}, md={md_h} (ratio={ratio})"
                    );
                    // Glyphs must come from the real font at exact 1.0x width.
                    assert_eq!(fonts.glyph_width(&base_id, 'M'), fonts.glyph_width(&md_id, 'M'));
                    assert_eq!(fonts.glyph_width(&base_id, ' '), fonts.glyph_width(&md_id, ' '));

                    // `font_ascent` must match the vertically centered glyph baseline
                    // so `logical_rect` (used by strikethrough and inline-code
                    // backgrounds) aligns with the 1.2x row within pixel rounding.
                    let galley = fonts.layout_no_wrap(
                        "Hello".into(),
                        md_id.clone(),
                        egui::Color32::WHITE,
                    );
                    let row = &galley.rows[0];
                    let g = &row.glyphs[0];
                    let expected_ascent =
                        g.font_impl_ascent + 0.5 * (g.font_height - g.font_impl_height);
                    assert!(
                        (g.font_ascent - expected_ascent).abs() < 0.1,
                        "expected font_ascent ~{expected_ascent} for {md_id:?}, got {}",
                        g.font_ascent
                    );
                    let logical = g.logical_rect();
                    assert!(
                        logical.top().abs() <= 1.0,
                        "expected logical_rect.top() within 1px of 0.0 for {md_id:?}, got {}",
                        logical.top()
                    );
                    assert!(
                        (logical.bottom() - row.height()).abs() <= 1.0,
                        "expected logical_rect.bottom() within 1px of row height {} for {md_id:?}, got {}",
                        row.height(),
                        logical.bottom()
                    );
                }
            });
        });
    }

    #[test]
    fn metric_spacer_ttf_handles_empty_cmap_checksum_and_unusual_metrics() {
        // Basic validity: 0 mapped codepoints (including U+FFFF), valid full-file
        // checksum, and exact cmap format 4 subtable length (24 bytes).
        let bytes = build_metric_spacer_ttf(1000, 800, -200, 100);
        assert_eq!(ttf_table_checksum(&bytes), 0xB1B0_AFBA);
        let font = FontRef::try_from_slice(&bytes).unwrap();
        assert_eq!(font.codepoint_ids().count(), 0);
        assert_eq!(font.glyph_id('A').0, 0);
        assert_eq!(font.glyph_id('\u{FFFF}').0, 0);

        // Negative line_gap and zero descent produce exact scaled row heights.
        let neg_gap_font = FontData::from_owned(build_metric_spacer_ttf(1000, 900, -100, -50))
            .tweak(FontTweak {
                scale: 1.5,
                ..Default::default()
            });
        let scaled = build_scaled_metrics_font(&neg_gap_font, 1.2).unwrap();
        assert_eq!(scaled.tweak.scale, 1.5);
        let parsed = FontRef::try_from_slice(&scaled.font).unwrap();
        let orig_row = 900.0 - (-100.0) + (-50.0);
        let new_row = parsed.ascent_unscaled() - parsed.descent_unscaled() + parsed.line_gap_unscaled();
        assert!((new_row / orig_row - 1.2).abs() < 0.01);

        let zero_descent = FontData::from_owned(build_metric_spacer_ttf(1000, 1000, 0, 0));
        let scaled_zd = build_scaled_metrics_font(&zero_descent, 1.2).unwrap();
        let parsed_zd = FontRef::try_from_slice(&scaled_zd.font).unwrap();
        let zd_row =
            parsed_zd.ascent_unscaled() - parsed_zd.descent_unscaled() + parsed_zd.line_gap_unscaled();
        assert!((zd_row / 1000.0 - 1.2).abs() < 0.01);

        // Invalid tweak scale is rejected cleanly instead of panicking later.
        let bad_scale = FontData::from_owned(bytes).tweak(FontTweak {
            scale: 0.0,
            ..Default::default()
        });
        assert!(build_scaled_metrics_font(&bad_scale, 1.2).is_none());
    }
}
