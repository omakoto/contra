use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

use eframe::egui::{
    self, vec2, Align2, Button, Color32, CursorIcon, Event, EventFilter, FontId, Id, Key,
    Modifiers, PointerButton, Pos2, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    ViewportCommand,
};

use crate::shared_buf::{BufferRegistry, BufferVersion, FileKey, SharedBuffer};
use crate::syntax::{
    CompiledFiletypeMappings, SyntaxCache, SyntaxRow, SyntaxSelection, MAX_FIRST_LINE_DETECT_BYTES,
};
use crate::text_buf::{DiskStamp, EditGroup, Pos, TextBuffer};
use crate::theme::{Palette, ThemeId};

static NEXT_PANE_UID: AtomicU64 = AtomicU64::new(1);

fn next_pane_uid() -> u64 {
    NEXT_PANE_UID.fetch_add(1, AtomicOrdering::Relaxed)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SharedSyncResult {
    pub content_changed: bool,
    pub doc_replaced: bool,
    pub meta_changed: bool,
}

mod line_layout;
mod wrap_layout;

#[cfg(test)]
mod tests;

use line_layout::{
    build_line_layout_jobs_for_row, estimate_unwrapped_max_cols, hash_row_decoration, seg_col_to_x,
    splice_preedit_into_layout_job, unwrapped_raw_to_vis_bounded, CacheEpoch, CachedLine,
    MAX_UNWRAPPED_LAYOUT_COLS, TRUNCATED_LINE_SUFFIX,
};
use wrap_layout::{
    line_raw_to_vis_col, line_vis_to_raw_col, line_visual_len, tab_advance, vis_col_to_segment,
    WrapLayout,
};

const DEFAULT_EDITOR_TAB_WIDTH: usize = 8;
const TEXT_LEFT_PAD: f32 = 6.0;
const TEXT_RIGHT_PAD: f32 = 40.0;
const WRAP_RIGHT_PAD: f32 = 16.0;
const ROW_PAD_Y: f32 = 2.0;
const MAX_GALLEY_CACHE: usize = 256;
const MAX_LINE_SEGMENTS_CACHE: usize = 256;
const INITIAL_WIDTH_SAMPLE_LINES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditorViewOptions {
    pub wrap_lines: bool,
    pub wrap_width: usize,
    pub show_line_numbers: bool,
    pub tab_width: usize,
    pub insert_spaces_for_tabs: bool,
    pub highlight_current_line: bool,
    pub syntax_highlight: bool,
    pub show_whitespace: bool,
}

impl Default for EditorViewOptions {
    fn default() -> Self {
        Self {
            wrap_lines: false,
            wrap_width: 100,
            show_line_numbers: true,
            tab_width: DEFAULT_EDITOR_TAB_WIDTH,
            insert_spaces_for_tabs: true,
            highlight_current_line: true,
            syntax_highlight: true,
            show_whitespace: false,
        }
    }
}

impl EditorViewOptions {
    pub fn active_wrap_width(self) -> Option<usize> {
        self.wrap_lines.then_some(self.wrap_width.max(1))
    }

    pub fn effective_tab_width(self) -> usize {
        self.tab_width.max(1)
    }
}

pub fn gutter_width_for_lines(line_count: usize, char_w: f32, show_line_numbers: bool) -> f32 {
    if show_line_numbers {
        let digits = line_count.max(1).to_string().len().max(3);
        (digits as f32 * char_w + 16.0).ceil()
    } else {
        0.0
    }
}

/// Computes how many monospace columns fit in an editor pane without triggering
/// a horizontal scrollbar when wrapping to the visible window/pane width.
pub fn wrap_cols_for_pane_width(
    pane_width: f32,
    gutter_width: f32,
    char_w: f32,
    scrollbar_reserve: f32,
) -> usize {
    let text_area =
        pane_width - gutter_width - scrollbar_reserve - TEXT_LEFT_PAD - WRAP_RIGHT_PAD;
    (text_area / char_w.max(4.0)).floor().max(1.0) as usize
}

/// Inverse of [`wrap_cols_for_pane_width`]: the pane width needed to show `cols`
/// monospace columns of text next to the gutter and scrollbar.
pub fn pane_width_for_wrap_cols(
    cols: usize,
    gutter_width: f32,
    char_w: f32,
    scrollbar_reserve: f32,
) -> f32 {
    gutter_width
        + scrollbar_reserve
        + TEXT_LEFT_PAD
        + WRAP_RIGHT_PAD
        + cols as f32 * char_w.max(4.0)
}

pub fn editor_row_height(ui: &Ui, font_id: &FontId) -> f32 {
    ui.fonts_mut(|f| (f.row_height(font_id) + ROW_PAD_Y).ceil().max(12.0))
}

/// Removes control characters from transient IME preedit strings so inline
/// composition always renders cleanly on a single visual row.
fn sanitize_ime_preedit(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// Returns `true` when the current frame carries a non-empty IME preedit or commit
/// event, so pre-render shortcut handlers yield even on the first composition frame.
pub fn ctx_has_ime_activity(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        i.events.iter().any(|event| match event {
            Event::Ime(egui::ImeEvent::Preedit(text)) => text.chars().any(|c| !c.is_control()),
            Event::Ime(egui::ImeEvent::Commit(_)) => true,
            _ => false,
        })
    })
}

/// Drains all `Ctrl+Z` (undo) and `Ctrl+Shift+Z`/`Ctrl+Y` (redo) key presses in
/// event order so rapid or held repeats are never collapsed into a single step.
pub fn drain_undo_redo_shortcuts(ctx: &egui::Context) -> Vec<bool> {
    const CMD: Modifiers = Modifiers::COMMAND;
    const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
    let mut actions = Vec::new();
    ctx.input_mut(|i| {
        i.events.retain(|event| {
            let matched = match event {
                Event::Key {
                    key: Key::Z,
                    modifiers,
                    pressed: true,
                    ..
                } if modifiers.matches_exact(CMD) => Some(false),
                Event::Key {
                    key: Key::Z,
                    modifiers,
                    pressed: true,
                    ..
                } if modifiers.matches_exact(CMD_SHIFT) => Some(true),
                Event::Key {
                    key: Key::Y,
                    modifiers,
                    pressed: true,
                    ..
                } if modifiers.matches_exact(CMD) => Some(true),
                _ => None,
            };
            if let Some(is_redo) = matched {
                actions.push(is_redo);
                false
            } else {
                true
            }
        });
    });
    actions
}

