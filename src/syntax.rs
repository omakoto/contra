use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui::Color32;
use serde::{Deserialize, Serialize};
use syntect::highlighting::{HighlightIterator, HighlightState, Highlighter, ThemeSet};
use syntect::parsing::{ParseState, ScopeStack, SyntaxDefinition, SyntaxReference, SyntaxSet};

use crate::filters::{expand_braces, CompiledGlob};
use crate::text_buf::{floor_char_boundary, TextBuffer};
use crate::theme::{apply_text_gamma, ThemeId};
#[cfg(test)]
use crate::theme::DEFAULT_TEXT_COLOR_GAMMA;

const CHECKPOINT_STRIDE: usize = 256;
const MAX_HIGHLIGHT_LINE_BYTES: usize = 4096;
pub const MAX_FIRST_LINE_DETECT_BYTES: usize = 1024;
const CATCHUP_BUDGET: Duration = Duration::from_millis(6);

pub const PLAIN_TEXT_SYNTAX_NAME: &str = "Plain Text";

pub type SyntaxRow = Vec<(Range<usize>, Color32)>;

/// Metadata for a bundled syntax language shown in the Settings filetypes reference.
pub struct FiletypeEntry {
    pub name: &'static str,
    pub syntax_index: Option<usize>,
    pub file_extensions: &'static [String],
}

/// Metadata for a selectable non-Plain-Text bundled syntax language.
pub struct SyntaxInfo {
    pub index: usize,
    pub name: &'static str,
}

/// Persisted custom rule mapping filename/extension patterns to a syntax language.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiletypeMappingRule {
    pub active: bool,
    pub pattern: String,
    pub syntax: String,
}

#[derive(Clone, Debug)]
enum FiletypePattern {
    /// Glob containing `*`, `?`, or `[` matched against the filename.
    Glob(CompiledGlob),
    /// Leading-dot token (e.g. `.bp`, `.bashrc`): matches exact filename or case-insensitive extension.
    DotToken(String),
    /// Plain token without glob characters (e.g. `Android.bp`, `BUILD`, `bp`): matches exact
    /// filename, or case-insensitive extension when the token contains no dot.
    LiteralOrExt(String),
}

impl FiletypePattern {
    fn parse(token: &str) -> Self {
        if token.contains('*') || token.contains('?') || token.contains('[') {
            Self::Glob(CompiledGlob::parse(token))
        } else if let Some(rest) = token.strip_prefix('.') {
            if rest.is_empty() {
                Self::LiteralOrExt(token.to_owned())
            } else {
                Self::DotToken(token.to_owned())
            }
        } else {
            Self::LiteralOrExt(token.to_owned())
        }
    }

    fn matches(&self, file_name: &str, ext: Option<&str>) -> bool {
        match self {
            Self::Glob(glob) => glob.matches(file_name),
            Self::DotToken(token) => {
                file_name == token
                    || (file_name.len() > token.len()
                        && file_name
                            .get(file_name.len() - token.len()..)
                            .is_some_and(|tail| tail.eq_ignore_ascii_case(token)))
            }
            Self::LiteralOrExt(token) => {
                file_name == token
                    || (!token.contains('.')
                        && ext.is_some_and(|e| e.eq_ignore_ascii_case(token)))
            }
        }
    }
}

#[derive(Debug)]
struct CompiledFiletypeRule {
    patterns: Vec<FiletypePattern>,
    syntax_name: String,
    /// Cached result of `resolve_syntax_name(&syntax_name)` populated on first
    /// matching path so compiling rules avoids loading bundled syntax assets:
    /// `None` means unknown syntax, `Some(None)` selects Plain Text, and
    /// `Some(Some(idx))` selects a bundled syntax index.
    resolved: OnceLock<Option<Option<usize>>>,
}

impl CompiledFiletypeRule {
    fn syntax_index(&self) -> Option<Option<usize>> {
        *self
            .resolved
            .get_or_init(|| resolve_syntax_name(&self.syntax_name))
    }
}

/// Precompiled ordered list of active user filetype-to-syntax mapping rules.
#[derive(Clone, Debug, Default)]
pub struct CompiledFiletypeMappings {
    rules: Arc<[CompiledFiletypeRule]>,
}

impl CompiledFiletypeMappings {
    pub fn compile(rules: &[FiletypeMappingRule]) -> Self {
        let mut compiled = Vec::new();
        for rule in rules.iter().filter(|r| r.active) {
            let syntax_name = rule.syntax.trim();
            if syntax_name.is_empty() {
                continue;
            }
            let mut patterns = Vec::new();
            for token in rule.pattern.split_whitespace() {
                for expanded in expand_braces(token) {
                    if !expanded.is_empty() {
                        patterns.push(FiletypePattern::parse(&expanded));
                    }
                }
            }
            if !patterns.is_empty() {
                compiled.push(CompiledFiletypeRule {
                    patterns,
                    syntax_name: syntax_name.to_owned(),
                    resolved: OnceLock::new(),
                });
            }
        }
        Self {
            rules: Arc::from(compiled),
        }
    }

    /// Resolves `path` against active custom rules in order.
    /// Returns `None` if no rule matched, `Some(None)` if matched as Plain Text,
    /// or `Some(Some(idx))` if matched to a bundled syntax index.
    pub fn resolve(&self, path: &Path) -> Option<Option<usize>> {
        if self.rules.is_empty() {
            return None;
        }
        let file_name = path.file_name()?.to_str()?;
        let ext = path.extension().and_then(|e| e.to_str());
        for rule in self.rules.iter() {
            if rule.patterns.iter().any(|pat| pat.matches(file_name, ext)) {
                if let Some(target) = rule.syntax_index() {
                    return Some(target);
                }
            }
        }
        None
    }
}

/// How a pane or diff tab chooses its active syntax language.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SyntaxSelection {
    /// Detect automatically from custom filetype rules, filename/extension, or first line.
    #[default]
    Auto,
    /// Explicitly disable language parsing (Plain Text).
    PlainText,
    /// Explicitly select a bundled non-Plain-Text syntax by unified index across bundled syntax sets.
    Syntax(usize),
}

struct SyntaxAssets {
    base_set: SyntaxSet,
    extra_set: SyntaxSet,
    theme_set: ThemeSet,
}

impl SyntaxAssets {
    fn all_syntaxes(&self) -> impl Iterator<Item = (usize, &SyntaxReference)> {
        let base_len = self.base_set.syntaxes().len();
        self.base_set.syntaxes().iter().enumerate().chain(
            self.extra_set
                .syntaxes()
                .iter()
                .enumerate()
                .map(move |(i, s)| (base_len + i, s)),
        )
    }

    fn syntax_by_index(&self, idx: usize) -> Option<(&SyntaxSet, &SyntaxReference)> {
        let base_len = self.base_set.syntaxes().len();
        if idx < base_len {
            Some((&self.base_set, &self.base_set.syntaxes()[idx]))
        } else {
            self.extra_set
                .syntaxes()
                .get(idx - base_len)
                .map(|s| (&self.extra_set, s))
        }
    }

    fn find_syntax(&self, mut f: impl FnMut(&SyntaxSet) -> Option<&SyntaxReference>) -> Option<(usize, &SyntaxReference)> {
        if let Some(found) = f(&self.extra_set) {
            let local = self
                .extra_set
                .syntaxes()
                .iter()
                .position(|s| std::ptr::eq(s, found))?;
            return Some((self.base_set.syntaxes().len() + local, found));
        }
        let found = f(&self.base_set)?;
        let local = self
            .base_set
            .syntaxes()
            .iter()
            .position(|s| std::ptr::eq(s, found))?;
        Some((local, found))
    }
}

/// Extra bundled Sublime Text syntaxes embedded directly in the binary.
/// Kept in a separate `SyntaxSet` so `two_face`'s pre-linked set does not
/// need to be rebuilt at startup.
const EXTRA_SYNTAXES: &[(&str, &str)] = &[(
    "Android.bp.sublime-syntax",
    include_str!("../assets/syntaxes/Android.bp.sublime-syntax"),
)];

fn build_extra_syntax_set() -> SyntaxSet {
    let mut builder = syntect::parsing::SyntaxSetBuilder::new();
    for &(label, src) in EXTRA_SYNTAXES {
        let def = SyntaxDefinition::load_from_str(src, true, None)
            .unwrap_or_else(|err| panic!("failed to load bundled syntax {label}: {err}"));
        builder.add(def);
    }
    builder.build()
}

fn assets() -> &'static SyntaxAssets {
    static ASSETS: OnceLock<SyntaxAssets> = OnceLock::new();
    ASSETS.get_or_init(|| SyntaxAssets {
        base_set: two_face::syntax::extra_newlines(),
        extra_set: build_extra_syntax_set(),
        theme_set: ThemeSet::load_defaults(),
    })
}

/// All non-hidden bundled filetypes (including Plain Text), sorted alphabetically by name.
pub fn supported_filetypes() -> &'static [FiletypeEntry] {
    static ENTRIES: OnceLock<Vec<FiletypeEntry>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        let mut list: Vec<FiletypeEntry> = assets()
            .all_syntaxes()
            .filter(|(_, s)| !s.hidden)
            .map(|(index, s)| FiletypeEntry {
                name: s.name.as_str(),
                syntax_index: (!is_plain_text_name(&s.name)).then_some(index),
                file_extensions: s.file_extensions.as_slice(),
            })
            .collect();
        list.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(b.name))
        });
        list
    })
}

/// All non-hidden bundled syntaxes excluding Plain Text, sorted alphabetically by name.
pub fn selectable_syntaxes() -> &'static [SyntaxInfo] {
    static LIST: OnceLock<Vec<SyntaxInfo>> = OnceLock::new();
    LIST.get_or_init(|| {
        supported_filetypes()
            .iter()
            .filter_map(|entry| {
                entry.syntax_index.map(|index| SyntaxInfo {
                    index,
                    name: entry.name,
                })
            })
            .collect()
    })
}

pub fn is_plain_text_name(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(PLAIN_TEXT_SYNTAX_NAME)
}

/// Maps a syntax name to `Some(None)` for Plain Text, `Some(Some(index))` for a
/// bundled syntax, or `None` if unknown/empty.
pub fn resolve_syntax_name(name: &str) -> Option<Option<usize>> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_plain_text_name(trimmed) {
        return Some(None);
    }
    let assets = assets();
    if let Some((idx, _)) = assets
        .all_syntaxes()
        .find(|(_, s)| !s.hidden && s.name == trimmed)
    {
        return Some(Some(idx));
    }
    assets
        .all_syntaxes()
        .find(|(_, s)| !s.hidden && s.name.eq_ignore_ascii_case(trimmed))
        .map(|(idx, _)| Some(idx))
}

pub fn validate_filetype_mapping_syntax(syntax: &str) -> Result<(), String> {
    if resolve_syntax_name(syntax).is_some() {
        Ok(())
    } else if syntax.trim().is_empty() {
        Err("Choose a syntax language".into())
    } else {
        Err(format!("Unknown syntax: {}", syntax.trim()))
    }
}

struct PendingTarget {
    path: Option<PathBuf>,
    first_line: Option<String>,
    mappings: CompiledFiletypeMappings,
}

impl PendingTarget {
    fn new(
        path: Option<&Path>,
        first_line: Option<&str>,
        mappings: &CompiledFiletypeMappings,
    ) -> Self {
        Self {
            path: path.map(Path::to_path_buf),
            first_line: first_line.map(|line| truncate_first_line(line).to_owned()),
            mappings: mappings.clone(),
        }
    }

    fn same_target(&self, other: &Self) -> bool {
        self.path == other.path
            && self.first_line == other.first_line
            && Arc::ptr_eq(&self.mappings.rules, &other.mappings.rules)
    }
}

/// Incrementally checkpointed `syntect` highlighter so opening or jumping deep
/// into large files stays responsive. Auto-detection of the target syntax is
/// deferred until the detected language is actually needed.
pub struct SyntaxCache {
    pending_target: PendingTarget,
    detected_syntax: OnceLock<Option<usize>>,
    selection: SyntaxSelection,
    theme_id: ThemeId,
    checkpoints: Vec<(ParseState, HighlightState)>,
    epoch: u64,
}

impl SyntaxCache {
    pub fn new(
        path: Option<&Path>,
        first_line: Option<&str>,
        mappings: &CompiledFiletypeMappings,
        theme_id: ThemeId,
    ) -> Self {
        Self {
            pending_target: PendingTarget::new(path, first_line, mappings),
            detected_syntax: OnceLock::new(),
            selection: SyntaxSelection::Auto,
            theme_id,
            checkpoints: Vec::new(),
            epoch: 0,
        }
    }