#[derive(Clone, Debug, Default)]
pub struct RowDecoration {
    pub bg: Option<Color32>,
    pub top_marker: Option<Color32>,
    pub inline_spans: Vec<(Range<usize>, Color32)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EditorContextMenuState {
    pub can_undo: bool,
    pub can_redo: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorContextAction {
    Undo,
    Redo,
    CopiedFileName(String),
    CopiedFullPath(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingContextAction {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    CopyFileName,
    CopyFullPath,
}

pub struct PaneRenderOutput {
    pub edited: bool,
    pub focused: bool,
    pub context_menu_open: bool,
    pub context_action: Option<EditorContextAction>,
    pub viewport_rect: Rect,
    pub used_scroll_y: f32,
    pub row_height: f32,
    pub max_scroll_y: f32,
    pub max_scroll_x: f32,
}

pub struct EditorPane {
    pub buf: SharedBuffer,
    pane_uid: u64,
    synced_version: BufferVersion,
    synced_syntax_rev: u64,
    pub syntax: SyntaxCache,
    syntax_hint: Option<PathBuf>,
    pub label: String,
    pub path: Option<PathBuf>,
    pub save_path: Option<PathBuf>,
    pub read_only: bool,
    pub pane_read_only: bool,
    pub notice: Option<String>,
    pub pane_notice: Option<String>,
    pub loading: bool,
    pub cursor: Pos,
    pub anchor: Option<Pos>,
    desired_col: Option<usize>,
    pub scroll_x: f32,
    pub scroll_y: f32,
    scroll_dirty_x: bool,
    scroll_dirty_y: bool,
    last_inner_size: egui::Vec2,
    estimated_max_cols: usize,
    estimated_max_cols_tab_width: Option<usize>,
    max_line_px: f32,
    wrap_layout: WrapLayout,
    cache_epoch: CacheEpoch,
    galley_cache: HashMap<usize, CachedLine>,
    pending_scroll_to_cursor: bool,
    pending_paste_frames: u8,
    ime_preedit: Option<String>,
    pub search_match: Option<(Pos, Pos)>,
}

impl EditorPane {
    pub fn new(
        label: String,
        path: Option<PathBuf>,
        save_path: Option<PathBuf>,
        read_only: bool,
        mappings: &CompiledFiletypeMappings,
        theme_id: ThemeId,
    ) -> Self {
        let syntax = SyntaxCache::new(path.as_deref(), None, mappings, theme_id);
        let syntax_hint = path.clone();
        let buf = SharedBuffer::new_standalone(TextBuffer::new());
        let synced_version = buf.version();
        Self {
            buf,
            pane_uid: next_pane_uid(),
            synced_version,
            synced_syntax_rev: synced_version.revision,
            syntax,
            syntax_hint,
            label,
            path,
            save_path,
            read_only,
            pane_read_only: read_only,
            notice: None,
            pane_notice: None,
            loading: false,
            cursor: Pos::default(),
            anchor: None,
            desired_col: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            scroll_dirty_x: false,
            scroll_dirty_y: false,
            last_inner_size: vec2(400.0, 400.0),
            estimated_max_cols: 80,
            estimated_max_cols_tab_width: None,
            max_line_px: 0.0,
            wrap_layout: WrapLayout::default(),
            cache_epoch: CacheEpoch {
                revision: 0,
                syntax_epoch: 0,
                theme_id,
                text_color_gamma_bits: crate::theme::DEFAULT_TEXT_COLOR_GAMMA.to_bits(),
                font_generation: 0,
                font_bits: 0,
                ppp_bits: 0,
                wrap_width: None,
                tab_width: DEFAULT_EDITOR_TAB_WIDTH,
                syntax_highlight: true,
                show_whitespace: false,
            },
            galley_cache: HashMap::new(),
            pending_scroll_to_cursor: false,
            pending_paste_frames: 0,
            ime_preedit: None,
            search_match: None,
        }
    }

    pub fn has_ime_preedit(&self) -> bool {
        self.ime_preedit.is_some()
    }

    #[cfg(test)]
    pub(crate) fn last_rendered_syntax_highlight(&self) -> bool {
        self.cache_epoch.syntax_highlight
    }

    pub fn disk_stamp(&self) -> DiskStamp {
        self.buf.disk_stamp()
    }

    pub fn set_disk_stamp(&self, stamp: DiskStamp) {
        self.buf.set_disk_stamp(stamp);
    }

    pub fn set_buffer(
        &mut self,
        buf: TextBuffer,
        syntax_hint: Option<&PathBuf>,
        mappings: &CompiledFiletypeMappings,
    ) {
        let shared = SharedBuffer::new_standalone(buf);
        self.reset_with_buffer(shared, syntax_hint, mappings);
    }

    /// Attaches a [`SharedBuffer`] (either registry-backed or standalone) and
    /// synchronizes pane read-only/notice state with its file-level metadata.
    pub fn attach_shared(
        &mut self,
        buf: SharedBuffer,
        syntax_hint: Option<&PathBuf>,
        mappings: &CompiledFiletypeMappings,
    ) {
        self.read_only = self.pane_read_only || buf.file_read_only();
        self.notice = self.pane_notice.clone().or_else(|| buf.file_notice());
        self.reset_with_buffer(buf, syntax_hint, mappings);
    }

    fn reset_with_buffer(
        &mut self,
        buf: SharedBuffer,
        syntax_hint: Option<&PathBuf>,
        mappings: &CompiledFiletypeMappings,
    ) {
        let first_line = buf.first_line_prefix(MAX_FIRST_LINE_DETECT_BYTES);
        self.estimated_max_cols = 40;
        self.estimated_max_cols_tab_width = None;
        self.max_line_px = 0.0;
        self.buf = buf;
        self.syntax_hint = syntax_hint.cloned().or_else(|| self.path.clone());
        self.syntax
            .set_target(self.syntax_hint.as_deref(), first_line.as_deref(), mappings);
        self.syntax.invalidate_from(0);
        self.cursor = Pos::default();
        self.anchor = None;
        self.desired_col = None;
        self.ime_preedit = None;
        self.search_match = None;
        self.wrap_layout.clear();
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync_current(&b);
        }
        self.galley_cache.clear();
        self.synced_version = self.buf.version();
        self.synced_syntax_rev = self.synced_version.revision;
    }

    /// Synchronizes per-pane caches, cursor/selection bounds, and file-level
    /// metadata whenever another tab or sibling pane modifies, saves, or
    /// reloads this pane's shared buffer.
    pub fn sync_from_shared(
        &mut self,
        mappings: Option<&CompiledFiletypeMappings>,
    ) -> SharedSyncResult {
        let cur = self.buf.version();
        let prev = self.synced_version;
        if cur == prev {
            return SharedSyncResult::default();
        }
        let doc_replaced = cur.doc_id != prev.doc_id || cur.doc_epoch != prev.doc_epoch;
        let content_changed = cur.content_version != prev.content_version;
        let meta_changed = cur.meta_epoch != prev.meta_epoch || doc_replaced;
        if doc_replaced {
            self.estimated_max_cols = 40;
            self.estimated_max_cols_tab_width = None;
            self.max_line_px = 0.0;
            if let Some(m) = mappings {
                self.refresh_syntax_target(m);
            }
            self.syntax.invalidate_from(0);
            self.synced_syntax_rev = cur.revision;
            self.wrap_layout.clear();
            {
                let b = self.buf.borrow();
                self.wrap_layout.sync_current(&b);
            }
            self.galley_cache.clear();
            self.cursor = self.buf.clamp_pos(self.cursor);
            self.anchor = self.anchor.map(|p| self.buf.clamp_pos(p));
            self.desired_col = None;
            self.ime_preedit = None;
            self.search_match = None;
            if self.buf.file_key().is_some() {
                self.read_only = self.pane_read_only || self.buf.file_read_only();
                self.notice = self.pane_notice.clone().or_else(|| self.buf.file_notice());
            }
        } else {
            if cur.meta_epoch != prev.meta_epoch && self.buf.file_key().is_some() {
                self.read_only = self.pane_read_only || self.buf.file_read_only();
                self.notice = self.pane_notice.clone().or_else(|| self.buf.file_notice());
            }
            if cur.revision != prev.revision {
                if let Some(dirty_line) = self.buf.dirty_syntax_from_since(self.synced_syntax_rev) {
                    self.syntax.invalidate_from(dirty_line);
                }
                self.synced_syntax_rev = cur.revision;
                {
                    let b = self.buf.borrow();
                    self.wrap_layout.sync_current(&b);
                }
                self.cursor = self.buf.clamp_pos(self.cursor);
                self.anchor = self.anchor.map(|p| self.buf.clamp_pos(p));
                self.desired_col = None;
                self.ime_preedit = None;
                self.search_match = None;
                self.galley_cache.clear();
            }
        }
        self.synced_version = cur;
        SharedSyncResult {
            content_changed,
            doc_replaced,
            meta_changed,
        }
    }

    fn prepare_for_edit(&self) {
        if self.buf.last_edit_pane_uid() != Some(self.pane_uid) {
            self.buf.break_undo_coalescing();
        }
    }

    fn finish_local_edit(&mut self) {
        self.buf.set_last_edit_pane_uid(Some(self.pane_uid));
        self.synced_version = self.buf.version();
    }

    pub fn refresh_syntax_target(&mut self, mappings: &CompiledFiletypeMappings) {
        let first_line = self.buf.first_line_prefix(MAX_FIRST_LINE_DETECT_BYTES);
        let prev_epoch = self.syntax.epoch();
        let hint = self.syntax_hint.as_deref().or(self.path.as_deref());
        self.syntax.set_target(hint, first_line.as_deref(), mappings);
        if self.syntax.epoch() != prev_epoch {
            self.galley_cache.clear();
        }
    }

    pub fn set_syntax_hint(&mut self, hint: Option<PathBuf>) {
        self.syntax_hint = hint;
    }

    pub fn effective_path(&self) -> Option<&Path> {
        self.path.as_deref().or(self.syntax_hint.as_deref())
    }

    fn normalized_path_for_copy(&self, cwd: Option<&Path>) -> Option<PathBuf> {
        let p = self.effective_path()?;
        let owned_cwd;
        let resolved_cwd = match cwd {
            Some(c) => Some(c),
            None if p.is_relative() => {
                owned_cwd = std::env::current_dir().ok();
                owned_cwd.as_deref()
            }
            None => None,
        };
        Some(crate::normalize_path(p, resolved_cwd))
    }

    pub fn file_name_for_copy(&self) -> Option<String> {
        self.normalized_path_for_copy(None)
            .map(|p| crate::path_display_name(&p))
    }

    #[cfg(test)]
    fn file_name_for_copy_with_cwd(&self, cwd: Option<&Path>) -> Option<String> {
        self.normalized_path_for_copy(cwd)
            .map(|p| crate::path_display_name(&p))
    }

    pub fn full_path_for_copy(&self) -> Option<String> {
        self.normalized_path_for_copy(None)
            .map(|p| p.display().to_string())
    }

    #[cfg(test)]
    fn full_path_for_copy_with_cwd(&self, cwd: Option<&Path>) -> Option<String> {
        self.normalized_path_for_copy(cwd)
            .map(|p| p.display().to_string())
    }

    pub fn set_syntax_selection(&mut self, selection: SyntaxSelection) {
        let prev_epoch = self.syntax.epoch();
        self.syntax.set_selection(selection);
        if self.syntax.epoch() != prev_epoch {
            self.galley_cache.clear();
        }
    }

    pub fn sync_wrap_layout(&mut self, view_opts: EditorViewOptions) {
        let b = self.buf.borrow();
        self.wrap_layout.sync(
            &b,
            view_opts.active_wrap_width(),
            view_opts.effective_tab_width(),
        );
    }

    pub fn total_visual_rows(&self) -> usize {
        self.wrap_layout.total_visual_rows(self.buf.editor_line_count())
    }

    pub fn line_to_visual_start(&self, line: usize) -> usize {
        self.wrap_layout
            .line_to_visual_start(line, self.buf.editor_line_count())
    }

    pub fn visual_row_to_fractional_line(&self, vis_row_f: f32) -> f32 {
        self.wrap_layout
            .visual_row_to_fractional_line(vis_row_f, self.buf.editor_line_count())
    }

    pub fn fractional_line_to_visual_row(&self, line_f: f32) -> f32 {
        self.wrap_layout
            .fractional_line_to_visual_row(line_f, self.buf.editor_line_count())
    }

    pub fn visible_logical_lines(&self, scroll_y: f32, viewport_h: f32, row_h: f32) -> Range<usize> {
        let total = self.total_visual_rows();
        let start = (scroll_y / row_h).floor().max(0.0) as usize;
        let count = ((viewport_h / row_h).ceil() as usize) + 2;
        let vis_range = start.saturating_sub(1)..(start + count).min(total);
        self.wrap_layout
            .visible_logical_lines(vis_range, self.buf.editor_line_count())
    }

    /// Live read-only state that accounts for shared file-level read-only
    /// transitions even on inactive tabs that have not rendered since another
    /// tab reloaded the file.
    pub fn is_read_only(&self) -> bool {
        if self.buf.file_key().is_some() {
            let cur = self.buf.version();
            let meta_stale = cur.doc_id != self.synced_version.doc_id
                || cur.doc_epoch != self.synced_version.doc_epoch
                || cur.meta_epoch != self.synced_version.meta_epoch;
            if meta_stale {
                return self.pane_read_only || self.buf.file_read_only();
            }
        }
        self.read_only
    }

    pub fn is_editable(&self) -> bool {
        !self.is_read_only() && !self.loading
    }

    pub fn can_save(&self) -> bool {
        !self.is_read_only() && self.save_path.is_some()
    }

    pub fn has_external_disk_change(&self) -> bool {
        if !self.can_save() || self.loading {
            return false;
        }
        let Some(target) = &self.save_path else {
            return false;
        };
        self.buf.disk_stamp().differs_from_path(target)
    }

    pub fn save(&mut self) -> Result<(), String> {
        if self.loading {
            return Err("Pane is still loading".into());
        }
        if self.is_read_only() {
            return Err("Pane is read-only".into());
        }
        let Some(target) = self.save_path.clone() else {
            return Err("No target save path".into());
        };
        self.buf
            .borrow_mut()
            .save_to_path(&target)
            .map_err(|err| format!("Failed to save {}: {err}", target.display()))?;
        self.buf.set_disk_stamp(DiskStamp::from_path(&target));
        if self.path.is_none() || self.save_path.as_ref() == self.path.as_ref() {
            self.pane_notice = None;
            self.buf.set_file_notice(None);
            self.notice = None;
        }
        // Only advance `synced_version` for metadata if this pane had already synced
        // the current document revision; otherwise leave pending external edits for
        // the next `sync_from_shared()` call.
        let cur = self.buf.version();
        if self.synced_version.doc_id == cur.doc_id
            && self.synced_version.doc_epoch == cur.doc_epoch
            && self.synced_version.revision == cur.revision
        {
            self.synced_version = cur;
        }
        Ok(())
    }

    /// Saves the pane buffer to `target`. For writable panes this rebinds the
    /// pane's path, label, and syntax highlighter (detaching from any previous
    /// shared buffer when saving to a different path); for read-only panes it
    /// writes a copy without mutating the pane's read-only state.
    pub fn save_as(
        &mut self,
        target: PathBuf,
        mappings: &CompiledFiletypeMappings,
        registry: &BufferRegistry,
    ) -> Result<bool, String> {
        if self.is_read_only() {
            self.buf
                .borrow()
                .write_copy_to_path(&target)
                .map_err(|err| format!("Failed to save {}: {err}", target.display()))?;
            return Ok(false);
        }
        let new_key = FileKey::from_path(&target);
        if self.buf.file_key().as_ref() == Some(&new_key) {
            self.buf
                .borrow_mut()
                .save_to_path(&target)
                .map_err(|err| format!("Failed to save {}: {err}", target.display()))?;
            self.buf.set_disk_stamp(DiskStamp::from_path(&target));
            self.buf.set_file_notice(None);
        } else {
            self.buf
                .borrow()
                .write_copy_to_path(&target)
                .map_err(|err| format!("Failed to save {}: {err}", target.display()))?;
            let new_stamp = DiskStamp::from_path(&target);
            let clean_buf = self.buf.clone_clean_text_buffer();
            let shared =
                registry.register_or_replace_from_save_as(new_key, clean_buf, new_stamp);
            self.buf = shared;
        }
        self.pane_read_only = false;
        self.read_only = false;
        self.pane_notice = None;
        self.notice = None;
        self.label = crate::path_display_name(&target);
        self.path = Some(target.clone());
        self.save_path = Some(target.clone());
        self.syntax_hint = Some(target.clone());
        let first_line = self.buf.first_line_prefix(MAX_FIRST_LINE_DETECT_BYTES);
        self.syntax
            .set_target(Some(target.as_path()), first_line.as_deref(), mappings);
        self.syntax.invalidate_from(0);
        self.galley_cache.clear();
        self.wrap_layout.clear();
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync_current(&b);
        }
        self.synced_version = self.buf.version();
        self.synced_syntax_rev = self.synced_version.revision;
        Ok(true)
    }

    /// Replaces the active selection when it matches `query`, returning `true`
    /// if the buffer was modified.
    pub fn replace_selection_if_matches(
        &mut self,
        query: &str,
        replacement: &str,
        case_sensitive: bool,
    ) -> bool {
        if !self.is_editable() {
            return false;
        }
        let Some((start, end)) = self.selection() else {
            return false;
        };
        let (changed, after) = {
            let mut b = self.buf.borrow_mut();
            let selected = b.slice_range(start, end);
            if !crate::text_buf::text_matches_query(&selected, query, case_sensitive) {
                return false;
            }
            let start_char = b.pos_to_char(start);
            let end_char = b.pos_to_char(end);
            let normalized = b.normalize_text_eols(replacement);
            let prev_rev = b.revision();
            let after = b.replace_chars(
                start_char..end_char,
                &normalized,
                self.cursor,
                self.anchor,
                EditGroup::Discrete,
            );
            (b.revision() != prev_rev, after)
        };
        if !changed {
            return false;
        }
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync_current(&b);
        }
        self.cursor = after;
        self.anchor = None;
        self.desired_col = None;
        self.ime_preedit = None;
        self.search_match = None;
        self.pending_scroll_to_cursor = true;
        self.finish_local_edit();
        true
    }

    /// Replaces all occurrences of `query` in this pane in one undoable edit,
    /// returning the number of replacements made.
    pub fn replace_all_matches(
        &mut self,
        query: &str,
        replacement: &str,
        case_sensitive: bool,
    ) -> usize {
        if !self.is_editable() {
            return 0;
        }
        let (count, changed, after) = {
            let mut b = self.buf.borrow_mut();
            let prev_rev = b.revision();
            let (count, after) = b.replace_all(
                query,
                replacement,
                case_sensitive,
                self.cursor,
                self.anchor,
            );
            (count, count > 0 && b.revision() != prev_rev, after)
        };
        if changed {
            {
                let b = self.buf.borrow();
                self.wrap_layout.sync_current(&b);
            }
            self.cursor = after;
            self.anchor = None;
            self.desired_col = None;
            self.ime_preedit = None;
            self.search_match = None;
            self.pending_scroll_to_cursor = true;
            self.finish_local_edit();
            count
        } else {
            0
        }
    }

    pub fn selection(&self) -> Option<(Pos, Pos)> {
        let anchor = self.anchor?;
        match anchor.cmp(&self.cursor) {
            Ordering::Equal => None,
            Ordering::Less => Some((anchor, self.cursor)),
            Ordering::Greater => Some((self.cursor, anchor)),
        }
    }

    pub fn undo(&mut self) -> bool {
        if !self.is_editable() {
            return false;
        }
        let step = self.buf.borrow_mut().undo();
        self.apply_history_step(step)
    }

    pub fn redo(&mut self) -> bool {
        if !self.is_editable() {
            return false;
        }
        let step = self.buf.borrow_mut().redo();
        self.apply_history_step(step)
    }

    fn apply_history_step(&mut self, step: Option<(Pos, Option<Pos>)>) -> bool {
        let Some((cursor, anchor)) = step else {
            return false;
        };
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync_current(&b);
            self.cursor = b.clamp_pos(cursor);
            self.anchor = anchor.map(|p| b.clamp_pos(p));
        }
        self.desired_col = None;
        self.ime_preedit = None;
        self.search_match = None;
        self.pending_scroll_to_cursor = true;
        self.finish_local_edit();
        true
    }