    pub fn set_target(
        &mut self,
        path: Option<&Path>,
        first_line: Option<&str>,
        mappings: &CompiledFiletypeMappings,
    ) {
        let next_target = PendingTarget::new(path, first_line, mappings);
        if self.pending_target.same_target(&next_target) {
            return;
        }
        let was_resolved = self.detected_syntax.get().is_some();
        self.pending_target = next_target;
        self.detected_syntax = OnceLock::new();
        // Reset conservatively when Auto mode had already resolved a target so callers
        // drop stale checkpoints/galleys without forcing syntax assets to load eagerly.
        if self.selection == SyntaxSelection::Auto && was_resolved {
            self.reset();
        }
    }

    pub fn set_selection(&mut self, selection: SyntaxSelection) {
        if self.selection == selection {
            return;
        }
        let prev_active = self.active_syntax_index_if_resolved();
        self.selection = selection;
        let next_active = self.active_syntax_index_if_resolved();
        if prev_active.is_none() || next_active != prev_active {
            self.reset();
        }
    }

    pub fn selection(&self) -> SyntaxSelection {
        self.selection
    }

    pub fn has_resolved_target(&self) -> bool {
        self.detected_syntax.get().is_some()
    }

    pub fn set_theme(&mut self, theme_id: ThemeId) {
        if self.theme_id != theme_id {
            self.theme_id = theme_id;
            self.reset();
        }
    }

    pub fn invalidate_from(&mut self, line: usize) {
        let keep = (line / CHECKPOINT_STRIDE) + 1;
        if self.checkpoints.len() > keep {
            self.checkpoints.truncate(keep);
        }
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn is_caught_up_to(&self, line: usize) -> bool {
        self.active_syntax_index().is_none() || self.checkpoints.len() > line / CHECKPOINT_STRIDE
    }

    pub fn syntax_name(&self) -> &'static str {
        self.syntax_entry()
            .map(|(_, s)| s.name.as_str())
            .unwrap_or(PLAIN_TEXT_SYNTAX_NAME)
    }

    pub fn detected_syntax_name(&self) -> &'static str {
        self.detected_syntax_index()
            .and_then(|idx| assets().syntax_by_index(idx))
            .map(|(_, s)| s.name.as_str())
            .unwrap_or(PLAIN_TEXT_SYNTAX_NAME)
    }

    pub fn active_syntax_index(&self) -> Option<usize> {
        match self.selection {
            SyntaxSelection::Auto => self.detected_syntax_index(),
            SyntaxSelection::PlainText => None,
            SyntaxSelection::Syntax(idx) => Some(idx),
        }
    }

    fn detected_syntax_index(&self) -> Option<usize> {
        *self.detected_syntax.get_or_init(|| {
            detect_syntax_index(
                self.pending_target.path.as_deref(),
                self.pending_target.first_line.as_deref(),
                &self.pending_target.mappings,
            )
        })
    }

    fn active_syntax_index_if_resolved(&self) -> Option<Option<usize>> {
        match self.selection {
            SyntaxSelection::Auto => self.detected_syntax.get().copied(),
            SyntaxSelection::PlainText => Some(None),
            SyntaxSelection::Syntax(idx) => Some(Some(idx)),
        }
    }

    /// Highlights lines in `visible`. When scrolling far beyond the last built
    /// checkpoint, advances only within `CATCHUP_BUDGET` and returns `needs_more = true`.
    #[cfg(test)]
    pub fn highlight_visible(
        &mut self,
        buf: &TextBuffer,
        visible: Range<usize>,
        default_color: Color32,
    ) -> (Vec<SyntaxRow>, bool) {
        self.highlight_visible_with_gamma(buf, visible, default_color, DEFAULT_TEXT_COLOR_GAMMA)
    }

    /// Highlights lines in `visible`, applying `text_color_gamma` to syntax foreground
    /// colors without resetting parser checkpoints. `default_color` is used as-is for
    /// fallback spans and is expected to already reflect the active palette gamma.
    pub fn highlight_visible_with_gamma(
        &mut self,
        buf: &TextBuffer,
        visible: Range<usize>,
        default_color: Color32,
        text_color_gamma: f32,
    ) -> (Vec<SyntaxRow>, bool) {
        self.highlight_visible_with_budget(
            buf,
            visible,
            default_color,
            text_color_gamma,
            CATCHUP_BUDGET,
        )
    }

    fn highlight_visible_with_budget(
        &mut self,
        buf: &TextBuffer,
        visible: Range<usize>,
        default_color: Color32,
        text_color_gamma: f32,
        budget: Duration,
    ) -> (Vec<SyntaxRow>, bool) {
        let count = visible.end.saturating_sub(visible.start);
        if count == 0 {
            return (Vec::new(), false);
        }
        let Some((syntax_set, syntax)) = self.syntax_entry() else {
            return (vec![Vec::new(); count], false);
        };
        let assets = assets();
        let theme = &assets.theme_set.themes[self.theme_id.syntect_theme()];
        let highlighter = Highlighter::new(theme);

        if self.checkpoints.is_empty() {
            self.checkpoints.push((
                ParseState::new(syntax),
                HighlightState::new(&highlighter, ScopeStack::new()),
            ));
        }

        let target_cp = visible.start / CHECKPOINT_STRIDE;
        let mut scratch = String::new();
        let deadline = Instant::now() + budget;

        while self.checkpoints.len() <= target_cp {
            let start_line = (self.checkpoints.len() - 1) * CHECKPOINT_STRIDE;
            let (mut parse_state, mut hl_state) = self.checkpoints.last().unwrap().clone();
            let end_line = (start_line + CHECKPOINT_STRIDE).min(buf.editor_line_count());
            for line_idx in start_line..end_line {
                advance_line(
                    buf,
                    line_idx,
                    &mut scratch,
                    syntax_set,
                    &highlighter,
                    &mut parse_state,
                    &mut hl_state,
                );
            }
            self.checkpoints.push((parse_state, hl_state));
            if Instant::now() >= deadline && self.checkpoints.len() <= target_cp {
                return (plain_spans(buf, visible, default_color), true);
            }
        }

        let base_line = target_cp * CHECKPOINT_STRIDE;
        let (mut parse_state, mut hl_state) = self.checkpoints[target_cp].clone();
        for line_idx in base_line..visible.start {
            advance_line(
                buf,
                line_idx,
                &mut scratch,
                syntax_set,
                &highlighter,
                &mut parse_state,
                &mut hl_state,
            );
        }

        let mut rows = Vec::with_capacity(count);
        for line_idx in visible {
            let raw_len = buf.stripped_line_len_bytes(line_idx);
            if raw_len == 0 {
                // Feed the newline into the parser even on empty lines so line-terminated
                // grammar scopes (e.g. backslash continuations) close before checkpoints.
                if let Ok(ops) = parse_state.parse_line("\n", syntax_set) {
                    for _ in HighlightIterator::new(&mut hl_state, &ops, "\n", &highlighter) {}
                }
                rows.push(Vec::new());
            } else if raw_len > MAX_HIGHLIGHT_LINE_BYTES {
                rows.push(vec![(0..raw_len, default_color)]);
            } else {
                let text = buf.line_text(line_idx);
                scratch.clear();
                scratch.push_str(&text);
                scratch.push('\n');
                if let Ok(ops) = parse_state.parse_line(&scratch, syntax_set) {
                    let mut spans = Vec::new();
                    let mut byte_pos = 0usize;
                    for (style, piece) in
                        HighlightIterator::new(&mut hl_state, &ops, &scratch, &highlighter)
                    {
                        let piece_end = (byte_pos + piece.len()).min(raw_len);
                        if byte_pos < piece_end {
                            let color = apply_text_gamma(
                                Color32::from_rgb(
                                    style.foreground.r,
                                    style.foreground.g,
                                    style.foreground.b,
                                ),
                                text_color_gamma,
                            );
                            spans.push((byte_pos..piece_end, color));
                        }
                        byte_pos += piece.len();
                    }
                    rows.push(spans);
                } else {
                    rows.push(vec![(0..raw_len, default_color)]);
                }
            }
            let next_line = line_idx + 1;
            if next_line % CHECKPOINT_STRIDE == 0
                && next_line / CHECKPOINT_STRIDE == self.checkpoints.len()
            {
                self.checkpoints
                    .push((parse_state.clone(), hl_state.clone()));
            }
        }

        (rows, false)
    }

    fn reset(&mut self) {
        self.checkpoints.clear();
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn syntax_entry(&self) -> Option<(&'static SyntaxSet, &'static SyntaxReference)> {
        let idx = self.active_syntax_index()?;
        assets().syntax_by_index(idx)
    }
}

fn advance_line(
    buf: &TextBuffer,
    line_idx: usize,
    scratch: &mut String,
    syntax_set: &SyntaxSet,
    highlighter: &Highlighter<'_>,
    parse_state: &mut ParseState,
    hl_state: &mut HighlightState,
) {
    if buf.stripped_line_len_bytes(line_idx) > MAX_HIGHLIGHT_LINE_BYTES {
        return;
    }
    let text = buf.line_text(line_idx);
    scratch.clear();
    scratch.push_str(&text);
    scratch.push('\n');
    if let Ok(ops) = parse_state.parse_line(scratch, syntax_set) {
        for _ in HighlightIterator::new(hl_state, &ops, scratch, highlighter) {}
    }
}

fn plain_spans(
    buf: &TextBuffer,
    visible: Range<usize>,
    default_color: Color32,
) -> Vec<SyntaxRow> {
    visible
        .map(|line_idx| {
            let len = buf.stripped_line_len_bytes(line_idx);
            if len == 0 {
                Vec::new()
            } else {
                vec![(0..len, default_color)]
            }
        })
        .collect()
}

fn truncate_first_line(line: &str) -> &str {
    &line[..floor_char_boundary(line, MAX_FIRST_LINE_DETECT_BYTES)]
}

fn detect_syntax_index(
    path: Option<&Path>,
    first_line: Option<&str>,
    mappings: &CompiledFiletypeMappings,
) -> Option<usize> {
    detect_syntax_index_with(path, first_line, mappings, assets)
}