    pub fn set_scroll_y(&mut self, value: f32) {
        self.scroll_y = value.max(0.0);
        self.scroll_dirty_y = true;
    }

    pub fn set_scroll_x(&mut self, value: f32) {
        self.scroll_x = value.max(0.0);
        self.scroll_dirty_x = true;
    }

    /// Replaces the entire buffer contents as a single undoable edit when `text`
    /// (normalized to the buffer's line ending) differs from the current buffer.
    /// Returns `true` if the buffer changed.
    pub fn replace_content(&mut self, text: &str) -> bool {
        if !self.is_editable() {
            return false;
        }
        let Some(landing) = self
            .buf
            .borrow_mut()
            .replace_all_text(text, self.cursor, self.anchor)
        else {
            return false;
        };
        self.cursor = landing;
        self.anchor = None;
        self.desired_col = None;
        self.ime_preedit = None;
        self.search_match = None;
        self.estimated_max_cols = 40;
        self.estimated_max_cols_tab_width = None;
        self.max_line_px = 0.0;
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync_current(&b);
        }
        self.pending_scroll_to_cursor = true;
        self.finish_local_edit();
        true
    }

    pub fn apply_hunk(&mut self, range: Range<usize>, replacement: &str) -> bool {
        if !self.is_editable() {
            return false;
        }
        let (changed, next_cursor) = {
            let mut b = self.buf.borrow_mut();
            let prev_rev = b.revision();
            let next_cursor = b.replace_line_range(range, replacement, self.cursor, self.anchor);
            (b.revision() != prev_rev, next_cursor)
        };
        if !changed {
            return false;
        }
        self.cursor = next_cursor;
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync_current(&b);
        }
        self.anchor = None;
        self.desired_col = None;
        self.ime_preedit = None;
        self.search_match = None;
        self.pending_scroll_to_cursor = true;
        self.finish_local_edit();
        true
    }

    pub fn find(&mut self, query: &str, case_sensitive: bool, backwards: bool) -> bool {
        let origin = match (self.selection(), backwards) {
            (Some((start, _)), true) => start,
            (Some((_, end)), false) => end,
            (None, _) => self.cursor,
        };
        let found = {
            let b = self.buf.borrow();
            b.find_next(query, origin, case_sensitive, backwards)
                .map(|(start, end)| (b.clamp_pos(start), b.clamp_pos(end)))
        };
        if let Some((start, end)) = found {
            self.anchor = Some(start);
            self.cursor = end;
            self.search_match = Some((start, end));
            self.desired_col = None;
            self.ime_preedit = None;
            self.pending_scroll_to_cursor = true;
            true
        } else {
            self.search_match = None;
            false
        }
    }

    pub fn scroll_line_into_view(&mut self, line: usize, row_height: f32, viewport_height: f32) {
        let vis_start = self.line_to_visual_start(line) as f32;
        let target_y = vis_start * row_height - viewport_height * 0.35;
        let max_y = (self.total_visual_rows() as f32 * row_height - viewport_height).max(0.0);
        self.set_scroll_y(target_y.clamp(0.0, max_y));
    }

    pub fn move_cursor_to_line(&mut self, line: usize) {
        self.move_cursor_to_pos(line, 0);
    }

    pub fn move_cursor_to_pos(&mut self, line: usize, col: usize) {
        self.cursor = self.buf.clamp_pos(Pos { line, col });
        self.anchor = None;
        self.desired_col = None;
        self.ime_preedit = None;
    }

    pub fn request_scroll_to_cursor(&mut self) {
        self.pending_scroll_to_cursor = true;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        id: Id,
        font_id: &FontId,
        font_generation: u64,
        view_opts: EditorViewOptions,
        palette: &Palette,
        rect: Rect,
        request_focus: bool,
        keyboard_enabled: bool,
        context_menu: EditorContextMenuState,
        mut decorate: impl FnMut(usize) -> RowDecoration,
    ) -> PaneRenderOutput {
        self.sync_from_shared(None);
        self.syntax.set_theme(palette.id);
        let wrap_width = view_opts.active_wrap_width();
        let tab_width = view_opts.effective_tab_width();
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync(&b, wrap_width, tab_width);
        }
        let font_bits = font_id.size.to_bits();
        let ppp_bits = ui.ctx().pixels_per_point().to_bits();
        let layout_changed = self.cache_epoch.font_generation != font_generation
            || self.cache_epoch.font_bits != font_bits
            || self.cache_epoch.ppp_bits != ppp_bits
            || self.cache_epoch.wrap_width != wrap_width
            || self.cache_epoch.tab_width != tab_width
            || self.cache_epoch.show_whitespace != view_opts.show_whitespace;
        if layout_changed {
            self.max_line_px = 0.0;
            if self.cache_epoch.wrap_width != wrap_width || self.cache_epoch.tab_width != tab_width
            {
                self.desired_col = None;
            }
        }
        // Invalidate cached galleys before `ensure_cursor_visible` runs so edits
        // or layout changes on this frame never measure against stale entries.
        if layout_changed || self.cache_epoch.revision != self.buf.content_version() {
            self.galley_cache.clear();
        }
        if wrap_width.is_none() && self.estimated_max_cols_tab_width != Some(tab_width) {
            self.ensure_estimated_max_cols(tab_width);
        }

        let row_height = editor_row_height(ui, font_id);
        let char_w = ui.fonts_mut(|f| f.glyph_width(font_id, 'M').max(4.0));
        let line_count = self.buf.editor_line_count();
        let total_vis_rows = self.total_visual_rows();
        let gutter_width =
            gutter_width_for_lines(line_count, char_w, view_opts.show_line_numbers);

        let gutter_rect = Rect::from_min_max(rect.min, Pos2::new(rect.min.x + gutter_width, rect.max.y));
        let scroll_outer = Rect::from_min_max(Pos2::new(gutter_rect.max.x, rect.min.y), rect.max);
        let est_w = scroll_outer.width().min(self.last_inner_size.x.max(row_height)).max(char_w * 4.0);
        let est_h = scroll_outer.height().min(self.last_inner_size.y.max(row_height)).max(row_height);

        let right_pad = if wrap_width.is_some() {
            WRAP_RIGHT_PAD
        } else {
            TEXT_RIGHT_PAD
        };
        let min_content_w = match wrap_width {
            Some(w) => w as f32 * char_w + TEXT_LEFT_PAD + right_pad,
            None => {
                // Match the unwrapped shaping cap plus its truncation banner so
                // huge single-line files do not leave mostly blank scroll range.
                let max_cols = MAX_UNWRAPPED_LAYOUT_COLS + TRUNCATED_LINE_SUFFIX.chars().count();
                self.estimated_max_cols.min(max_cols) as f32 * char_w + TEXT_LEFT_PAD + right_pad
            }
        };
        self.max_line_px = self.max_line_px.max(min_content_w);
        let scrollbar_reserve = if ui.spacing().scroll.floating {
            0.0
        } else {
            ui.spacing().scroll.allocated_width()
        };
        let content_w = self
            .max_line_px
            .max((scroll_outer.width() - scrollbar_reserve).max(0.0));
        let total_height = (total_vis_rows as f32 * row_height).max(scroll_outer.height());

        if self.pending_scroll_to_cursor {
            self.ensure_cursor_visible(row_height, est_h, est_w, char_w, wrap_width);
            self.pending_scroll_to_cursor = false;
        }

        let mut out = PaneRenderOutput {
            edited: false,
            focused: ui.memory(|m| m.has_focus(id)),
            context_menu_open: false,
            context_action: None,
            viewport_rect: scroll_outer,
            used_scroll_y: self.scroll_y,
            row_height,
            max_scroll_y: (total_height - est_h).max(0.0),
            max_scroll_x: (content_w - est_w).max(0.0),
        };

        let mut child_ui = ui.new_child(egui::UiBuilder::new().max_rect(scroll_outer));
        let mut scroll_area = ScrollArea::both()
            .id_salt(id.with("scroll"))
            .auto_shrink([false, false]);
        if self.scroll_dirty_y {
            scroll_area = scroll_area.vertical_scroll_offset(self.scroll_y);
            self.scroll_dirty_y = false;
        }
        if self.scroll_dirty_x {
            scroll_area = scroll_area.horizontal_scroll_offset(self.scroll_x);
            self.scroll_dirty_x = false;
        }
        let scroll_out = scroll_area.show_viewport(&mut child_ui, |ui, viewport| {
            let was_focused = ui.memory(|m| m.has_focus(id));
            // Register the interaction strictly under `id` so egui retains keyboard focus across passes.
            let (_, content_rect) = ui.allocate_space(vec2(content_w, total_height));
            let response = ui
                .interact(content_rect, id, Sense::click_and_drag())
                .on_hover_cursor(CursorIcon::Text);
            let clip_rect = ui.clip_rect();
            let cur_scroll_x = viewport.min.x.max(0.0);
            let cur_scroll_y = viewport.min.y.max(0.0);

            let first_vis = (cur_scroll_y / row_height).floor().max(0.0) as usize;
            let visible_vis_count = ((viewport.height() / row_height).ceil() as usize) + 2;
            let mut end_vis = (first_vis + visible_vis_count).min(total_vis_rows);
            let mut logical_range = self
                .wrap_layout
                .visible_logical_lines(first_vis..end_vis, line_count);
            let mut decorations: Vec<RowDecoration> =
                logical_range.clone().map(&mut decorate).collect();
            self.refresh_visible_galleys(
                ui,
                font_id,
                font_generation,
                view_opts,
                palette,
                first_vis..end_vis,
                logical_range.clone(),
                &decorations,
            );

            let menu_was_open = crate::context_menu::is_open_for(ui.ctx(), response.id);
            let primary_just_pressed = ui.input(|i| i.pointer.button_pressed(PointerButton::Primary));
            let primary_down_started = response.is_pointer_button_down_on() && primary_just_pressed;
            let primary_clicked_same_frame =
                response.clicked_by(PointerButton::Primary) && primary_just_pressed;
            let primary_place_caret = primary_down_started || primary_clicked_same_frame;
            let secondary_clicked = response.secondary_clicked();
            let pointer_activated = primary_place_caret
                || response.clicked_by(PointerButton::Primary)
                || response.drag_started_by(PointerButton::Primary)
                || secondary_clicked;
            if ui.is_enabled() && !was_focused && (request_focus || pointer_activated) {
                response.request_focus();
            }

            let open_at = if ui.is_enabled()
                && keyboard_enabled
                && was_focused
                && !menu_was_open
                && self.ime_preedit.is_none()
                && !ctx_has_ime_activity(ui.ctx())
                && !egui::Popup::is_any_open(ui.ctx())
                && ui.input_mut(crate::context_menu_shortcut_pressed)
            {
                Some(self.caret_context_menu_anchor(
                    ui,
                    clip_rect,
                    cur_scroll_x,
                    cur_scroll_y,
                    row_height,
                    view_opts,
                ))
            } else {
                None
            };

            let mut menu_action = None;
            let menu_outcome =
                crate::context_menu::show_context_menu(ui, &response, open_at, |menu| {
                    menu_action = self.show_context_menu(menu, context_menu);
                });
            let menu_is_open = menu_outcome.is_open();
            let menu_restored_focus = menu_action.is_some() || menu_outcome.dismissed_by_keyboard();
            if menu_restored_focus {
                response.request_focus();
            }
            out.context_menu_open = menu_is_open;
            out.focused = response.has_focus() || menu_restored_focus;
            let gained_focus_now = (!was_focused && out.focused) || response.gained_focus();
            if gained_focus_now {
                // Schedule a follow-up pass because egui only applies set_focus_lock_filter once had_focus_last_frame is true.
                ui.ctx().request_repaint();
            }

            if ui.is_enabled() && !menu_was_open {
                if primary_place_caret {
                    self.ime_preedit = None;
                }
                self.handle_pointer(
                    ui,
                    &response,
                    primary_place_caret,
                    clip_rect,
                    cur_scroll_x,
                    cur_scroll_y,
                    row_height,
                    font_id,
                    wrap_width,
                );
            }

            let mut paste_requested_now = false;
            if let Some(action) = menu_action {
                paste_requested_now = self.apply_context_action(ui, action, &mut out);
            }

            // Skip keyboard events while a popup or context menu is open or on the frame focus
            // arrives via Tab or UI activation so popup/activation keys are not inserted into the buffer.
            let popup_open =
                egui::Popup::is_any_open(ui.ctx()) || menu_was_open || menu_is_open;
            let mut pasted = false;
            if out.focused && ui.is_enabled() && keyboard_enabled && !popup_open {
                if !gained_focus_now || pointer_activated {
                    let view_h = viewport.height().max(row_height);
                    pasted = self.handle_keyboard(ui, row_height, view_h, cur_scroll_y, view_opts, &mut out);
                } else if self.pending_paste_frames > 0 && self.is_editable() {
                    // Process a context-menu paste even if focus returned to the pane on this frame.
                    pasted = self.consume_paste_events(ui, &mut out);
                }
            }
            if out.focused && ui.is_enabled() && !menu_is_open {
                // Keep arrows/Tab locked to the editor across menu-close frames as well so the
                // next arrow/Tab key cannot move focus onto sibling buttons, and keep Escape
                // locked while an IME preedit is active.
                ui.memory_mut(|m| {
                    m.set_focus_lock_filter(
                        id,
                        EventFilter {
                            tab: self.is_editable(),
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            escape: self.ime_preedit.is_some(),
                        },
                    );
                });
            }
            if !paste_requested_now && self.pending_paste_frames > 0 {
                if pasted || !out.focused || !self.is_editable() || !ui.is_enabled() {
                    self.pending_paste_frames = 0;
                } else {
                    self.pending_paste_frames -= 1;
                    ui.ctx().request_repaint();
                }
            }

            let ime_active =
                out.focused && self.is_editable() && ui.is_enabled() && keyboard_enabled && !popup_open;
            if !ime_active {
                self.ime_preedit = None;
            }

            if out.edited {
                self.search_match = None;
                {
                    let b = self.buf.borrow();
                    self.wrap_layout.sync(&b, wrap_width, tab_width);
                }
                let new_line_count = self.buf.editor_line_count();
                let new_total_vis = self.total_visual_rows();
                end_vis = (first_vis + visible_vis_count).min(new_total_vis);
                let prev_start = logical_range.start;
                logical_range = self
                    .wrap_layout
                    .visible_logical_lines(first_vis..end_vis, new_line_count);
                // Drop pre-edit inline diff byte offsets immediately so multi-byte UTF-8 lines cannot slice mid-character before re-diffing finishes.
                if logical_range.start == prev_start {
                    for deco in &mut decorations {
                        deco.inline_spans.clear();
                    }
                    decorations.resize_with(logical_range.len(), RowDecoration::default);
                } else {
                    decorations = vec![RowDecoration::default(); logical_range.len()];
                }
                self.refresh_visible_galleys(
                    ui,
                    font_id,
                    font_generation,
                    view_opts,
                    palette,
                    first_vis..end_vis,
                    logical_range.clone(),
                    &decorations,
                );
            }

            if self.pending_scroll_to_cursor || self.scroll_dirty_x || self.scroll_dirty_y {
                ui.ctx().request_repaint();
            }

            let painter = ui.painter_at(clip_rect);
            painter.rect_filled(clip_rect, 0.0, palette.editor_bg);
            let ime_anchor_rect = self.paint_visible_rows(
                ui,
                &painter,
                clip_rect,
                cur_scroll_x,
                cur_scroll_y,
                row_height,
                first_vis..end_vis,
                logical_range.start,
                &decorations,
                view_opts,
                font_id,
                palette,
                out.focused,
            );
            if ime_active {
                let fallback_rect = Rect::from_min_size(
                    clip_rect.left_top(),
                    vec2(
                        1.5_f32.min(clip_rect.width().max(1.0)),
                        row_height.min(clip_rect.height().max(1.0)),
                    ),
                );
                let cursor_rect = ime_anchor_rect
                    .unwrap_or(fallback_rect)
                    .intersect(clip_rect);
                let cursor_rect = if cursor_rect.is_positive() {
                    cursor_rect
                } else {
                    fallback_rect
                };
                let to_global = ui
                    .ctx()
                    .layer_transform_to_global(ui.layer_id())
                    .unwrap_or_default();
                let global_cursor = to_global * cursor_rect;
                // `egui-winit` passes `IMEOutput::rect` to `winit::Window::set_ime_cursor_area`,
                // while web/other backends read `cursor_rect`; publish the clamped caret/preedit
                // bounds in both so the IME candidate window tracks the active edit spot.
                ui.ctx().output_mut(|o| {
                    o.ime = Some(egui::output::IMEOutput {
                        rect: global_cursor,
                        cursor_rect: global_cursor,
                    });
                });
            }
            (clip_rect, cur_scroll_y, logical_range)
        });

        let (inner_clip, used_scroll_y, visible_lines) = scroll_out.inner;
        let inner_size = scroll_out.inner_rect.size();
        self.last_inner_size = inner_size;
        if !self.scroll_dirty_x {
            self.scroll_x = scroll_out.state.offset.x.max(0.0);
        }
        if !self.scroll_dirty_y {
            self.scroll_y = scroll_out.state.offset.y.max(0.0);
        }
        let final_total_height =
            (self.total_visual_rows() as f32 * row_height).max(scroll_outer.height());
        out.viewport_rect = inner_clip;
        out.used_scroll_y = used_scroll_y;
        out.max_scroll_y = (final_total_height - inner_size.y).max(0.0);
        out.max_scroll_x = (content_w - inner_size.x).max(0.0);

        if view_opts.show_line_numbers {
            let gutter_clip =
                Rect::from_min_max(gutter_rect.min, Pos2::new(gutter_rect.max.x, inner_clip.max.y));
            self.paint_gutter(ui, gutter_clip, used_scroll_y, row_height, font_id, palette, out.focused);
        }

        let bottom_marker_line = self.buf.diff_line_count();
        if bottom_marker_line >= self.buf.editor_line_count() {
            if let Some(color) = decorate(bottom_marker_line).top_marker {
                let bottom_vis = self.line_to_visual_start(bottom_marker_line) as f32;
                let y = inner_clip.top() + bottom_vis * row_height - used_scroll_y;
                if y >= inner_clip.top() && y <= inner_clip.max.y {
                    ui.painter_at(inner_clip).line_segment(
                        [Pos2::new(inner_clip.left(), y), Pos2::new(inner_clip.right(), y)],
                        Stroke::new(2.0_f32, color),
                    );
                }
            }
        }

        if self.galley_cache.len() > MAX_GALLEY_CACHE {
            let keep_start = visible_lines.start.saturating_sub(40);
            let keep_end = visible_lines.end + 160;
            self.galley_cache.retain(|&row, _| row >= keep_start && row <= keep_end);
        }
        if wrap_width.is_some() {
            let first_vis = (self.scroll_y / row_height).floor().max(0.0) as usize;
            let vis_count = ((inner_size.y / row_height).ceil() as usize) + 2;
            let vis_end = first_vis + vis_count;
            let line_count = self.buf.editor_line_count();
            for (&row, entry) in &mut self.galley_cache {
                if entry.segments.len() > MAX_LINE_SEGMENTS_CACHE {
                    let row_start = self.wrap_layout.line_to_visual_start(row, line_count);
                    let keep_s0 = first_vis.saturating_sub(row_start).saturating_sub(40);
                    let keep_s1 = vis_end.saturating_sub(row_start) + 80;
                    entry.segments.retain(|&seg, _| seg >= keep_s0 && seg <= keep_s1);
                }
            }
        }

        out
    }

    #[allow(clippy::too_many_arguments)]
    fn refresh_visible_galleys(
        &mut self,
        ui: &Ui,
        font_id: &FontId,
        font_generation: u64,
        view_opts: EditorViewOptions,
        palette: &Palette,
        visible_vis: Range<usize>,
        visible_lines: Range<usize>,
        decorations: &[RowDecoration],
    ) {
        let cur_rev = self.buf.revision();
        if cur_rev != self.synced_syntax_rev {
            if let Some(dirty_line) = self.buf.dirty_syntax_from_since(self.synced_syntax_rev) {
                self.syntax.invalidate_from(dirty_line);
            }
            self.synced_syntax_rev = cur_rev;
        }
        let wrap_width = view_opts.active_wrap_width();
        let tab_width = view_opts.effective_tab_width();
        let base_epoch = CacheEpoch {
            revision: self.buf.content_version(),
            syntax_epoch: self.syntax.epoch(),
            theme_id: palette.id,
            text_color_gamma_bits: palette.text_color_gamma.to_bits(),
            font_generation,
            font_bits: font_id.size.to_bits(),
            ppp_bits: ui.ctx().pixels_per_point().to_bits(),
            wrap_width,
            tab_width,
            syntax_highlight: view_opts.syntax_highlight,
            show_whitespace: view_opts.show_whitespace,
        };
        let line_count = self.buf.editor_line_count();
        let syntax_caught_up =
            !view_opts.syntax_highlight || self.syntax.is_caught_up_to(visible_lines.start);
        let all_cached = base_epoch == self.cache_epoch
            && syntax_caught_up
            && decorations.iter().enumerate().all(|(offset, deco)| {
                let row = visible_lines.start + offset;
                let hash = hash_row_decoration(&deco.inline_spans, self.search_span_for_row(row).as_ref());
                let segs = self
                    .wrap_layout
                    .visible_segments_for_line(row, &visible_vis, line_count);
                self.galley_cache.get(&row).is_some_and(|entry| {
                    entry.syntax_complete
                        && entry.deco_hash == hash
                        && segs.clone().all(|s| entry.segments.contains_key(&s))
                })
            });
        if all_cached {
            return;
        }
        let (syntax_rows, needs_more) = if view_opts.syntax_highlight {
            let b = self.buf.borrow();
            self.syntax.highlight_visible_with_gamma(
                &b,
                visible_lines.clone(),
                palette.editor_text,
                palette.text_color_gamma,
            )
        } else {
            (Vec::new(), false)
        };
        let syntax_complete = !needs_more;
        if needs_more {
            ui.ctx().request_repaint();
        }
        let updated_epoch = CacheEpoch {
            syntax_epoch: self.syntax.epoch(),
            ..base_epoch
        };
        if updated_epoch != self.cache_epoch {
            self.galley_cache.clear();
            self.cache_epoch = updated_epoch;
        }
        self.populate_visible_galleys(
            ui,
            font_id,
            view_opts,
            palette,
            visible_vis,
            visible_lines.start,
            &syntax_rows,
            syntax_complete,
            decorations,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn populate_visible_galleys(
        &mut self,
        ui: &Ui,
        font_id: &FontId,
        view_opts: EditorViewOptions,
        palette: &Palette,
        visible_vis: Range<usize>,
        first_row: usize,
        syntax_rows: &[SyntaxRow],
        syntax_complete: bool,
        decorations: &[RowDecoration],
    ) {
        let wrap_width = view_opts.active_wrap_width();
        let tab_width = view_opts.effective_tab_width();
        let line_count = self.buf.editor_line_count();
        for (offset, deco) in decorations.iter().enumerate() {
            let row = first_row + offset;
            let search_span = self.search_span_for_row(row);
            let deco_hash = hash_row_decoration(&deco.inline_spans, search_span.as_ref());
            let seg_range = self
                .wrap_layout
                .visible_segments_for_line(row, &visible_vis, line_count);
            let existing_valid = self.galley_cache.get(&row).is_some_and(|entry| {
                entry.deco_hash == deco_hash && entry.syntax_complete == syntax_complete
            });
            let build_range = if existing_valid {
                let cached = &self.galley_cache[&row].segments;
                let mut min_missing = usize::MAX;
                let mut max_missing = 0usize;
                for s in seg_range {
                    if !cached.contains_key(&s) {
                        min_missing = min_missing.min(s);
                        max_missing = max_missing.max(s + 1);
                    }
                }
                if min_missing >= max_missing {
                    continue;
                }
                min_missing..max_missing
            } else {
                seg_range
            };
            let syntax_spans = syntax_rows.get(offset).map(Vec::as_slice).unwrap_or(&[]);
            // Entries remaining in `galley_cache` already match the current `cache_epoch`,
            // so reuse any cached `TabMap` when building missing segments or refreshed styles.
            let (reusable_tab_map, mut segments) = match self.galley_cache.remove(&row) {
                Some(entry) if existing_valid => (entry.tab_map, entry.segments),
                Some(entry) => (entry.tab_map, HashMap::new()),
                None => (None, HashMap::new()),
            };
            let cached_has_tab = reusable_tab_map
                .is_some()
                .then_some(true)
                .or_else(|| self.wrap_layout.line_has_tab(row, self.buf.revision()));
            let (jobs, new_tab_map, vis_len) = {
                let b = self.buf.borrow();
                build_line_layout_jobs_for_row(
                    &b,
                    row,
                    syntax_spans,
                    &deco.inline_spans,
                    search_span.as_ref(),
                    font_id,
                    palette,
                    wrap_width,
                    tab_width,
                    view_opts.show_whitespace,
                    cached_has_tab,
                    reusable_tab_map.as_ref(),
                    build_range,
                )
            };
            let tab_map = reusable_tab_map.or(new_tab_map);
            if segments.is_empty() {
                segments.reserve(jobs.len());
            }
            for (seg_idx, job) in jobs {
                if segments.contains_key(&seg_idx) {
                    continue;
                }
                let galley = ui.fonts_mut(|f| f.layout_job(job));
                let right_pad = if wrap_width.is_some() {
                    WRAP_RIGHT_PAD
                } else {
                    TEXT_RIGHT_PAD
                };
                let needed_w = galley.size().x + TEXT_LEFT_PAD + right_pad;
                if needed_w > self.max_line_px {
                    self.max_line_px = needed_w;
                    ui.ctx().request_repaint();
                }
                segments.insert(seg_idx, galley);
            }
            self.galley_cache.insert(
                row,
                CachedLine {
                    deco_hash,
                    syntax_complete,
                    tab_map,
                    vis_len,
                    segments,
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_visible_rows(
        &self,
        ui: &Ui,
        painter: &egui::Painter,
        clip_rect: Rect,
        scroll_x: f32,
        scroll_y: f32,
        row_height: f32,
        visible_vis: Range<usize>,
        first_logical_row: usize,
        decorations: &[RowDecoration],
        view_opts: EditorViewOptions,
        font_id: &FontId,
        palette: &Palette,
        focused: bool,
    ) -> Option<Rect> {
        let wrap_width = view_opts.active_wrap_width();
        let selection = self.selection();
        let line_count = self.buf.editor_line_count();
        let mut ime_anchor_rect = None;
        for vis_row in visible_vis {
            let (row, seg_idx) = self.wrap_layout.visual_row_to_line(vis_row, line_count);
            if row >= line_count {
                break;
            }
            let Some(deco) = decorations.get(row.saturating_sub(first_logical_row)) else {
                continue;
            };
            let y = clip_rect.top() + (vis_row as f64 * row_height as f64 - scroll_y as f64) as f32;
            let row_rect = Rect::from_min_size(Pos2::new(clip_rect.left(), y), vec2(clip_rect.width(), row_height));

            if let Some(bg) = deco.bg {
                painter.rect_filled(row_rect, 0.0, bg);
            }
            if view_opts.highlight_current_line && focused && self.cursor.line == row {
                painter.rect_filled(row_rect, 0.0, palette.active_line_tint);
            }
            if seg_idx == 0 {
                if let Some(marker) = deco.top_marker {
                    painter.line_segment(
                        [Pos2::new(row_rect.left(), y), Pos2::new(row_rect.right(), y)],
                        Stroke::new(2.0_f32, marker),
                    );
                }
            }

            let text_pos = Pos2::new(clip_rect.left() + TEXT_LEFT_PAD - scroll_x, y + ROW_PAD_Y * 0.5);
            if let Some(entry) = self.galley_cache.get(&row) {
                let Some(galley) = entry.segments.get(&seg_idx) else {
                    continue;
                };
                let seg_start_vis = wrap_width.map_or(0, |w| seg_idx * w);
                let seg_end_vis = wrap_width.map_or(entry.vis_len, |w| ((seg_idx + 1) * w).min(entry.vis_len));
                let is_last_seg = wrap_width.is_none_or(|w| seg_idx + 1 >= entry.vis_len.max(1).div_ceil(w));

                let cursor_col_in_seg = (focused && self.cursor.line == row).then(|| {
                    let cursor_vis = entry.raw_to_vis(self.cursor.col).min(entry.vis_len);
                    vis_col_to_segment(cursor_vis, entry.vis_len, wrap_width)
                })
                .and_then(|(cur_seg, col_in_seg)| (cur_seg == seg_idx).then_some(col_in_seg));

                // Splice active IME preedit into a transient layout of the cursor's segment so
                // trailing characters shift right cleanly without mutating the underlying buffer.
                let preedit_layout = cursor_col_in_seg.and_then(|col_in_seg| {
                    let preedit = self.is_editable().then_some(self.ime_preedit.as_deref())??;
                    let spliced_job = splice_preedit_into_layout_job(
                        &galley.job,
                        col_in_seg,
                        preedit,
                        font_id,
                        palette.editor_text,
                    );
                    let spliced_galley = ui.fonts_mut(|f| f.layout_job(spliced_job));
                    Some((col_in_seg, preedit.chars().count(), spliced_galley))
                });
                let paint_galley: Arc<egui::Galley> = match &preedit_layout {
                    Some((_, _, spliced)) => Arc::clone(spliced),
                    None => Arc::clone(galley),
                };
                let preedit_shift = preedit_layout.as_ref().map(|&(col, len, _)| (col, len));

                if let Some((sel_start, sel_end)) = selection {
                    self.paint_segment_selection(
                        painter,
                        &paint_galley,
                        entry,
                        row,
                        seg_start_vis,
                        seg_end_vis,
                        is_last_seg,
                        sel_start,
                        sel_end,
                        preedit_shift,
                        text_pos.x,
                        y,
                        row_height,
                        palette.selection_bg,
                    );
                }

                if let Some((col_in_seg, preedit_chars, spliced_galley)) = &preedit_layout {
                    ime_anchor_rect = Some(Self::paint_row_with_preedit(
                        painter,
                        text_pos,
                        y,
                        row_height,
                        *col_in_seg,
                        *preedit_chars,
                        spliced_galley,
                        palette,
                    ));
                } else {
                    painter.galley(text_pos, paint_galley, palette.editor_text);
                    if let Some(col_in_seg) = cursor_col_in_seg {
                        let cx = text_pos.x + seg_col_to_x(galley, col_in_seg);
                        let caret_rect = Rect::from_min_size(
                            Pos2::new(cx, y + 1.0),
                            vec2(1.5, row_height - 2.0),
                        );
                        painter.rect_filled(caret_rect, 0.0, palette.cursor);
                        ime_anchor_rect =
                            Some(Rect::from_min_size(Pos2::new(cx, y), vec2(1.5, row_height)));
                    }
                }
            }
        }
        ime_anchor_rect
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_row_with_preedit(
        painter: &egui::Painter,
        text_pos: Pos2,
        y: f32,
        row_height: f32,
        col_in_seg: usize,
        preedit_chars: usize,
        spliced_galley: &Arc<egui::Galley>,
        palette: &Palette,
    ) -> Rect {
        let cx = text_pos.x + seg_col_to_x(spliced_galley, col_in_seg);
        let preedit_end_x = (text_pos.x
            + seg_col_to_x(spliced_galley, col_in_seg + preedit_chars))
        .max(cx + 2.0);
        let preedit_w = preedit_end_x - cx;
        let preedit_rect = Rect::from_min_size(Pos2::new(cx, y), vec2(preedit_w, row_height));
        painter.rect_filled(preedit_rect, 0.0, palette.selection_bg);
        painter.galley(text_pos, Arc::clone(spliced_galley), palette.editor_text);
        painter.line_segment(
            [
                Pos2::new(cx, y + row_height - 1.5),
                Pos2::new(preedit_end_x, y + row_height - 1.5),
            ],
            Stroke::new(1.0_f32, palette.cursor),
        );
        let caret_rect = Rect::from_min_size(
            Pos2::new(preedit_end_x, y + 1.0),
            vec2(1.5, row_height - 2.0),
        );
        painter.rect_filled(caret_rect, 0.0, palette.cursor);
        // Anchor IME output to the full preedit span starting at `cx` so the candidate
        // window stays horizontally stable during composition and avoids occluding it.
        preedit_rect
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_segment_selection(
        &self,
        painter: &egui::Painter,
        galley: &egui::Galley,
        entry: &CachedLine,
        row: usize,
        seg_start_vis: usize,
        seg_end_vis: usize,
        is_last_seg: bool,
        sel_start: Pos,
        sel_end: Pos,
        preedit_shift: Option<(usize, usize)>,
        text_x: f32,
        y: f32,
        row_height: f32,
        selection_bg: Color32,
    ) {
        if row < sel_start.line || row > sel_end.line {
            return;
        }
        let start_col = if row == sel_start.line { sel_start.col } else { 0 };
        let end_col = if row == sel_end.line {
            sel_end.col
        } else {
            self.buf.borrow().line_len_chars(row)
        };
        let start_vis = entry.raw_to_vis(start_col);
        let end_vis = entry.raw_to_vis(end_col);
        let seg_sel_start = start_vis.max(seg_start_vis).min(seg_end_vis);
        let seg_sel_end = end_vis.max(seg_start_vis).min(seg_end_vis);
        let has_seg_selection = seg_sel_end > seg_sel_start
            || (row < sel_end.line && is_last_seg && start_vis <= seg_end_vis);
        if !has_seg_selection {
            return;
        }
        let mut c0 = seg_sel_start - seg_start_vis;
        let mut c1 = seg_sel_end - seg_start_vis;
        if let Some((preedit_col, preedit_chars)) = preedit_shift {
            if c0 >= preedit_col {
                c0 += preedit_chars;
                c1 += preedit_chars;
            }
        }
        let x0 = text_x + seg_col_to_x(galley, c0);
        let mut x1 = text_x + seg_col_to_x(galley, c1);
        if row < sel_end.line && is_last_seg {
            x1 = (x1 + 8.0).max(x0 + 8.0);
        }
        if x1 > x0 {
            let sel_rect = Rect::from_min_max(Pos2::new(x0, y), Pos2::new(x1, y + row_height));
            painter.rect_filled(sel_rect, 0.0, selection_bg);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_gutter(
        &self,
        ui: &Ui,
        gutter_rect: Rect,
        scroll_y: f32,
        row_height: f32,
        font_id: &FontId,
        palette: &Palette,
        focused: bool,
    ) {
        let painter = ui.painter_at(gutter_rect);
        painter.rect_filled(gutter_rect, 0.0, palette.gutter_bg);
        let line_count = self.buf.editor_line_count();
        let total_vis = self.total_visual_rows();
        let first_vis = (scroll_y / row_height).floor().max(0.0) as usize;
        let visible_rows = ((gutter_rect.height() / row_height).ceil() as usize) + 2;
        let end_vis = (first_vis + visible_rows).min(total_vis);
        for vis_row in first_vis..end_vis {
            let (row, seg_idx) = self.wrap_layout.visual_row_to_line(vis_row, line_count);
            if seg_idx != 0 {
                continue;
            }
            let y = gutter_rect.top() + (vis_row as f64 * row_height as f64 - scroll_y as f64) as f32;
            let color = if focused && row == self.cursor.line {
                palette.editor_text
            } else {
                palette.gutter_text
            };
            painter.text(
                Pos2::new(gutter_rect.right() - 8.0, y + row_height * 0.5),
                Align2::RIGHT_CENTER,
                (row + 1).to_string(),
                font_id.clone(),
                color,
            );
        }
        painter.rect_stroke(
            Rect::from_min_max(
                Pos2::new(gutter_rect.right() - 1.0, gutter_rect.top()),
                gutter_rect.max,
            ),
            0.0,
            Stroke::new(1.0_f32, palette.gutter_border),
            StrokeKind::Inside,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_pointer(
        &mut self,
        ui: &Ui,
        response: &egui::Response,
        primary_pressed: bool,
        clip_rect: Rect,
        scroll_x: f32,
        scroll_y: f32,
        row_height: f32,
        font_id: &FontId,
        wrap_width: Option<usize>,
    ) {
        let Some(pointer_pos) = response.interact_pointer_pos() else {
            return;
        };
        let pos = self.screen_to_pos(
            ui,
            pointer_pos,
            clip_rect,
            scroll_x,
            scroll_y,
            row_height,
            font_id,
            wrap_width,
        );
        let shift = ui.input(|i| i.modifiers.shift);
        // Check explicit primary-button states so Space/Enter do not trigger egui's synthetic click.
        if response.triple_clicked_by(PointerButton::Primary) {
            self.anchor = Some(Pos { line: pos.line, col: 0 });
            self.cursor = Pos {
                line: pos.line,
                col: self.buf.borrow().line_len_chars(pos.line),
            };
            self.desired_col = None;
        } else if response.double_clicked_by(PointerButton::Primary) {
            let (start, end) = self.buf.borrow().word_bounds_at(pos);
            self.anchor = Some(start);
            self.cursor = end;
            self.desired_col = None;
        } else if response.drag_started_by(PointerButton::Primary) {
            if shift {
                self.anchor.get_or_insert(self.cursor);
            } else {
                // Anchor at the original press origin rather than the post-threshold drag position.
                let origin = ui
                    .input(|i| i.pointer.press_origin())
                    .map(|p| {
                        self.screen_to_pos(
                            ui, p, clip_rect, scroll_x, scroll_y, row_height, font_id, wrap_width,
                        )
                    })
                    .unwrap_or(self.cursor);
                self.anchor = Some(origin);
            }
            self.cursor = pos;
            self.desired_col = None;
        } else if response.dragged_by(PointerButton::Primary) {
            self.cursor = pos;
            self.desired_col = None;
        } else if primary_pressed {
            if shift {
                if self.anchor.is_none() {
                    self.anchor = Some(self.cursor);
                }
            } else {
                self.anchor = None;
            }
            self.cursor = pos;
            self.desired_col = None;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn screen_to_pos(
        &self,
        ui: &Ui,
        screen_pos: Pos2,
        clip_rect: Rect,
        scroll_x: f32,
        scroll_y: f32,
        row_height: f32,
        font_id: &FontId,
        wrap_width: Option<usize>,
    ) -> Pos {
        let line_count = self.buf.editor_line_count();
        let total_vis = self.total_visual_rows();
        let vis_row = ((screen_pos.y - clip_rect.top() + scroll_y) / row_height)
            .floor()
            .max(0.0) as usize;
        let vis_row = vis_row.min(total_vis.saturating_sub(1));
        let (line, seg_idx) = self.wrap_layout.visual_row_to_line(vis_row, line_count);
        let local_x = (screen_pos.x - clip_rect.left() - TEXT_LEFT_PAD + scroll_x).max(0.0);
        let seg_start_vis = wrap_width.map_or(0, |w| seg_idx * w);
        let col = if let Some(entry) = self.galley_cache.get(&line) {
            if let Some(galley) = entry.segments.get(&seg_idx) {
                let col_in_seg = galley
                    .cursor_from_pos(vec2(local_x, row_height * 0.5))
                    .index;
                // Clamp to `entry.vis_len` so clicks on a synthetic unwrapped truncation
                // suffix cannot jump the caret into hidden columns on tab-free lines.
                let vis = (seg_start_vis + col_in_seg).min(entry.vis_len);
                entry.tab_map.as_ref().map_or(vis, |m| m.vis_to_raw(vis))
            } else {
                let char_w = ui.fonts_mut(|f| f.glyph_width(font_id, 'M')).max(4.0);
                let est = (local_x / char_w).round() as usize;
                let vis = (seg_start_vis + wrap_width.map_or(est, |w| est.min(w)))
                    .min(entry.vis_len);
                entry.tab_map.as_ref().map_or(vis, |m| m.vis_to_raw(vis))
            }
        } else {
            let char_w = ui.fonts_mut(|f| f.glyph_width(font_id, 'M')).max(4.0);
            let est = (local_x / char_w).round() as usize;
            let vis = seg_start_vis + wrap_width.map_or(est, |w| est.min(w));
            let b = self.buf.borrow();
            line_vis_to_raw_col(&b, line, vis, self.wrap_layout.tab_width)
        };
        self.buf.clamp_pos(Pos { line, col })
    }

    fn copy_selection(&self, ctx: &egui::Context) {
        if let Some((a, b)) = self.selection() {
            ctx.copy_text(self.buf.borrow().slice_range(a, b));
        }
    }

    fn cut_selection(&mut self, ctx: &egui::Context) -> bool {
        if !self.is_editable() {
            return false;
        }
        if let Some((a, b)) = self.selection() {
            self.ime_preedit = None;
            ctx.copy_text(self.buf.borrow().slice_range(a, b));
            self.delete_selection();
            return true;
        }
        false
    }

    fn paste_text(&mut self, text: &str) -> bool {
        if !self.is_editable() {
            return false;
        }
        self.ime_preedit = None;
        let normalized = self.buf.borrow().normalize_text_eols(text);
        self.insert_text(&normalized, EditGroup::Discrete)
    }

    fn caret_context_menu_anchor(
        &self,
        ui: &Ui,
        clip_rect: Rect,
        scroll_x: f32,
        scroll_y: f32,
        row_height: f32,
        view_opts: EditorViewOptions,
    ) -> Pos2 {
        let line_count = self.buf.editor_line_count();
        let line = self.cursor.line.min(line_count.saturating_sub(1));
        let wrap_width = view_opts.active_wrap_width();
        let (seg_idx, x_local) = if let Some(entry) = self.galley_cache.get(&line) {
            let cursor_vis = entry.raw_to_vis(self.cursor.col).min(entry.vis_len);
            let (seg, col_in_seg) = vis_col_to_segment(cursor_vis, entry.vis_len, wrap_width);
            let x = entry
                .segments
                .get(&seg)
                .map(|g| clip_rect.left() + TEXT_LEFT_PAD - scroll_x + seg_col_to_x(g, col_in_seg))
                .unwrap_or(clip_rect.left() + 24.0);
            (seg, x)
        } else {
            (0, clip_rect.left() + 24.0)
        };
        let vis_row = self.wrap_layout.line_to_visual_start(line, line_count) + seg_idx;
        let y_local = clip_rect.top()
            + (vis_row as f64 * row_height as f64 - scroll_y as f64) as f32
            + row_height;
        let max_x = (clip_rect.right() - 4.0).max(clip_rect.left() + 4.0);
        let max_y = (clip_rect.bottom() - 4.0).max(clip_rect.top() + 4.0);
        let clamped_local = Pos2::new(
            x_local.clamp(clip_rect.left() + 4.0, max_x),
            y_local.clamp(clip_rect.top() + 4.0, max_y),
        );
        let to_global = ui
            .ctx()
            .layer_transform_to_global(ui.layer_id())
            .unwrap_or_default();
        to_global * clamped_local
    }

    fn show_context_menu(
        &self,
        menu: &mut crate::context_menu::ContextMenuUi<'_>,
        menu_state: EditorContextMenuState,
    ) -> Option<PendingContextAction> {
        let mut action = None;
        let has_selection = self.selection().is_some();
        let editable = self.is_editable();
        let has_path = self.effective_path().is_some();

        let mut item = |menu: &mut crate::context_menu::ContextMenuUi<'_>,
                        enabled: bool,
                        label: &str,
                        shortcut: Option<&str>,
                        act: PendingContextAction| {
            let mut btn = Button::new(label);
            if let Some(sc) = shortcut {
                btn = btn.shortcut_text(sc);
            }
            if menu.add_button(enabled, btn, None, None) {
                action = Some(act);
            }
        };

        item(menu, menu_state.can_undo, "Undo", Some("Ctrl+Z"), PendingContextAction::Undo);
        item(menu, menu_state.can_redo, "Redo", Some("Ctrl+Shift+Z"), PendingContextAction::Redo);
        menu.separator();
        item(menu, editable && has_selection, "Cut", Some("Ctrl+X"), PendingContextAction::Cut);
        item(menu, !self.loading && has_selection, "Copy", Some("Ctrl+C"), PendingContextAction::Copy);
        item(menu, editable, "Paste", Some("Ctrl+V"), PendingContextAction::Paste);
        menu.separator();
        item(menu, has_path, "Copy File Name", None, PendingContextAction::CopyFileName);
        item(menu, has_path, "Copy File Full Path", None, PendingContextAction::CopyFullPath);

        action
    }

    fn apply_context_action(
        &mut self,
        ui: &Ui,
        action: PendingContextAction,
        out: &mut PaneRenderOutput,
    ) -> bool {
        match action {
            PendingContextAction::Undo => {
                out.context_action = Some(EditorContextAction::Undo);
            }
            PendingContextAction::Redo => {
                out.context_action = Some(EditorContextAction::Redo);
            }
            PendingContextAction::Cut => {
                if self.cut_selection(ui.ctx()) {
                    out.edited = true;
                }
            }
            PendingContextAction::Copy => {
                self.copy_selection(ui.ctx());
            }
            PendingContextAction::Paste => {
                if self.is_editable() {
                    // eframe's native backend queues ActionRequested::Paste after
                    // handle_viewport_output and drains it on the following frame, so
                    // keep repainting briefly until Event::Paste arrives.
                    self.pending_paste_frames = 3;
                    ui.ctx().send_viewport_cmd(ViewportCommand::RequestPaste);
                    ui.ctx().request_repaint();
                    return true;
                }
            }
            PendingContextAction::CopyFileName => {
                if let Some(name) = self.file_name_for_copy() {
                    ui.ctx().copy_text(name.clone());
                    out.context_action = Some(EditorContextAction::CopiedFileName(name));
                }
            }
            PendingContextAction::CopyFullPath => {
                if let Some(path) = self.full_path_for_copy() {
                    ui.ctx().copy_text(path.clone());
                    out.context_action = Some(EditorContextAction::CopiedFullPath(path));
                }
            }
        }
        false
    }

    fn consume_paste_events(&mut self, ui: &Ui, out: &mut PaneRenderOutput) -> bool {
        let events = ui.input(|i| i.events.clone());
        let mut pasted = false;
        for event in events {
            if let Event::Paste(text) = event {
                if self.paste_text(&text) {
                    out.edited = true;
                    pasted = true;
                }
            }
        }
        pasted
    }

    fn handle_keyboard(
        &mut self,
        ui: &Ui,
        row_height: f32,
        viewport_height: f32,
        cur_scroll_y: f32,
        view_opts: EditorViewOptions,
        out: &mut PaneRenderOutput,
    ) -> bool {
        let had_preedit = self.ime_preedit.is_some();
        let (frame_has_preedit, frame_has_commit, frame_has_any_ime) = ui.input(|i| {
            let mut has_preedit = false;
            let mut has_commit = false;
            let mut has_any = false;
            for event in &i.events {
                match event {
                    Event::Ime(egui::ImeEvent::Preedit(text)) => {
                        has_any = true;
                        if text.chars().any(|c| !c.is_control()) {
                            has_preedit = true;
                        }
                    }
                    Event::Ime(egui::ImeEvent::Commit(_)) => {
                        has_any = true;
                        has_commit = true;
                    }
                    Event::Ime(egui::ImeEvent::Disabled) => {
                        has_any = true;
                    }
                    _ => {}
                }
            }
            (has_preedit, has_commit, has_any)
        });
        // Suppress editing/navigation keys and companion text on any frame carrying active IME
        // composition, commit, or cancel events so leaked backend keystrokes cannot mutate the
        // buffer or move the cursor underneath the IME. Plain `Event::Text` on frames without IME
        // events still clears a stale preedit and inserts normally.
        let suppress_ime_keys =
            self.is_editable() && (had_preedit || frame_has_preedit || frame_has_commit);
        let suppress_ime_text = self.is_editable()
            && (frame_has_preedit || frame_has_commit || (had_preedit && frame_has_any_ime));

        // Consume Alt+W before reading raw events so any companion Event::Text("w")
        // emitted by the platform is stripped instead of replacing the selected word.
        if !suppress_ime_keys
            && ui
                .input_mut(|i| crate::consume_exact_binding(i, &[(Modifiers::ALT, Key::W, ())]))
                .is_some()
        {
            self.select_current_word();
        }
        let events = ui.input(|i| i.events.clone());
        let mut page_base_scroll = cur_scroll_y;
        let mut pasted = false;
        for event in events {
            match event {
                Event::Text(text) if self.is_editable() => {
                    if suppress_ime_text {
                        continue;
                    }
                    self.ime_preedit = None;
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        let group = if clean.chars().count() == 1
                            && clean.chars().all(|c| c.is_alphanumeric() || c == '_')
                            && self.selection().is_none()
                        {
                            EditGroup::InsertWord
                        } else {
                            EditGroup::Discrete
                        };
                        out.edited |= self.insert_text(&clean, group);
                    }
                }
                Event::Ime(egui::ImeEvent::Preedit(text)) if self.is_editable() => {
                    let clean = sanitize_ime_preedit(&text);
                    if !clean.is_empty() {
                        self.pending_scroll_to_cursor = true;
                        self.ime_preedit = Some(clean);
                    } else {
                        self.ime_preedit = None;
                    }
                }
                Event::Ime(egui::ImeEvent::Commit(text)) if self.is_editable() => {
                    self.ime_preedit = None;
                    let clean: String = text
                        .chars()
                        .filter(|&c| !c.is_control() || c == '\n' || c == '\r' || c == '\t')
                        .collect();
                    if !clean.is_empty() {
                        let normalized = self.buf.borrow().normalize_text_eols(&clean);
                        out.edited |= self.insert_text(&normalized, EditGroup::Discrete);
                    }
                }
                Event::Ime(egui::ImeEvent::Disabled) => {
                    self.ime_preedit = None;
                }
                Event::Ime(egui::ImeEvent::Enabled) => {}
                Event::Paste(text) if self.is_editable() => {
                    if self.paste_text(&text) {
                        out.edited = true;
                        pasted = true;
                    }
                }
                Event::Copy => {
                    self.copy_selection(ui.ctx());
                }
                Event::Cut if self.is_editable() => {
                    if self.cut_selection(ui.ctx()) {
                        out.edited = true;
                    }
                }
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if !suppress_ime_keys => self.handle_key_press(
                    key,
                    modifiers,
                    row_height,
                    viewport_height,
                    &mut page_base_scroll,
                    view_opts,
                    out,
                ),
                _ => {}
            }
        }
        pasted
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_key_press(
        &mut self,
        key: Key,
        mods: Modifiers,
        row_height: f32,
        viewport_height: f32,
        page_base_scroll: &mut f32,
        view_opts: EditorViewOptions,
        out: &mut PaneRenderOutput,
    ) {
        let cmd = mods.command;
        if mods.alt {
            return;
        }
        if cmd {
            if self.handle_command_key(key, mods, out) {
                return;
            }
            if !matches!(
                key,
                Key::ArrowLeft
                    | Key::ArrowRight
                    | Key::Home
                    | Key::End
                    | Key::Backspace
                    | Key::Delete
            ) {
                return;
            }
        }

        match key {
            Key::ArrowLeft => {
                let target = if cmd {
                    self.buf.borrow().prev_word_pos(self.cursor)
                } else if !mods.shift {
                    if let Some((start, _)) = self.selection() {
                        start
                    } else {
                        self.step_left()
                    }
                } else {
                    self.step_left()
                };
                self.move_cursor(target, mods.shift, true);
            }
            Key::ArrowRight => {
                let target = if cmd {
                    self.buf.borrow().next_word_pos(self.cursor)
                } else if !mods.shift {
                    if let Some((_, end)) = self.selection() {
                        end
                    } else {
                        self.step_right()
                    }
                } else {
                    self.step_right()
                };
                self.move_cursor(target, mods.shift, true);
            }
            Key::ArrowUp => self.move_vertical(-1, mods.shift),
            Key::ArrowDown => self.move_vertical(1, mods.shift),
            Key::PageUp => {
                self.move_page(-1, row_height, viewport_height, page_base_scroll, mods.shift)
            }
            Key::PageDown => {
                self.move_page(1, row_height, viewport_height, page_base_scroll, mods.shift)
            }
            Key::Home => {
                let target = if cmd {
                    Pos::default()
                } else {
                    Pos {
                        line: self.cursor.line,
                        col: 0,
                    }
                };
                self.move_cursor(target, mods.shift, true);
            }
            Key::End => {
                let target = if cmd {
                    self.buf.borrow().end_pos()
                } else {
                    Pos {
                        line: self.cursor.line,
                        col: self.buf.borrow().line_len_chars(self.cursor.line),
                    }
                };
                self.move_cursor(target, mods.shift, true);
            }
            Key::Enter if self.is_editable() => {
                let eol = {
                    let b = self.buf.borrow();
                    let (start, end) = match self.selection() {
                        Some((a, b_pos)) => (b.pos_to_char(a), b.pos_to_char(b_pos)),
                        None => {
                            let c = b.pos_to_char(self.cursor);
                            (c, c)
                        }
                    };
                    b.eol_for_boundary(start, end)
                };
                out.edited |= self.insert_text(eol, EditGroup::Discrete);
            }
            Key::Tab if self.is_editable() => {
                if mods.shift {
                    out.edited |= self.indent_selection(false, view_opts);
                } else if self.selection().is_some() {
                    out.edited |= self.indent_selection(true, view_opts);
                } else if view_opts.insert_spaces_for_tabs {
                    let tab_width = view_opts.effective_tab_width();
                    let (vis_col, _) = {
                        let b = self.buf.borrow();
                        line_raw_to_vis_col(&b, self.cursor.line, self.cursor.col, tab_width)
                    };
                    let spaces = tab_advance(vis_col, tab_width);
                    out.edited |= self.insert_text(&" ".repeat(spaces), EditGroup::Discrete);
                } else {
                    out.edited |= self.insert_text("\t", EditGroup::Discrete);
                }
            }
            Key::Backspace if self.is_editable() => {
                out.edited |= self.backspace(cmd);
            }
            Key::Delete if self.is_editable() => {
                out.edited |= self.delete_forward(cmd);
            }
            _ => {}
        }
    }

    fn handle_command_key(&mut self, key: Key, _mods: Modifiers, _out: &mut PaneRenderOutput) -> bool {
        match key {
            Key::A => {
                self.anchor = Some(Pos::default());
                self.cursor = self.buf.borrow().end_pos();
            }
            _ => return false,
        }
        true
    }

    fn select_current_word(&mut self) {
        let (start, end) = self.buf.borrow().select_word_bounds_at(self.cursor);
        if start != end {
            self.anchor = Some(start);
            self.cursor = end;
            self.desired_col = None;
            self.pending_scroll_to_cursor = true;
        }
    }

    fn indent_selection(&mut self, indent: bool, view_opts: EditorViewOptions) -> bool {
        let Some((cursor, anchor)) = self.buf.borrow_mut().indent_lines(
            self.cursor,
            self.anchor,
            indent,
            view_opts.insert_spaces_for_tabs,
            view_opts.effective_tab_width(),
        ) else {
            return false;
        };
        self.cursor = cursor;
        self.anchor = anchor;
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync_current(&b);
        }
        self.desired_col = None;
        self.ime_preedit = None;
        self.pending_scroll_to_cursor = true;
        self.finish_local_edit();
        true
    }

    fn insert_text(&mut self, text: &str, group: EditGroup) -> bool {
        self.ime_preedit = None;
        self.prepare_for_edit();
        let (changed, next_cursor) = {
            let mut b = self.buf.borrow_mut();
            let (start, end) = match self.selection() {
                Some((a, b_pos)) => (b.pos_to_char(a), b.pos_to_char(b_pos)),
                None => {
                    let c = b.pos_to_char(self.cursor);
                    (c, c)
                }
            };
            let prev_rev = b.revision();
            let next_cursor = b.replace_chars(start..end, text, self.cursor, self.anchor, group);
            (b.revision() != prev_rev, next_cursor)
        };
        self.cursor = next_cursor;
        if changed {
            {
                let b = self.buf.borrow();
                self.wrap_layout.sync_current(&b);
            }
            self.finish_local_edit();
        }
        self.anchor = None;
        self.desired_col = None;
        self.pending_scroll_to_cursor = true;
        changed
    }

    fn delete_selection(&mut self) {
        if let Some((a, b_pos)) = self.selection() {
            self.prepare_for_edit();
            self.cursor = {
                let mut b = self.buf.borrow_mut();
                let range = b.pos_to_char(a)..b.pos_to_char(b_pos);
                b.replace_chars(range, "", self.cursor, self.anchor, EditGroup::Discrete)
            };
            {
                let b = self.buf.borrow();
                self.wrap_layout.sync_current(&b);
            }
            self.anchor = None;
            self.desired_col = None;
            self.ime_preedit = None;
            self.pending_scroll_to_cursor = true;
            self.finish_local_edit();
        }
    }

    fn backspace(&mut self, by_word: bool) -> bool {
        self.ime_preedit = None;
        if self.selection().is_some() {
            self.delete_selection();
            return true;
        }
        self.prepare_for_edit();
        let next_cursor = {
            let mut b = self.buf.borrow_mut();
            let end = b.pos_to_char(self.cursor);
            if end == 0 {
                return false;
            }
            let start = if by_word {
                b.pos_to_char(b.prev_word_pos(self.cursor))
            } else if end >= 2
                && b.rope().char(end - 1) == '\n'
                && b.rope().char(end - 2) == '\r'
            {
                end - 2
            } else {
                end - 1
            };
            let group = if by_word {
                EditGroup::Discrete
            } else {
                EditGroup::DeleteBack
            };
            b.replace_chars(start..end, "", self.cursor, self.anchor, group)
        };
        self.cursor = next_cursor;
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync_current(&b);
        }
        self.anchor = None;
        self.desired_col = None;
        self.pending_scroll_to_cursor = true;
        self.finish_local_edit();
        true
    }

    fn delete_forward(&mut self, by_word: bool) -> bool {
        self.ime_preedit = None;
        if self.selection().is_some() {
            self.delete_selection();
            return true;
        }
        self.prepare_for_edit();
        let next_cursor = {
            let mut b = self.buf.borrow_mut();
            let start = b.pos_to_char(self.cursor);
            let len = b.rope().len_chars();
            if start >= len {
                return false;
            }
            let end = if by_word {
                b.pos_to_char(b.next_word_pos(self.cursor))
            } else if start + 1 < len
                && b.rope().char(start) == '\r'
                && b.rope().char(start + 1) == '\n'
            {
                start + 2
            } else {
                start + 1
            };
            let group = if by_word {
                EditGroup::Discrete
            } else {
                EditGroup::DeleteForward
            };
            b.replace_chars(start..end, "", self.cursor, self.anchor, group)
        };
        self.cursor = next_cursor;
        {
            let b = self.buf.borrow();
            self.wrap_layout.sync_current(&b);
        }
        self.anchor = None;
        self.desired_col = None;
        self.pending_scroll_to_cursor = true;
        self.finish_local_edit();
        true
    }

    fn step_left(&self) -> Pos {
        if self.cursor.col > 0 {
            Pos {
                line: self.cursor.line,
                col: self.cursor.col - 1,
            }
        } else if self.cursor.line > 0 {
            let prev_line = self.cursor.line - 1;
            Pos {
                line: prev_line,
                col: self.buf.borrow().line_len_chars(prev_line),
            }
        } else {
            Pos::default()
        }
    }

    fn step_right(&self) -> Pos {
        let b = self.buf.borrow();
        let line_len = b.line_len_chars(self.cursor.line);
        if self.cursor.col < line_len {
            Pos {
                line: self.cursor.line,
                col: self.cursor.col + 1,
            }
        } else if self.cursor.line + 1 < b.editor_line_count() {
            Pos {
                line: self.cursor.line + 1,
                col: 0,
            }
        } else {
            self.cursor
        }
    }

    fn cursor_visual_location(&self, wrap_width: Option<usize>) -> (usize, usize, usize) {
        let b = self.buf.borrow();
        let line = self
            .cursor
            .line
            .min(b.editor_line_count().saturating_sub(1));
        let (vis_col, vis_len) =
            line_raw_to_vis_col(&b, line, self.cursor.col, self.wrap_layout.tab_width);
        let (seg_idx, col_in_seg) = vis_col_to_segment(vis_col, vis_len, wrap_width);
        let vis_row = self.wrap_layout.line_to_visual_start(line, b.editor_line_count()) + seg_idx;
        (vis_row, seg_idx, col_in_seg)
    }

    fn pos_for_visual_row(
        &self,
        target_vis_row: usize,
        want_col_in_seg: usize,
        moving_down: bool,
    ) -> Pos {
        let b = self.buf.borrow();
        let line_count = b.editor_line_count();
        let (line, seg_idx) = self.wrap_layout.visual_row_to_line(target_vis_row, line_count);
        let tab_width = self.wrap_layout.tab_width;
        match self.wrap_layout.wrap_width {
            None => Pos {
                line,
                col: line_vis_to_raw_col(&b, line, want_col_in_seg, tab_width),
            },
            Some(width) => {
                let vis_len = line_visual_len(&b, line, tab_width);
                let num_segs = vis_len.max(1).div_ceil(width);
                let seg_start = seg_idx * width;
                let max_vis = if seg_idx + 1 < num_segs {
                    seg_start + width - 1
                } else {
                    vis_len
                };
                let target_vis = (seg_start + want_col_in_seg).min(max_vis);
                let mut col = line_vis_to_raw_col(&b, line, target_vis, tab_width);
                // Advance past a tab starting before this continuation segment when
                // moving downward, or when the next character still sits on this
                // segment, so upward movement escapes tabs spanning whole segments
                // without skipping reachable continuation segments.
                if seg_idx > 0 {
                    let (actual_vis, _) = line_raw_to_vis_col(&b, line, col, tab_width);
                    if actual_vis < seg_start {
                        let next_col = (col + 1).min(b.line_len_chars(line));
                        let next_in_seg = moving_down || {
                            let (next_vis, _) =
                                line_raw_to_vis_col(&b, line, next_col, tab_width);
                            vis_col_to_segment(next_vis, vis_len, Some(width)).0 == seg_idx
                        };
                        if next_in_seg {
                            col = next_col;
                        }
                    }
                }
                Pos { line, col }
            }
        }
    }

    fn move_page(
        &mut self,
        direction: isize,
        row_height: f32,
        viewport_height: f32,
        base_scroll_y: &mut f32,
        extend_selection: bool,
    ) {
        let page_rows = (viewport_height / row_height).floor().max(1.0) as usize;
        let total_vis = self.total_visual_rows();
        let max_vis = total_vis.saturating_sub(1);
        let max_y = (total_vis as f32 * row_height - viewport_height).max(0.0);
        let delta_px = direction as f32 * page_rows as f32 * row_height;
        let prev_scroll = *base_scroll_y;
        let new_scroll = (prev_scroll + delta_px).clamp(0.0, max_y);
        *base_scroll_y = new_scroll;

        let wrap_width = self.wrap_layout.wrap_width;
        let (cur_vis_row, _, cur_col_in_seg) = self.cursor_visual_location(wrap_width);
        let cur_first = (prev_scroll / row_height).floor().max(0.0) as usize;
        let want_col = self.desired_col.unwrap_or(cur_col_in_seg);
        let cursor_in_view = cur_vis_row >= cur_first && cur_vis_row <= cur_first + page_rows;
        let target_vis_row = if cursor_in_view {
            (cur_vis_row as isize + direction * page_rows as isize).clamp(0, max_vis as isize) as usize
        } else {
            ((new_scroll / row_height).floor().max(0.0) as usize).min(max_vis)
        };
        let target = self.pos_for_visual_row(target_vis_row, want_col, direction > 0);
        self.move_cursor(target, extend_selection, false);
        self.desired_col = Some(want_col);
        self.set_scroll_y(new_scroll);
        self.pending_scroll_to_cursor = false;
    }

    fn move_vertical(&mut self, delta: isize, extend_selection: bool) {
        let wrap_width = self.wrap_layout.wrap_width;
        let (cur_vis_row, _, cur_col_in_seg) = self.cursor_visual_location(wrap_width);
        let want_col = self.desired_col.unwrap_or(cur_col_in_seg);
        let max_vis = self.total_visual_rows().saturating_sub(1) as isize;
        let next_vis_row = (cur_vis_row as isize + delta).clamp(0, max_vis) as usize;
        let target = self.pos_for_visual_row(next_vis_row, want_col, delta > 0);
        self.move_cursor(target, extend_selection, false);
        self.desired_col = Some(want_col);
    }

    fn move_cursor(&mut self, target: Pos, extend_selection: bool, reset_desired: bool) {
        if extend_selection {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = self.buf.clamp_pos(target);
        if reset_desired {
            self.desired_col = None;
        }
        self.pending_scroll_to_cursor = true;
    }

    fn ensure_estimated_max_cols(&mut self, tab_width: usize) {
        let b = self.buf.borrow();
        self.estimated_max_cols =
            estimate_unwrapped_max_cols(&b, INITIAL_WIDTH_SAMPLE_LINES, tab_width).max(40);
        self.estimated_max_cols_tab_width = Some(tab_width);
    }

    fn ensure_cursor_visible(
        &mut self,
        row_height: f32,
        viewport_height: f32,
        viewport_width: f32,
        char_w: f32,
        wrap_width: Option<usize>,
    ) {
        let clamped_line = self
            .cursor
            .line
            .min(self.buf.editor_line_count().saturating_sub(1));
        let cache_valid = self.cache_epoch.revision == self.buf.content_version()
            && self.cache_epoch.wrap_width == wrap_width
            && self.cache_epoch.tab_width == self.wrap_layout.tab_width;
        let cached_entry = cache_valid
            .then(|| self.galley_cache.get(&clamped_line))
            .flatten();
        let (vis_row, cursor_x) = if wrap_width.is_none() {
            // Avoid cloning or scanning past the shaped unwrapped prefix on huge
            // tabbed or multi-byte lines; use the cached layout when present and
            // fall back to a dual byte/column-bounded chunk scan on cache miss.
            let cursor_x = cached_entry
                .and_then(|entry| {
                    let clamped = entry.raw_to_vis(self.cursor.col).min(entry.vis_len);
                    entry
                        .segments
                        .get(&0)
                        .map(|galley| seg_col_to_x(galley, clamped))
                })
                .unwrap_or_else(|| {
                    let b = self.buf.borrow();
                    let (vis_col, _) = unwrapped_raw_to_vis_bounded(
                        &b,
                        clamped_line,
                        self.cursor.col,
                        self.wrap_layout.tab_width,
                    );
                    vis_col as f32 * char_w
                });
            (clamped_line, cursor_x)
        } else {
            let (vis_row, seg_idx, col_in_seg) = self.cursor_visual_location(wrap_width);
            let cursor_x = cached_entry
                .and_then(|entry| {
                    entry
                        .segments
                        .get(&seg_idx)
                        .map(|galley| seg_col_to_x(galley, col_in_seg))
                })
                .unwrap_or(col_in_seg as f32 * char_w);
            (vis_row, cursor_x)
        };
        let top = vis_row as f32 * row_height;
        let bottom = top + row_height;
        if top < self.scroll_y {
            self.set_scroll_y(top);
        } else if bottom > self.scroll_y + viewport_height {
            self.set_scroll_y(bottom - viewport_height);
        }
        let margin = char_w * 4.0;
        if cursor_x < self.scroll_x {
            self.set_scroll_x((cursor_x - margin).max(0.0));
        } else if cursor_x + TEXT_LEFT_PAD + margin > self.scroll_x + viewport_width {
            self.set_scroll_x(cursor_x + TEXT_LEFT_PAD + margin - viewport_width);
        }
    }

    fn search_span_for_row(&self, row: usize) -> Option<Range<usize>> {
        let (start, end) = self.search_match?;
        if row != start.line || row != end.line {
            return None;
        }
        let b = self.buf.borrow();
        let rope = b.rope();
        if row >= rope.len_lines() {
            return None;
        }
        let max_col = b.line_len_chars(row);
        let slice = rope.line(row);
        let b0 = slice.char_to_byte(start.col.min(max_col));
        let b1 = slice.char_to_byte(end.col.min(max_col));
        (b0 < b1).then_some(b0..b1)
    }
}