fn detect_syntax_index_with(
    path: Option<&Path>,
    first_line: Option<&str>,
    mappings: &CompiledFiletypeMappings,
    load_assets: impl FnOnce() -> &'static SyntaxAssets,
) -> Option<usize> {
    if path.is_none() && first_line.is_none_or(str::is_empty) {
        return None;
    }
    if let Some(custom) = path.and_then(|p| mappings.resolve(p)) {
        return custom;
    }
    let assets = load_assets();
    let (idx, found) = path
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .and_then(|name| assets.find_syntax(|ss| ss.find_syntax_by_token(name)))
        .or_else(|| {
            path.and_then(|p| p.extension())
                .and_then(|e| e.to_str())
                .and_then(|ext| assets.find_syntax(|ss| ss.find_syntax_by_extension(ext)))
        })
        .or_else(|| {
            first_line
                .map(truncate_first_line)
                .and_then(|line| assets.find_syntax(|ss| ss.find_syntax_by_first_line(line)))
        })?;
    if is_plain_text_name(&found.name) {
        return None;
    }
    Some(idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_theme_maps_to_a_bundled_syntect_theme() {
        let themes = &assets().theme_set.themes;
        for &id in ThemeId::ALL {
            assert!(
                themes.contains_key(id.syntect_theme()),
                "missing bundled syntect theme '{}' for {:?}",
                id.syntect_theme(),
                id
            );
        }
    }

    #[test]
    fn supported_filetypes_are_sorted_and_exclude_hidden_syntaxes() {
        let entries = supported_filetypes();
        assert!(!entries.is_empty());
        assert!(entries.iter().any(|e| e.name == "Rust"));
        assert!(entries.iter().any(|e| e.name == PLAIN_TEXT_SYNTAX_NAME && e.syntax_index.is_none()));
        for pair in entries.windows(2) {
            assert!(
                pair[0].name.to_lowercase() <= pair[1].name.to_lowercase(),
                "entries not sorted: '{}' before '{}'",
                pair[0].name,
                pair[1].name
            );
        }
        let selectable = selectable_syntaxes();
        assert!(!selectable.iter().any(|s| is_plain_text_name(s.name)));
        assert_eq!(selectable.len() + 1, entries.len());
    }

    #[test]
    fn custom_filetype_mappings_support_globs_extensions_exact_names_and_plain_text() {
        let mappings = CompiledFiletypeMappings::compile(&[
            FiletypeMappingRule {
                active: false,
                pattern: "*.bp".into(),
                syntax: "Rust".into(),
            },
            FiletypeMappingRule {
                active: true,
                pattern: "*.{bp,bzl} BUILD".into(),
                syntax: "Python".into(),
            },
            FiletypeMappingRule {
                active: true,
                pattern: ".myconf".into(),
                syntax: "JSON".into(),
            },
            FiletypeMappingRule {
                active: true,
                pattern: "myext".into(),
                syntax: "Rust".into(),
            },
            FiletypeMappingRule {
                active: true,
                pattern: "*.rs".into(),
                syntax: PLAIN_TEXT_SYNTAX_NAME.into(),
            },
        ]);

        let cache_bp = SyntaxCache::new(Some(Path::new("Android.bp")), None, &mappings, ThemeId::Dark);
        assert_eq!(cache_bp.syntax_name(), "Python");

        let cache_bzl = SyntaxCache::new(Some(Path::new("defs.bzl")), None, &mappings, ThemeId::Dark);
        assert_eq!(cache_bzl.syntax_name(), "Python");

        let cache_build = SyntaxCache::new(Some(Path::new("/repo/BUILD")), None, &mappings, ThemeId::Dark);
        assert_eq!(cache_build.syntax_name(), "Python");

        let cache_dot_ext = SyntaxCache::new(Some(Path::new("app.myconf")), None, &mappings, ThemeId::Dark);
        assert_eq!(cache_dot_ext.syntax_name(), "JSON");

        let cache_dot_file = SyntaxCache::new(Some(Path::new(".myconf")), None, &mappings, ThemeId::Dark);
        assert_eq!(cache_dot_file.syntax_name(), "JSON");

        let cache_bare = SyntaxCache::new(Some(Path::new("sample.MYEXT")), None, &mappings, ThemeId::Dark);
        assert_eq!(cache_bare.syntax_name(), "Rust");

        // Custom Plain Text rule overrides built-in Rust detection and shebang fallback.
        let cache_plain = SyntaxCache::new(
            Some(Path::new("main.rs")),
            Some("#!/usr/bin/env python3"),
            &mappings,
            ThemeId::Dark,
        );
        assert_eq!(cache_plain.syntax_name(), PLAIN_TEXT_SYNTAX_NAME);
        assert_eq!(cache_plain.active_syntax_index(), None);
    }

    #[test]
    fn custom_filetype_mappings_handle_compound_dots_precedence_invalid_rules_and_edge_paths() {
        assert!(validate_filetype_mapping_syntax("  rust  ").is_ok());
        assert!(validate_filetype_mapping_syntax("plain text").is_ok());
        assert!(validate_filetype_mapping_syntax("").is_err());
        assert!(validate_filetype_mapping_syntax("NonexistentLang").is_err());

        let mappings = CompiledFiletypeMappings::compile(&[
            // Empty pattern and unknown syntax rules are safely ignored.
            FiletypeMappingRule {
                active: true,
                pattern: "   ".into(),
                syntax: "Rust".into(),
            },
            FiletypeMappingRule {
                active: true,
                pattern: "*.foo".into(),
                syntax: "UnknownLanguage".into(),
            },
            // Compound dot-extension rule matches before single-extension rule below.
            FiletypeMappingRule {
                active: true,
                pattern: ".d.ts".into(),
                syntax: "  javascript  ".into(),
            },
            FiletypeMappingRule {
                active: true,
                pattern: ".ts".into(),
                syntax: "Python".into(),
            },
            // Rule precedence: first matching active rule wins.
            FiletypeMappingRule {
                active: true,
                pattern: "*.custom".into(),
                syntax: "YAML".into(),
            },
            FiletypeMappingRule {
                active: true,
                pattern: "*.custom".into(),
                syntax: "JSON".into(),
            },
        ]);

        assert_eq!(
            SyntaxCache::new(Some(Path::new("types.d.ts")), None, &mappings, ThemeId::Dark)
                .syntax_name(),
            "JavaScript"
        );
        assert_eq!(
            SyntaxCache::new(Some(Path::new("α.D.TS")), None, &mappings, ThemeId::Dark)
                .syntax_name(),
            "JavaScript"
        );
        assert_eq!(
            SyntaxCache::new(Some(Path::new("app.ts")), None, &mappings, ThemeId::Dark)
                .syntax_name(),
            "Python"
        );
        assert_eq!(
            SyntaxCache::new(Some(Path::new("file.custom")), None, &mappings, ThemeId::Dark)
                .syntax_name(),
            "YAML"
        );
        // Unusual paths without filenames return None without panicking.
        for edge in ["", "/", ".", ".."] {
            assert_eq!(mappings.resolve(Path::new(edge)), None);
        }
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let non_utf8 = Path::new(OsStr::from_bytes(b"bad\xff.custom"));
            assert_eq!(mappings.resolve(non_utf8), None);
        }
    }

    #[test]
    fn manual_syntax_selection_overrides_auto_and_survives_target_updates() {
        let empty = CompiledFiletypeMappings::default();
        let mut cache = SyntaxCache::new(Some(Path::new("main.rs")), None, &empty, ThemeId::Dark);
        assert_eq!(cache.syntax_name(), "Rust");
        assert_eq!(cache.detected_syntax_name(), "Rust");

        let py_idx = selectable_syntaxes()
            .iter()
            .find(|s| s.name == "Python")
            .expect("Python syntax should exist")
            .index;
        let epoch_before = cache.epoch();
        cache.set_selection(SyntaxSelection::Syntax(py_idx));
        assert_eq!(cache.syntax_name(), "Python");
        assert_eq!(cache.detected_syntax_name(), "Rust");
        assert_ne!(cache.epoch(), epoch_before);

        // Reloading/rebinding keeps manual selection while updating detected syntax.
        cache.set_target(Some(Path::new("notes.md")), None, &empty);
        assert_eq!(cache.syntax_name(), "Python");
        assert_eq!(cache.detected_syntax_name(), "Markdown");

        // Switching to Plain Text clears active syntax index.
        cache.set_selection(SyntaxSelection::PlainText);
        assert_eq!(cache.syntax_name(), PLAIN_TEXT_SYNTAX_NAME);
        assert_eq!(cache.active_syntax_index(), None);

        // Switching back to Auto restores the detected syntax.
        cache.set_selection(SyntaxSelection::Auto);
        assert_eq!(cache.syntax_name(), "Markdown");
    }

    #[test]
    fn highlight_visible_advances_empty_lines_and_matches_offscreen_checkpoints() {
        let empty = CompiledFiletypeMappings::default();
        // Place a C backslash-continued line comment immediately before an empty line right
        // on a checkpoint boundary so both visible parsing and checkpoint storage are exercised.
        let mut src = String::new();
        for i in 0..(CHECKPOINT_STRIDE - 2) {
            src.push_str(&format!("int v{i} = {i};\n"));
        }
        // Line CHECKPOINT_STRIDE - 2: backslash-continued comment.
        src.push_str("// continued comment \\\n");
        // Line CHECKPOINT_STRIDE - 1: blank line ends the continuation right at the stride boundary.
        src.push('\n');
        // Line CHECKPOINT_STRIDE: ordinary C code that must not inherit comment highlighting.
        src.push_str("int after_blank = 42;\n");

        let buf = TextBuffer::from_str_content(&src);
        let default_color = Color32::from_rgb(1, 2, 3);

        // Path 1: render across the blank line on-screen (populating checkpoint 1 via visible loop).
        let mut visible_cache = SyntaxCache::new(Some(Path::new("test.c")), None, &empty, ThemeId::Dark);
        let (rows_visible, needs_more) = visible_cache.highlight_visible(
            &buf,
            (CHECKPOINT_STRIDE - 3)..(CHECKPOINT_STRIDE + 1),
            default_color,
        );
        assert!(!needs_more);
        assert_eq!(rows_visible.len(), 4);
        assert!(rows_visible[2].is_empty(), "empty line should emit no spans");

        // Re-highlight from the newly stored checkpoint 1 to verify it was not poisoned.
        let (rows_from_cp, needs_more_cp) = visible_cache.highlight_visible(
            &buf,
            CHECKPOINT_STRIDE..(CHECKPOINT_STRIDE + 1),
            default_color,
        );
        assert!(!needs_more_cp);

        // Path 2: jump straight to CHECKPOINT_STRIDE so checkpoint 1 is built via advance_line.
        let mut offscreen_cache =
            SyntaxCache::new(Some(Path::new("test.c")), None, &empty, ThemeId::Dark);
        let (rows_offscreen, needs_more_off) = offscreen_cache.highlight_visible(
            &buf,
            CHECKPOINT_STRIDE..(CHECKPOINT_STRIDE + 1),
            default_color,
        );
        assert!(!needs_more_off);

        // Both paths must agree and must highlight `int` differently from the comment line.
        assert_eq!(rows_visible[3], rows_offscreen[0]);
        assert_eq!(rows_from_cp[0], rows_offscreen[0]);
        assert!(
            rows_visible[3].len() > 1,
            "code line after blank line should be tokenized as C code, got {:?}",
            rows_visible[3]
        );
        assert_ne!(
            rows_visible[3][0].1, rows_visible[1][0].1,
            "`int` keyword color should differ from `// comment` color"
        );
    }

    #[test]
    fn highlight_visible_catchup_advances_incrementally_without_invalidating_epoch() {
        let empty = CompiledFiletypeMappings::default();
        let line_count = CHECKPOINT_STRIDE * 3 + 10;
        let mut src = String::new();
        for i in 0..line_count {
            src.push_str(&format!("let x{i} = {i};\n"));
        }
        let buf = TextBuffer::from_str_content(&src);
        let default_color = Color32::from_rgb(1, 2, 3);
        let mut cache = SyntaxCache::new(Some(Path::new("main.rs")), None, &empty, ThemeId::Dark);

        // Zero budget forces partial catch-up to return needs_more = true after advancing 1 checkpoint.
        let epoch0 = cache.epoch();
        let target_range = (CHECKPOINT_STRIDE * 3)..(CHECKPOINT_STRIDE * 3 + 5);
        let (plain_rows, needs_more) = cache.highlight_visible_with_budget(
            &buf,
            target_range.clone(),
            default_color,
            DEFAULT_TEXT_COLOR_GAMMA,
            Duration::ZERO,
        );
        assert!(needs_more);
        assert!(!cache.is_caught_up_to(target_range.start));
        assert!(cache.is_caught_up_to(CHECKPOINT_STRIDE));
        // Monotonic checkpoint growth does not invalidate already-highlighted rows.
        assert_eq!(cache.epoch(), epoch0);
        assert!(plain_rows
            .iter()
            .all(|r| r.len() == 1 && r[0].1 == default_color));

        // Completing catch-up with a generous budget produces real syntax highlights.
        let (real_rows, needs_more_done) = cache.highlight_visible_with_budget(
            &buf,
            target_range.clone(),
            default_color,
            DEFAULT_TEXT_COLOR_GAMMA,
            Duration::from_secs(5),
        );
        assert!(!needs_more_done);
        assert!(cache.is_caught_up_to(target_range.start));
        assert_eq!(cache.epoch(), epoch0);
        assert!(real_rows.iter().all(|r| r.len() > 1));
    }

    #[test]
    fn invalidate_from_truncates_affected_checkpoints_and_rehighlights() {
        let empty = CompiledFiletypeMappings::default();
        let mut src = String::new();
        for i in 0..(CHECKPOINT_STRIDE + 5) {
            src.push_str(&format!("let v{i} = {i};\n"));
        }
        let mut buf = TextBuffer::from_str_content(&src);
        let default_color = Color32::from_rgb(1, 2, 3);
        let mut cache = SyntaxCache::new(Some(Path::new("main.rs")), None, &empty, ThemeId::Dark);

        let target = CHECKPOINT_STRIDE..(CHECKPOINT_STRIDE + 2);
        let (before, _) = cache.highlight_visible(&buf, target.clone(), default_color);
        assert!(cache.is_caught_up_to(CHECKPOINT_STRIDE));

        // Open an unclosed block comment before checkpoint 1 and invalidate from line 0.
        buf.replace_chars(
            0..0,
            "/* ",
            crate::text_buf::Pos { line: 0, col: 0 },
            None,
            crate::text_buf::EditGroup::Discrete,
        );
        let epoch_before = cache.epoch();
        cache.invalidate_from(0);
        assert_ne!(cache.epoch(), epoch_before);
        assert!(!cache.is_caught_up_to(CHECKPOINT_STRIDE));

        let (after, needs_more) = cache.highlight_visible(&buf, target, default_color);
        assert!(!needs_more);
        assert_ne!(
            before[0], after[0],
            "re-highlighted line after checkpoint 1 should now reflect block comment scope"
        );
    }

    #[test]
    fn extra_two_face_syntaxes_detect_and_highlight_typescript_and_common_modern_languages() {
        let empty = CompiledFiletypeMappings::default();

        let ts_cache = SyntaxCache::new(Some(Path::new("app.ts")), None, &empty, ThemeId::Dark);
        assert_eq!(ts_cache.syntax_name(), "TypeScript");

        let tsx_cache =
            SyntaxCache::new(Some(Path::new("component.tsx")), None, &empty, ThemeId::Dark);
        assert_eq!(tsx_cache.syntax_name(), "TypeScriptReact");

        let toml_cache =
            SyntaxCache::new(Some(Path::new("Cargo.toml")), None, &empty, ThemeId::Dark);
        assert_eq!(toml_cache.syntax_name(), "TOML");

        let kt_cache = SyntaxCache::new(Some(Path::new("Main.kt")), None, &empty, ThemeId::Dark);
        assert_eq!(kt_cache.syntax_name(), "Kotlin");

        let buf = TextBuffer::from_str_content("export const answer: number = 42;\n");
        let default_color = Color32::from_rgb(1, 2, 3);
        let mut cache = ts_cache;
        let (rows, needs_more) = cache.highlight_visible(&buf, 0..1, default_color);
        assert!(!needs_more);
        assert!(
            rows[0].len() > 1,
            "expected TypeScript line to produce multiple syntax-highlighted spans"
        );
    }

    #[test]
    fn bundled_android_bp_syntax_detects_and_highlights_blueprint_constructs() {
        let empty = CompiledFiletypeMappings::default();

        let bp_cache =
            SyntaxCache::new(Some(Path::new("frameworks/base/Android.bp")), None, &empty, ThemeId::Dark);
        assert_eq!(bp_cache.syntax_name(), "Android.bp");

        let other_bp =
            SyntaxCache::new(Some(Path::new("build/soong/foo.bp")), None, &empty, ThemeId::Dark);
        assert_eq!(other_bp.syntax_name(), "Android.bp");

        let sample = "\
// Top-level comment with #123 and /* not a block comment
/* Block comment with https://example.com inside */
my_srcs = [\"a.cpp\", \"b.cpp\"]
my_srcs += [\"c.cpp\"]

cc_library {
    name: \"libdemo\" + suffix,
    srcs: my_srcs + [\":generated_src\", \"extra.cpp\"],
    data: [\"https://example.com/resource\"],
    deps: [\"libbase\" + suffix],
    cflags: [\"-Wall\"] + select((soong_config_variable(\"ns\", \"flag\"), arch()), {
        (\"on\", any @ a): [\"-DARCH=\" + a],
        (default, default): unset,
    }) + select(soong_config_variable(\"ns\", \"other\"), {
        any: [\"-DOTHER\"],
        default: [],
    }),
    enabled: true,
    min_sdk_version: 34,
    target: {
        android: {
            shared_libs: [\"liblog\"],
        },
    },
}
";
        let ss = &assets().extra_set;
        let syntax = ss
            .find_syntax_by_name("Android.bp")
            .expect("Android.bp syntax should be bundled");
        let mut parse_state = ParseState::new(syntax);
        let mut scope_stack = ScopeStack::new();
        let mut saw_module_type = false;
        let mut saw_module_name = false;
        let mut saw_module_ref = false;
        let mut saw_select = false;
        let mut saw_unset = false;
        for (line_no, line) in sample.lines().enumerate() {
            let line_nl = format!("{line}\n");
            let ops = parse_state
                .parse_line(&line_nl, ss)
                .expect("Android.bp line should parse");
            let mut prev = 0usize;
            for (pos, op) in ops {
                if pos > prev {
                    let scopes = format!("{scope_stack:?}");
                    let token = &line_nl[prev..pos];
                    assert!(
                        !scopes.contains("invalid.illegal"),
                        "unexpected invalid.illegal scope on line {}: {:?} ({})",
                        line_no + 1,
                        token,
                        scopes
                    );
                    if token == "cc_library" && scopes.contains("support.class.bp") {
                        saw_module_type = true;
                    }
                    if token == "libdemo" && scopes.contains("entity.name.module.bp") {
                        saw_module_name = true;
                    }
                    if token == "generated_src" && scopes.contains("variable.other.module.bp") {
                        saw_module_ref = true;
                    }
                    if token == "select" && scopes.contains("support.function.select.bp") {
                        saw_select = true;
                    }
                    if token == "unset" && scopes.contains("constant.language.unset.bp") {
                        saw_unset = true;
                    }
                }
                scope_stack.apply(&op).unwrap();
                prev = pos;
            }
        }
        assert!(saw_module_type, "expected cc_library module type scope");
        assert!(saw_module_name, "expected libdemo entity.name.module.bp scope");
        assert!(saw_module_ref, "expected :generated_src variable.other.module.bp scope");
        assert!(saw_select, "expected select support.function.select.bp scope");
        assert!(saw_unset, "expected unset constant.language.unset.bp scope");

        let buf = TextBuffer::from_str_content(sample);
        let default_color = Color32::from_rgb(1, 2, 3);
        let mut cache = bp_cache;
        let (rows, needs_more) = cache.highlight_visible(&buf, 0..buf.editor_line_count(), default_color);
        assert!(!needs_more);
        assert!(rows[5].len() > 1, "expected cc_library header to have multiple spans");
        assert!(rows[6].len() > 1, "expected name property to have multiple spans");

        // Regression tests: `Blueprints` filename matching, ref-string `:` followed
        // by escaped `\"`, non-leading `:` URLs, hex numbers, and EOL string recovery.
        let blueprints_cache = SyntaxCache::new(
            Some(Path::new("build/blueprint/Blueprints")),
            None,
            &empty,
            ThemeId::Dark,
        );
        assert_eq!(blueprints_cache.syntax_name(), "Android.bp");

        let edge_sample = "\
cc_library {
    key: \"a: \\\" }\",
    data: [\"https://example.com/resource\"],
    min_sdk_version: 0x22,
}
";
        let mut edge_state = ParseState::new(syntax);
        let mut edge_stack = ScopeStack::new();
        for (line_no, line) in edge_sample.lines().enumerate() {
            let line_nl = format!("{line}\n");
            let ops = edge_state.parse_line(&line_nl, ss).unwrap();
            let mut prev = 0usize;
            for (pos, op) in ops {
                if pos > prev {
                    let scopes = format!("{edge_stack:?}");
                    let token = &line_nl[prev..pos];
                    assert!(
                        !scopes.contains("invalid.illegal"),
                        "unexpected invalid.illegal on edge line {}: {:?} ({})",
                        line_no + 1,
                        token,
                        scopes
                    );
                    if token.contains("example.com") {
                        assert!(
                            !scopes.contains("variable.other.module.bp"),
                            "URL colon should not scope as module ref: {scopes}"
                        );
                    }
                }
                edge_stack.apply(&op).unwrap();
                prev = pos;
            }
        }
    }

    #[test]
    fn highlight_visible_with_gamma_adjusts_syntax_colors_without_resetting_epoch() {
        let empty = CompiledFiletypeMappings::default();
        let buf = TextBuffer::from_str_content("// comment\nlet value = 42;\n");
        let default_color = Color32::from_rgb(32, 36, 42);
        let mut cache = SyntaxCache::new(Some(Path::new("main.rs")), None, &empty, ThemeId::Light);

        let (base_rows, _) =
            cache.highlight_visible_with_gamma(&buf, 0..2, default_color, DEFAULT_TEXT_COLOR_GAMMA);
        let epoch_after_base = cache.epoch();
        let (dark_rows, _) = cache.highlight_visible_with_gamma(&buf, 0..2, default_color, 0.55);

        assert_eq!(
            cache.epoch(),
            epoch_after_base,
            "changing text_color_gamma must not invalidate parser checkpoints"
        );
        // Comment token on line 0 (`// comment`) is mid-gray in InspiredGitHub and must darken.
        let base_comment = base_rows[0][0].1;
        let dark_comment = dark_rows[0][0].1;
        assert!(
            dark_comment.r() < base_comment.r()
                && dark_comment.g() < base_comment.g()
                && dark_comment.b() < base_comment.b(),
            "gamma < 1.0 must darken syntax highlight foreground ({base_comment:?} -> {dark_comment:?})"
        );
    }

    #[test]
    fn compiled_mappings_and_detect_defer_asset_loading_until_needed() {
        let mappings = CompiledFiletypeMappings::compile(&[
            FiletypeMappingRule {
                active: true,
                pattern: "*.plain".into(),
                syntax: PLAIN_TEXT_SYNTAX_NAME.into(),
            },
            FiletypeMappingRule {
                active: true,
                pattern: "*.fallback".into(),
                syntax: "UnknownLanguage".into(),
            },
            FiletypeMappingRule {
                active: true,
                pattern: "*.fallback".into(),
                syntax: "Python".into(),
            },
        ]);
        assert!(mappings.rules.iter().all(|r| r.resolved.get().is_none()));

        // Missing path/first line and explicit Plain Text overrides never load syntax assets.
        assert_eq!(
            detect_syntax_index_with(None, None, &mappings, || panic!("must not load assets")),
            None
        );
        assert_eq!(
            detect_syntax_index_with(None, Some(""), &mappings, || {
                panic!("must not load assets")
            }),
            None
        );
        assert_eq!(
            detect_syntax_index_with(
                Some(Path::new("notes.plain")),
                None,
                &mappings,
                || panic!("must not load assets"),
            ),
            None
        );
        assert_eq!(mappings.rules[0].resolved.get(), Some(&Some(None)));
        assert!(mappings.rules[1].resolved.get().is_none());
        assert!(mappings.rules[2].resolved.get().is_none());

        // Unknown syntax rules are skipped in favor of subsequent matching rules.
        let expected_py = resolve_syntax_name("Python");
        assert_eq!(mappings.resolve(Path::new("script.fallback")), expected_py);
        assert_eq!(mappings.rules[1].resolved.get(), Some(&None));
        assert_eq!(mappings.rules[2].resolved.get(), Some(&expected_py));
    }

    #[test]
    fn syntax_cache_defers_detection_truncates_first_line_and_tracks_epoch() {
        let empty = CompiledFiletypeMappings::default();
        let long_utf8 = format!("a{}", "🦀".repeat(MAX_FIRST_LINE_DETECT_BYTES / 4));
        assert_eq!(long_utf8.len(), MAX_FIRST_LINE_DETECT_BYTES + 1);
        assert_eq!(
            truncate_first_line(&long_utf8).len(),
            MAX_FIRST_LINE_DETECT_BYTES - 3
        );

        let mut cache = SyntaxCache::new(
            Some(Path::new("main.rs")),
            Some(&long_utf8),
            &empty,
            ThemeId::Dark,
        );
        assert!(!cache.has_resolved_target());
        assert_eq!(
            cache.pending_target.first_line.as_deref().map(str::len),
            Some(MAX_FIRST_LINE_DETECT_BYTES - 3)
        );
        let epoch0 = cache.epoch();

        // Changing target while still unresolved keeps detection deferred and leaves epoch intact.
        cache.set_target(
            Some(Path::new("tool")),
            Some(&format!(
                "#!/usr/bin/env python3 {}",
                "a".repeat(MAX_FIRST_LINE_DETECT_BYTES * 2)
            )),
            &empty,
        );
        assert!(!cache.has_resolved_target());
        assert_eq!(cache.epoch(), epoch0);

        // Switching to PlainText does not force target resolution.
        cache.set_selection(SyntaxSelection::PlainText);
        assert!(!cache.has_resolved_target());
        assert_eq!(cache.active_syntax_index(), None);
        assert!(!cache.has_resolved_target());

        cache.set_selection(SyntaxSelection::Auto);
        assert_eq!(cache.syntax_name(), "Python");
        assert!(cache.has_resolved_target());
        let resolved_epoch = cache.epoch();

        // Re-setting an identical target (with the same Arc mappings) is a no-op.
        cache.set_target(
            Some(Path::new("tool")),
            Some(&format!(
                "#!/usr/bin/env python3 {}",
                "a".repeat(MAX_FIRST_LINE_DETECT_BYTES * 2)
            )),
            &empty,
        );
        assert!(cache.has_resolved_target());
        assert_eq!(cache.epoch(), resolved_epoch);

        // Changing target after resolution resets epoch and clears the cached target lazily.
        cache.set_target(Some(Path::new("main.rs")), None, &empty);
        assert!(!cache.has_resolved_target());
        assert_ne!(cache.epoch(), resolved_epoch);
        assert_eq!(cache.syntax_name(), "Rust");

        // Under manual override, changing target leaves epoch untouched.
        let py_idx = selectable_syntaxes()
            .iter()
            .find(|s| s.name == "Python")
            .unwrap()
            .index;
        cache.set_selection(SyntaxSelection::Syntax(py_idx));
        let manual_epoch = cache.epoch();
        cache.set_target(Some(Path::new("data.json")), None, &empty);
        assert_eq!(cache.epoch(), manual_epoch);
        assert!(!cache.has_resolved_target());
    }

    #[test]
    fn oversized_lines_emit_single_plain_span_and_skip_parsing() {
        let empty = CompiledFiletypeMappings::default();
        let long_line = "x".repeat(MAX_HIGHLIGHT_LINE_BYTES + 128);
        let src = format!("{long_line}\nlet ok = 1;\n");
        let buf = TextBuffer::from_str_content(&src);
        let default_color = Color32::from_rgb(9, 8, 7);
        let mut cache = SyntaxCache::new(Some(Path::new("main.rs")), None, &empty, ThemeId::Dark);

        let (rows, needs_more) = cache.highlight_visible(&buf, 0..2, default_color);
        assert!(!needs_more);
        assert_eq!(rows[0], vec![(0..long_line.len(), default_color)]);
        assert!(rows[1].len() > 1);
        assert_eq!(
            plain_spans(&buf, 0..2, default_color),
            vec![
                vec![(0..long_line.len(), default_color)],
                vec![(0.."let ok = 1;".len(), default_color)],
            ]
        );
    }
}
