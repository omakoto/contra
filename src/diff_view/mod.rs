use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use eframe::egui::{
    self, vec2, Align, Button, ComboBox, CursorIcon, FontId, Id, Key, Layout, Pos2, Rect,
    RichText, Sense, Stroke, TextEdit, Ui, Window,
};

use crate::diff_engine::{
    compute_inline_diff_checked, map_line_across_chunks, visible_chunk_indices, ChunkKind,
    DiffAlgorithmChoice, DiffChunk, DiffOptions, DiffWorker, DiffWorkerEvent, MoveDetectionMode,
    WhitespaceMode,
};
use crate::editor_pane::{
    drain_undo_redo_shortcuts, editor_row_height, gutter_width_for_lines, pane_width_for_wrap_cols,
    wrap_cols_for_pane_width,
    EditorContextAction, EditorContextMenuState, EditorPane, EditorViewOptions, PaneRenderOutput,
};
use crate::external_editor::ExternalEditorConfig;
use crate::filters::{CompiledTextFilters, TextFilterRule};
use crate::git_vcs::{format_byte_size, LfsCancelToken, LfsPointer};
use crate::markdown_view::{
    is_markdown_path, is_markdown_syntax_name, show_markdown, MarkdownCache, MarkdownScrollState,
};
use crate::settings::{DiffPaneSplits, FileDiffSettings, DEFAULT_DIFF_PANE_SPLITS};
use crate::shared_buf::{BufferRegistry, FileKey, SharedBuffer};
use crate::syntax::{CompiledFiletypeMappings, FiletypeMappingRule, SyntaxSelection};
use crate::text_buf::{next_history_order, DiskStamp, LoadOutcome, TextBuffer};
use crate::theme::{ChunkVisual, Palette, ThemeId};

mod bars;
mod link_map;
mod loader;
mod presentation;

#[cfg(test)]
mod tests;

pub use bars::DiffAppearance;
use bars::{
    compute_diff_layout, drag_pane_split, effective_pane_splits, pane_area_width,
    pane_header_height, format_size_with_bytes, pane_side_name, parse_goto_line_spec,
    poll_tab_shortcut, show_appearance_controls, show_pane_header, show_toolbar_combo,
    show_wrap_toolbar_combo, ToolbarStatusPrimary,
};
use link_map::{
    chunk_y_span, clamp_offscreen_move_span, draw_bezier_ribbon, for_each_visible_chunk,
    layout_side_buttons, link_chunk_visual, move_band_tooltip, paint_move_jump_button,
    paint_side_hunk_buttons, rasterize_diffmap, CachedDiffMap, SideButtonCursor, LINK_MAP_WIDTH,
};
pub(crate) use loader::{prefetch_file_load, PrefetchedFileLoad};
use loader::{detect_buffer_lfs_info, spawn_file_loader, LfsLoadMode, LoadJob, LoadedPane, PaneLfsState};
pub use loader::{PaneSource, PaneSpec};
use presentation::{
    action_panes_for_chunk_shortcut, chunk_at_line, conflict_nav_clusters, default_focused_pane,
    inline_cache_key_for_chunk, map_scroll_anchor, scroll_anchor_bias, DiffPresentation,
    MAX_INLINE_CACHE,
};

const EDIT_DIFF_DEBOUNCE: Duration = Duration::from_millis(120);
const TEXT_FILTER_WARNING_MSG: &str =
    "A text filter exceeded the regex backtrack limit and was skipped.";

struct SaveConflictEntry {
    pane_idx: usize,
    headline: String,
    path_str: String,
}

enum FileDiffModal {
    Reload,
    SaveConflict {
        entries: Vec<SaveConflictEntry>,
    },
    SaveAsOverwriteDirty {
        pane_idx: usize,
        target: PathBuf,
    },
    FetchLfs {
        pane_idx: usize,
        pane_label: String,
        pointer: LfsPointer,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HunkAction {
    Replace { pair: usize, chunk: usize, left_to_right: bool },
    CopyUp { pair: usize, chunk: usize, left_to_right: bool },
    CopyDown { pair: usize, chunk: usize, left_to_right: bool },
    Delete { pair: usize, chunk: usize, left_side: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkShortcut {
    PushLeft,
    PushRight,
    PullLeft,
    PullRight,
    CopyLeftUp,
    CopyRightUp,
    CopyLeftDown,
    CopyRightDown,
    Delete,
}

#[derive(Clone, Copy)]
enum TabShortcut {
    Find,
    Replace,
    FindNext(bool),
    GotoLine,
    Save,
    SaveAs,
    SaveAll,
    OpenExternal,
    StopAction,
    Refresh,
    StepChange(i32),
    StepConflict(i32),
    StepPane(isize),
    Chunk(ChunkShortcut),
    ToggleOverviewMap,
    SwapPanes,
    ToggleMarkdownPreview,
}

/// Minimum number of text columns each editor pane keeps visible when the bars
/// between panes are dragged.
const MIN_PANE_TEXT_COLS: usize = 8;

/// In-progress drag of one of the bars between panes. The splits live here until
/// the drag ends so settings are written once per drag rather than every frame.
struct SplitDrag {
    bar: usize,
    /// Pointer x minus the bar's left edge when the drag started, so the bar does
    /// not jump to center itself under the pointer.
    grab_offset: f32,
    splits: Vec<f32>,
}

/// Font-derived measurements shared by the pane-width calculations.
struct PaneTextMetrics {
    char_w: f32,
    max_gutter: f32,
    scrollbar_reserve: f32,
}

pub struct FileDiffTab {
    id: Id,
    title: String,
    buffer_registry: BufferRegistry,
    panes: Vec<EditorPane>,
    sources: Vec<Option<PaneSource>>,
    has_loaded: Vec<bool>,
    /// Per-pane `(is_reload, confirmed_discard)` flags for in-flight loader
    /// jobs so overlapping `reload_jobs` batches preserve exact reload semantics.
    in_flight_loads: Vec<Option<(bool, bool)>>,
    lfs_states: Vec<PaneLfsState>,
    loader_rx: Option<Receiver<Vec<LoadedPane>>>,
    loader_cancel: Option<Arc<LfsCancelToken>>,
    loader_fetching_lfs: bool,
    save_as_rx: Option<(usize, Receiver<Option<PathBuf>>)>,
    diff_worker: DiffWorker,
    options: DiffOptions,
    compiled_text_filters: CompiledTextFilters,
    filetype_mappings: CompiledFiletypeMappings,
    syntax_selection: SyntaxSelection,
    lock_scroll: bool,
    show_overview_map: bool,
    view: DiffPresentation,
    next_generation: u64,
    min_generation: u64,
    diff_revisions: Vec<u64>,
    requested_diff_revisions: Vec<u64>,
    diff_options_applied: DiffOptions,
    diff_elapsed_ms: f32,
    diff_pending: bool,
    diffmap_cache: [CachedDiffMap; 2],
    /// Minimum `undo_order` required for this tab's Redo to apply an entry;
    /// raised after a fresh edit in this tab so sibling panes' older undone
    /// entries are not redone without destructively clearing shared redo stacks.
    redo_floor_order: u64,
    focused_pane: usize,
    needs_focus: bool,
    last_scroll_y: Vec<f32>,
    last_scroll_x: Vec<f32>,
    last_row_height: f32,
    last_viewport_h: f32,
    last_wrap_width: Vec<Option<usize>>,
    layout_initialized: bool,
    ui_toolbar_open: bool,
    find_open: bool,
    find_replace_mode: bool,
    find_focus_pending: bool,
    replace_focus_pending: bool,
    find_input_focused: bool,
    find_query: String,
    replace_query: String,
    find_case_sensitive: bool,
    find_not_found: bool,
    goto_open: bool,
    goto_focus_pending: bool,
    goto_input_focused: bool,
    goto_input: String,
    goto_invalid: bool,
    status_message: Option<String>,
    status_toast: crate::status_ui::StatusToastTracker,
    text_filter_warning_shown: bool,
    pending_modal: Option<FileDiffModal>,
    pending_jump_first: bool,
    paths_rebound: bool,
    editor_context_menu_open: bool,
    split_drag: Option<SplitDrag>,
    pane_markdown_preview: Vec<bool>,
    /// Stable per-pane ScrollArea salt IDs carried across `Alt+\` pane swaps.
    pane_markdown_scroll_ids: Vec<usize>,
    /// Per-pane keyboard scroll state for rendered Markdown preview panes.
    pane_markdown_scroll_states: Vec<MarkdownScrollState>,
    /// Cached full-buffer strings for Markdown preview panes, keyed by `buf.content_version()`.
    pane_markdown_text_cache: Vec<(u64, String)>,
    /// Dirty shared document IDs detached by Save As or failed reloads, drained
    /// by `ContraApp` so orphaned dirty buffers are evicted when no editable tab
    /// still references them.
    detached_dirty_docs: Vec<u64>,
}

impl Drop for FileDiffTab {
    fn drop(&mut self) {
        if let Some(cancel) = &self.loader_cancel {
            cancel.cancel();
        }
    }
}

/// Settings-derived initialization parameters for a `FileDiffTab`.
pub(crate) struct FileDiffConfig<'a> {
    pub(crate) prefs: &'a FileDiffSettings,
    pub(crate) trim_blank_lines: bool,
    pub(crate) text_filters: Vec<TextFilterRule>,
    pub(crate) filetype_mappings: &'a [FiletypeMappingRule],
    pub(crate) theme_id: ThemeId,
    pub(crate) buffer_registry: BufferRegistry,
}

impl FileDiffTab {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: &egui::Context,
        id_seed: u64,
        title: String,
        specs: Vec<PaneSpec>,
        prefs: &FileDiffSettings,
        trim_blank_lines: bool,
        text_filters: Vec<TextFilterRule>,
        filetype_mappings: &[FiletypeMappingRule],
        theme_id: ThemeId,
    ) -> Self {
        Self::new_with_prefetched(
            ctx,
            id_seed,
            title,
            specs,
            None,
            FileDiffConfig {
                prefs,
                trim_blank_lines,
                text_filters,
                filetype_mappings,
                theme_id,
                buffer_registry: BufferRegistry::new(),
            },
        )
    }

    pub(crate) fn new_with_prefetched(
        ctx: &egui::Context,
        id_seed: u64,
        title: String,
        specs: Vec<PaneSpec>,
        prefetched_load: Option<PrefetchedFileLoad>,
        config: FileDiffConfig<'_>,
    ) -> Self {
        let FileDiffConfig {
            prefs,
            trim_blank_lines,
            text_filters,
            filetype_mappings,
            theme_id,
            buffer_registry,
        } = config;
        let pane_count = specs.len();
        let compiled_filetype_mappings = CompiledFiletypeMappings::compile(filetype_mappings);
        let mut panes = Vec::with_capacity(pane_count);
        let mut sources = Vec::with_capacity(pane_count);
        let mut has_loaded = Vec::with_capacity(pane_count);
        let mut lfs_states = vec![PaneLfsState::default(); pane_count];
        let mut file_jobs = Vec::new();

        let has_prefetched = prefetched_load.is_some();
        let mut any_reused_shared_file = false;
        for (index, spec) in specs.into_iter().enumerate() {
            let initial_ro = matches!(
                spec.source,
                PaneSource::GitBlob { .. } | PaneSource::Empty { read_only: true, .. }
            );
            let mut pane = EditorPane::new(
                spec.label,
                spec.path.clone(),
                spec.save_path,
                initial_ro,
                &compiled_filetype_mappings,
                theme_id,
            );
            match spec.source {
                PaneSource::File(file_path) => {
                    let is_shareable = pane.path.as_ref() == pane.save_path.as_ref()
                        && pane.path.is_some();
                    if !has_prefetched && is_shareable {
                        if let Some(shared) = buffer_registry.get_by_path(&file_path) {
                            any_reused_shared_file = true;
                            pane.pane_read_only = false;
                            pane.pane_notice = None;
                            pane.attach_shared(
                                shared,
                                Some(&file_path),
                                &compiled_filetype_mappings,
                            );
                            if !pane.read_only
                                && matches!(pane.disk_stamp(), DiskStamp::Present(_))
                            {
                                lfs_states[index].info =
                                    detect_buffer_lfs_info(&file_path, &pane.buf.borrow());
                            }
                            sources.push(Some(PaneSource::File(file_path)));
                            has_loaded.push(true);
                            panes.push(pane);
                            continue;
                        }
                    }
                    pane.loading = true;
                    let src = PaneSource::File(file_path);
                    if !has_prefetched {
                        file_jobs.push(LoadJob {
                            index,
                            source: src.clone(),
                            lfs_mode: LfsLoadMode::DetectOnly,
                            is_reload: false,
                            confirmed_discard: false,
                        });
                    }
                    sources.push(Some(src));
                    has_loaded.push(false);
                }
                src @ PaneSource::GitBlob { .. } => {
                    if let PaneSource::GitBlob { syntax_hint, .. } = &src {
                        pane.set_syntax_hint(Some(syntax_hint.clone()));
                    }
                    pane.loading = true;
                    if !has_prefetched {
                        file_jobs.push(LoadJob {
                            index,
                            source: src.clone(),
                            lfs_mode: LfsLoadMode::DetectOnly,
                            is_reload: false,
                            confirmed_discard: false,
                        });
                    }
                    sources.push(Some(src));
                    has_loaded.push(false);
                }
                PaneSource::Empty { notice, read_only } => {
                    pane.pane_read_only = read_only;
                    pane.read_only = read_only;
                    let is_shareable = !read_only
                        && pane.path.is_some()
                        && pane.path.as_ref() == pane.save_path.as_ref();
                    if is_shareable {
                        let file_path = pane.path.clone().unwrap();
                        let key = FileKey::from_path(&file_path);
                        let shared = buffer_registry.register_or_adopt(
                            key,
                            LoadOutcome {
                                buffer: TextBuffer::new(),
                                notice,
                                read_only: false,
                                disk_stamp: DiskStamp::from_path(&file_path),
                            },
                        );
                        pane.pane_notice = None;
                        pane.attach_shared(
                            shared,
                            Some(&file_path),
                            &compiled_filetype_mappings,
                        );
                    } else {
                        pane.pane_notice = notice.clone();
                        pane.notice = notice;
                        if !read_only {
                            if let Some(save_p) = &pane.save_path {
                                pane.set_disk_stamp(DiskStamp::from_path(save_p));
                            }
                        }
                    }
                    sources.push(spec.reload_source);
                    has_loaded.push(true);
                }
            }
            panes.push(pane);
        }

        let (loader_rx, loader_cancel) = if let Some(prefetched) = prefetched_load {
            (Some(prefetched.rx), Some(prefetched.cancel))
        } else if file_jobs.is_empty() {
            (None, None)
        } else {
            let (rx, cancel) = spawn_file_loader(ctx.clone(), file_jobs);
            (Some(rx), Some(cancel))
        };

        let compiled_text_filters = CompiledTextFilters::compile(&text_filters);
        let options = DiffOptions {
            algorithm: prefs.algorithm,
            move_detection: prefs.move_detection,
            whitespace_mode: prefs.ignore_whitespace,
            trim_blank_lines,
            text_filters,
        };
        let in_flight_loads = panes
            .iter()
            .map(|p| p.loading.then_some((false, false)))
            .collect();
        let focused_pane = default_focused_pane(&panes);
        let mut tab = Self {
            id: Id::new(("file_diff_tab", id_seed)),
            title,
            buffer_registry,
            panes,
            sources,
            has_loaded,
            in_flight_loads,
            lfs_states,
            loader_rx,
            loader_cancel,
            loader_fetching_lfs: false,
            save_as_rx: None,
            diff_worker: DiffWorker::new(ctx.clone()),
            options: options.clone(),
            compiled_text_filters,
            filetype_mappings: compiled_filetype_mappings,
            syntax_selection: SyntaxSelection::Auto,
            lock_scroll: prefs.lock_scroll,
            show_overview_map: true,
            view: DiffPresentation {
                pairs: vec![Vec::new(); pane_count.saturating_sub(1)],
                conflict_count: 0,
                inline_cache: HashMap::new(),
                nav_items: Vec::new(),
                active_nav: None,
                hovered_move: None,
                show_inline: prefs.show_inline,
                applied_generation: 0,
            },
            next_generation: 1,
            min_generation: 1,
            diff_revisions: vec![0; pane_count],
            requested_diff_revisions: vec![0; pane_count],
            diff_options_applied: options,
            diff_elapsed_ms: 0.0,
            diff_pending: false,
            diffmap_cache: [CachedDiffMap::default(), CachedDiffMap::default()],
            redo_floor_order: 0,
            focused_pane,
            needs_focus: true,
            last_scroll_y: vec![0.0; pane_count],
            last_scroll_x: vec![0.0; pane_count],
            last_row_height: 17.0,
            last_viewport_h: 400.0,
            last_wrap_width: Vec::new(),
            layout_initialized: false,
            ui_toolbar_open: false,
            find_open: false,
            find_replace_mode: false,
            find_focus_pending: false,
            replace_focus_pending: false,
            find_input_focused: false,
            find_query: String::new(),
            replace_query: String::new(),
            find_case_sensitive: prefs.find_case_sensitive,
            find_not_found: false,
            goto_open: false,
            goto_focus_pending: false,
            goto_input_focused: false,
            goto_input: String::new(),
            goto_invalid: false,
            status_message: None,
            status_toast: crate::status_ui::StatusToastTracker::default(),
            text_filter_warning_shown: false,
            pending_modal: None,
            pending_jump_first: false,
            paths_rebound: false,
            editor_context_menu_open: false,
            split_drag: None,
            pane_markdown_preview: vec![false; pane_count],
            pane_markdown_scroll_ids: (0..pane_count).collect(),
            pane_markdown_scroll_states: (0..pane_count)
                .map(|_| MarkdownScrollState::default())
                .collect(),
            pane_markdown_text_cache: vec![(u64::MAX, String::new()); pane_count],
            detached_dirty_docs: Vec::new(),
        };
        if !tab.is_loading() {
            if any_reused_shared_file {
                tab.pending_jump_first = true;
            }
            tab.schedule_diff(Duration::ZERO);
        }
        tab
    }

    pub fn title(&self) -> String {
        if self.has_unsaved_changes() {
            format!("*{}", self.title)
        } else {
            self.title.clone()
        }
    }

    pub fn set_whitespace_mode(&mut self, mode: WhitespaceMode) {
        if self.options.whitespace_mode != mode {
            self.options.whitespace_mode = mode;
            if !self.is_loading() {
                self.schedule_diff(Duration::ZERO);
            }
        }
    }

    pub fn set_text_filter_options(
        &mut self,
        trim_blank_lines: bool,
        text_filters: Vec<TextFilterRule>,
    ) {
        if self.options.trim_blank_lines != trim_blank_lines
            || self.options.text_filters != text_filters
        {
            self.options.trim_blank_lines = trim_blank_lines;
            self.compiled_text_filters = CompiledTextFilters::compile(&text_filters);
            self.options.text_filters = text_filters;
            self.text_filter_warning_shown = false;
            if !self.is_loading() {
                self.schedule_diff(EDIT_DIFF_DEBOUNCE);
            }
        }
    }

    pub fn set_filetype_mappings(&mut self, rules: &[FiletypeMappingRule]) {
        self.filetype_mappings = CompiledFiletypeMappings::compile(rules);
        for pane in &mut self.panes {
            pane.refresh_syntax_target(&self.filetype_mappings);
        }
    }

    pub fn set_syntax_selection(&mut self, selection: SyntaxSelection) {
        self.syntax_selection = selection;
        for pane in &mut self.panes {
            pane.set_syntax_selection(selection);
        }
    }

    pub fn has_unsaved_changes(&self) -> bool {
        self.panes.iter().any(|p| p.buf.is_dirty())
    }

    /// Document IDs of panes in this tab that currently hold unsaved edits.
    pub fn dirty_doc_ids(&self) -> Vec<u64> {
        let mut ids = Vec::new();
        for pane in &self.panes {
            if pane.buf.is_dirty() {
                let id = pane.buf.doc_id();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    /// Document IDs of writable panes in this tab that can save edits to disk.
    pub fn editable_doc_ids(&self) -> Vec<u64> {
        let mut ids = Vec::new();
        for pane in &self.panes {
            if !pane.is_read_only() && pane.save_path.is_some() {
                let id = pane.buf.doc_id();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    pub fn take_detached_dirty_docs(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.detached_dirty_docs)
    }

    pub fn has_active_ime_preedit(&self) -> bool {
        self.panes.iter().any(EditorPane::has_ime_preedit)
    }

    pub fn has_modal_open(&self) -> bool {
        self.pending_modal.is_some()
    }

    pub fn request_focus(&mut self) {
        self.needs_focus = true;
    }

    pub fn is_loading(&self) -> bool {
        self.loader_rx.is_some()
    }

    fn diff_stale(&self) -> bool {
        self.is_loading()
            || self.diff_pending
            || self.view.applied_generation < self.min_generation
            || self.diff_options_applied != self.options
            || self
                .panes
                .iter()
                .zip(&self.diff_revisions)
                .any(|(p, &rev)| p.buf.content_version() != rev)
    }

    fn current_revisions(&self) -> Vec<u64> {
        self.panes.iter().map(|p| p.buf.content_version()).collect()
    }

    fn schedule_diff(&mut self, debounce: Duration) {
        if self.is_loading() {
            return;
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        let ropes = self.panes.iter().map(|p| p.buf.rope()).collect();
        let revisions = self.current_revisions();
        self.requested_diff_revisions = revisions.clone();
        self.diff_pending = true;
        self.diff_worker
            .request(generation, ropes, revisions, self.options.clone(), debounce);
    }

    /// Synchronizes all panes with any edits, saves, or reloads made to their
    /// shared buffers from other tabs or sibling panes. Returns `true` when at
    /// least one pane's text content changed externally.
    fn sync_shared_panes(&mut self) -> bool {
        let mut any_content_changed = false;
        for idx in 0..self.panes.len() {
            let sync = self.panes[idx].sync_from_shared(Some(&self.filetype_mappings));
            if sync.content_changed {
                any_content_changed = true;
            }
            if sync.doc_replaced {
                self.pane_markdown_text_cache[idx] = (u64::MAX, String::new());
            }
            if (sync.doc_replaced || sync.meta_changed) && !self.lfs_states[idx].showing_content {
                self.lfs_states[idx].info = match self.sources.get(idx) {
                    Some(Some(PaneSource::File(source_path)))
                        if !self.panes[idx].is_read_only()
                            && self.panes[idx].save_path.as_deref()
                                == Some(source_path.as_path())
                            && matches!(self.panes[idx].disk_stamp(), DiskStamp::Present(_)) =>
                    {
                        detect_buffer_lfs_info(source_path, &self.panes[idx].buf.borrow())
                    }
                    _ => None,
                };
            }
        }
        any_content_changed
    }

    fn clear_diff_state(&mut self) {
        self.min_generation = self.next_generation;
        self.next_generation += 1;
        for chunks in &mut self.view.pairs {
            chunks.clear();
        }
        self.view.inline_cache.clear();
        self.view.nav_items.clear();
        self.view.active_nav = None;
        self.view.hovered_move = None;
        self.view.applied_generation = 0;
        self.diffmap_cache = [CachedDiffMap::default(), CachedDiffMap::default()];
    }

    fn request_reload(&mut self, ctx: &egui::Context) {
        if self.save_as_rx.is_some() {
            self.set_status_message("Close the Save As dialog before reloading.");
            return;
        }
        if !self.sources.iter().any(Option::is_some) {
            return;
        }
        if self.has_unsaved_changes() {
            self.pending_modal = Some(FileDiffModal::Reload);
            ctx.request_repaint();
            return;
        }
        self.reload_files_with_confirm(ctx, false);
    }

    fn reload_files(&mut self, ctx: &egui::Context) {
        self.reload_files_with_confirm(ctx, true);
    }

    fn reload_files_with_confirm(&mut self, ctx: &egui::Context, confirmed_discard: bool) {
        if self.has_any_markdown_pane() || self.any_markdown_preview() {
            ctx.forget_all_images();
        }
        let jobs: Vec<LoadJob> = self
            .sources
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                s.clone().map(|source| LoadJob {
                    index: i,
                    source,
                    lfs_mode: if self.lfs_states[i].showing_content
                        && self.lfs_states[i].requested_content
                    {
                        LfsLoadMode::ResolveCache
                    } else {
                        LfsLoadMode::DetectOnly
                    },
                    is_reload: true,
                    confirmed_discard,
                })
            })
            .collect();
        self.reload_jobs(ctx, jobs, "Reloading files...");
    }

    fn reload_conflict_panes(&mut self, ctx: &egui::Context, pane_indices: &[usize]) {
        // Reload from `save_path` first so `--output` panes load the externally modified
        // output file instead of silently reloading the original input file.
        let jobs: Vec<LoadJob> = pane_indices
            .iter()
            .copied()
            .filter_map(|i| {
                let pane = self.panes.get(i)?;
                let existing_source = self.sources.get(i).and_then(Option::clone);
                let (source, lfs_mode) = if let Some(save_p) = pane.save_path.clone() {
                    let matches_source = matches!(
                        &existing_source,
                        Some(PaneSource::File(src_p)) if src_p == &save_p
                    );
                    let mode = if matches_source {
                        LfsLoadMode::DetectOnly
                    } else {
                        LfsLoadMode::Disabled
                    };
                    (PaneSource::File(save_p), mode)
                } else {
                    (existing_source?, LfsLoadMode::DetectOnly)
                };
                Some(LoadJob {
                    index: i,
                    source,
                    lfs_mode,
                    is_reload: true,
                    confirmed_discard: true,
                })
            })
            .collect();
        self.reload_jobs(ctx, jobs, "Reloading files...");
    }

    fn toggle_pane_lfs_content(&mut self, ctx: &egui::Context, pane_idx: usize, show_content: bool) {
        if self.save_as_rx.is_some() {
            self.set_status_message("Close the Save As dialog before toggling LFS content.");
            return;
        }
        if self.loader_fetching_lfs {
            return;
        }
        let Some(pane) = self.panes.get(pane_idx) else {
            return;
        };
        if pane.loading || pane.buf.is_dirty() || self.lfs_states[pane_idx].info.is_none() {
            return;
        }
        let Some(source) = self.sources.get(pane_idx).and_then(Option::clone) else {
            return;
        };
        self.lfs_states[pane_idx].requested_content = show_content;
        let status = if show_content {
            "Loading LFS content..."
        } else {
            "Reloading LFS pointer..."
        };
        self.reload_jobs(
            ctx,
            vec![LoadJob {
                index: pane_idx,
                source,
                lfs_mode: if show_content {
                    LfsLoadMode::ResolveCachePrompt
                } else {
                    LfsLoadMode::DetectOnly
                },
                is_reload: false,
                confirmed_discard: false,
            }],
            status,
        );
    }

    fn start_fetch_lfs(&mut self, ctx: &egui::Context, pane_idx: usize, pointer: LfsPointer) {
        if self.save_as_rx.is_some() {
            self.set_status_message("Close the Save As dialog before fetching LFS content.");
            return;
        }
        let Some(pane) = self.panes.get(pane_idx) else {
            return;
        };
        if pane.loading || pane.buf.is_dirty() || self.lfs_states[pane_idx].info.is_none() {
            return;
        }
        let Some(source) = self.sources.get(pane_idx).and_then(Option::clone) else {
            return;
        };
        self.reload_jobs(
            ctx,
            vec![LoadJob {
                index: pane_idx,
                source,
                lfs_mode: LfsLoadMode::FetchAndResolve(pointer),
                is_reload: false,
                confirmed_discard: false,
            }],
            "",
        );
    }

    fn refresh_pane_lfs_after_save(&mut self, pane_idx: usize) {
        let Some(pane) = self.panes.get(pane_idx) else {
            return;
        };
        let info = match self.sources.get(pane_idx) {
            Some(Some(PaneSource::File(source_path)))
                if pane.save_path.as_deref() == Some(source_path.as_path()) =>
            {
                detect_buffer_lfs_info(source_path, &pane.buf.borrow())
            }
            // When saving to a separate `--output` target, the buffer no longer reflects
            // `sources[pane_idx]`, so clear any stale LFS toggle state for that source.
            _ => None,
        };
        self.lfs_states[pane_idx] = PaneLfsState {
            info,
            showing_content: false,
            requested_content: false,
            content_loaded: false,
            in_flight_mode: None,
        };
    }

    fn reload_jobs(&mut self, ctx: &egui::Context, mut jobs: Vec<LoadJob>, status: &str) {
        if self.save_as_rx.is_some() {
            self.set_status_message("Close the Save As dialog before reloading.");
            return;
        }
        // If another load is already in flight, include any other loading panes in the
        // new batch so replacing `loader_rx` can never strand a pane in `loading = true`.
        if self.is_loading() {
            for (i, pane) in self.panes.iter_mut().enumerate() {
                if pane.loading && !jobs.iter().any(|job| job.index == i) {
                    if let Some(source) = self.sources.get(i).and_then(Option::clone) {
                        let lfs_mode = self.lfs_states[i].in_flight_mode.clone().unwrap_or(
                            if self.lfs_states[i].requested_content {
                                LfsLoadMode::ResolveCache
                            } else {
                                LfsLoadMode::DetectOnly
                            },
                        );
                        let (is_reload, confirmed_discard) =
                            self.in_flight_loads[i].unwrap_or((false, false));
                        jobs.push(LoadJob {
                            index: i,
                            source,
                            lfs_mode,
                            is_reload,
                            confirmed_discard,
                        });
                    } else {
                        pane.loading = false;
                        self.in_flight_loads[i] = None;
                        self.lfs_states[i].requested_content = self.lfs_states[i].showing_content;
                        self.lfs_states[i].in_flight_mode = None;
                    }
                }
            }
        }
        if jobs.is_empty() {
            return;
        }
        if matches!(self.pending_modal, Some(FileDiffModal::FetchLfs { .. })) {
            self.pending_modal = None;
        }
        if let Some(prev_cancel) = self.loader_cancel.take() {
            prev_cancel.cancel();
        }
        self.clear_diff_state();
        let active_fetch_size = jobs
            .iter()
            .find_map(|job| job.lfs_mode.fetch_pointer().map(|p| p.size));
        self.loader_fetching_lfs = active_fetch_size.is_some();
        for job in &jobs {
            self.panes[job.index].loading = true;
            self.in_flight_loads[job.index] = Some((job.is_reload, job.confirmed_discard));
            self.lfs_states[job.index].requested_content = job.lfs_mode.resolves_lfs();
            self.lfs_states[job.index].in_flight_mode = Some(job.lfs_mode.clone());
        }
        let (rx, cancel) = spawn_file_loader(ctx.clone(), jobs);
        self.loader_rx = Some(rx);
        self.loader_cancel = Some(cancel);
        self.set_status_message(match active_fetch_size {
            Some(size) => format!(
                "Fetching LFS object ({})... (Esc to cancel)",
                format_byte_size(size)
            ),
            None => status.into(),
        });
    }

    fn build_save_conflict_entries(&self, pane_indices: &[usize]) -> Vec<SaveConflictEntry> {
        pane_indices
            .iter()
            .filter_map(|&idx| self.panes.get(idx).map(|p| (idx, p)))
            .map(|(pane_idx, pane)| {
                let path_str = pane
                    .save_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| pane.label.clone());
                let reason = match pane.disk_stamp() {
                    DiskStamp::Missing => "created on disk since opening",
                    DiskStamp::Present(_) => {
                        if pane
                            .save_path
                            .as_ref()
                            .is_some_and(|p| matches!(DiskStamp::from_path(p), DiskStamp::Missing))
                        {
                            "deleted on disk since opening"
                        } else {
                            "modified on disk since opening"
                        }
                    }
                    DiskStamp::Untracked => "changed on disk",
                };
                SaveConflictEntry {
                    pane_idx,
                    headline: format!("{} ({reason})", pane.label),
                    path_str,
                }
            })
            .collect()
    }

    pub fn show_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
        let Some(modal) = self.pending_modal.take() else {
            return;
        };
        let esc_pressed = ctx.input_mut(crate::escape_shortcut_pressed);
        match modal {
            FileDiffModal::Reload => {
                self.show_reload_confirm_modal(ctx, palette, esc_pressed);
            }
            FileDiffModal::SaveConflict { entries } => {
                self.show_save_conflict_modal(ctx, palette, entries, esc_pressed);
            }
            FileDiffModal::SaveAsOverwriteDirty { pane_idx, target } => {
                self.show_save_as_overwrite_dirty_modal(ctx, palette, pane_idx, target, esc_pressed);
            }
            FileDiffModal::FetchLfs {
                pane_idx,
                pane_label,
                pointer,
            } => {
                self.show_fetch_lfs_modal(ctx, palette, pane_idx, pane_label, pointer, esc_pressed);
            }
        }
    }

    fn show_reload_confirm_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        esc_pressed: bool,
    ) {
        if !self.has_unsaved_changes() {
            self.needs_focus = true;
            ctx.request_repaint();
            return;
        }
        let dirty_names: Vec<&str> = self
            .panes
            .iter()
            .filter(|p| p.buf.is_dirty())
            .map(|p| p.label.as_str())
            .collect();
        let mut open = true;
        let mut confirm = false;
        let mut cancel = false;
        Window::new("Reload Files")
            .id(self.id.with("confirm_reload"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label("Discard unsaved edits and reload from disk?");
                if !dirty_names.is_empty() {
                    ui.label(
                        RichText::new(format!("Modified: {}", dirty_names.join(", ")))
                            .small()
                            .color(palette.muted),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Discard & Reload").clicked() {
                        confirm = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            self.reload_files(ctx);
            self.needs_focus = true;
            ctx.request_repaint();
        } else if cancel || !open || esc_pressed {
            self.needs_focus = true;
            ctx.request_repaint();
        } else {
            self.pending_modal = Some(FileDiffModal::Reload);
        }
    }

    fn show_save_conflict_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        mut entries: Vec<SaveConflictEntry>,
        esc_pressed: bool,
    ) {
        // Re-validate each conflicted entry so resolving the file in another
        // viewport automatically dismisses this stale modal instead of
        // overwriting or discarding newer edits. Keep clean panes eligible
        // because `Ctrl+S` (`save_focused`) can open a conflict modal on a
        // clean pane whose on-disk file changed externally.
        entries.retain(|entry| {
            self.panes
                .get(entry.pane_idx)
                .is_some_and(EditorPane::has_external_disk_change)
        });
        if entries.is_empty() {
            self.needs_focus = true;
            ctx.request_repaint();
            return;
        }
        let mut open = true;
        let mut overwrite = false;
        let mut reload = false;
        let mut cancel = false;
        Window::new("File Changed on Disk")
            .id(self.id.with("confirm_save_conflict"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                let prompt = if entries.len() == 1 {
                    "The file has changed on disk since it was loaded in contra. Overwriting will discard the external changes."
                } else {
                    "One or more files have changed on disk since they were loaded in contra. Overwriting will discard the external changes."
                };
                ui.label(prompt);
                for entry in &entries {
                    ui.label(RichText::new(&entry.headline).strong());
                    ui.label(RichText::new(&entry.path_str).small().color(palette.muted));
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Overwrite").clicked() {
                        overwrite = true;
                    }
                    if ui.button("Reload from Disk").clicked() {
                        reload = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if overwrite {
            let mut saved_indices = Vec::new();
            let mut errors = Vec::new();
            for entry in &entries {
                if let Some(pane) = self.panes.get_mut(entry.pane_idx) {
                    match pane.save() {
                        Ok(()) => saved_indices.push(entry.pane_idx),
                        Err(err) => errors.push(err),
                    }
                }
            }
            for &idx in &saved_indices {
                self.refresh_pane_lfs_after_save(idx);
            }
            let saved = saved_indices.len();
            self.set_status_message(if !errors.is_empty() {
                errors.join("; ")
            } else if saved == 1 {
                format!("Saved {}", self.panes[saved_indices[0]].label)
            } else {
                format!("Saved {saved} file(s).")
            });
            self.needs_focus = true;
            ctx.request_repaint();
        } else if reload {
            let pane_indices: Vec<usize> = entries.iter().map(|e| e.pane_idx).collect();
            self.reload_conflict_panes(ctx, &pane_indices);
            self.needs_focus = true;
            ctx.request_repaint();
        } else if cancel || !open || esc_pressed {
            self.needs_focus = true;
            ctx.request_repaint();
        } else {
            self.pending_modal = Some(FileDiffModal::SaveConflict { entries });
        }
    }

    fn show_save_as_overwrite_dirty_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        pane_idx: usize,
        target: PathBuf,
        esc_pressed: bool,
    ) {
        let mut open = true;
        let mut overwrite = false;
        let mut cancel = false;
        let target_name = crate::path_display_name(&target);
        let target_display = target.display().to_string();
        Window::new("Overwrite Unsaved Open File?")
            .id(self.id.with("confirm_save_as_dirty"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Another open tab has unsaved edits to \"{target_name}\"."
                ));
                ui.label("Overwriting it will discard those unsaved edits.");
                ui.label(RichText::new(&target_display).small().color(palette.muted));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Overwrite").clicked() {
                        overwrite = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if overwrite {
            self.apply_save_as_confirmed(pane_idx, target);
            self.needs_focus = true;
            ctx.request_repaint();
        } else if cancel || !open || esc_pressed {
            self.needs_focus = true;
            ctx.request_repaint();
        } else {
            self.pending_modal = Some(FileDiffModal::SaveAsOverwriteDirty { pane_idx, target });
        }
    }

    fn show_fetch_lfs_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        pane_idx: usize,
        pane_label: String,
        pointer: LfsPointer,
        esc_pressed: bool,
    ) {
        let mut open = true;
        let mut fetch = false;
        let mut cancel = false;
        Window::new("Fetch Git LFS Object")
            .id(self.id.with("confirm_fetch_lfs"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!(
                    "The Git LFS object for \"{pane_label}\" is not in the local cache."
                ));
                ui.label(
                    RichText::new(format!(
                        "OID: sha256:{}...  |  Size: {}",
                        pointer.short_oid(),
                        format_size_with_bytes(pointer.size),
                    ))
                    .small()
                    .color(palette.muted),
                );
                ui.add_space(4.0);
                ui.label("Fetch this object from the remote repository now?");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Fetch").clicked() {
                        fetch = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if fetch {
            self.start_fetch_lfs(ctx, pane_idx, pointer);
            self.needs_focus = true;
            ctx.request_repaint();
        } else if cancel || !open || esc_pressed {
            self.needs_focus = true;
            ctx.request_repaint();
        } else {
            self.pending_modal = Some(FileDiffModal::FetchLfs {
                pane_idx,
                pane_label,
                pointer,
            });
        }
    }

    fn apply_loaded_pane(
        &mut self,
        item: LoadedPane,
        any_bound_worktree: &mut bool,
        fetch_prompt: &mut Option<(usize, String, LfsPointer)>,
        all_prompt_only: &mut bool,
    ) {
        let idx = item.index;
        let prev_dirty_doc = self.panes[idx]
            .buf
            .is_dirty()
            .then(|| self.panes[idx].buf.doc_id());
        let pane = &mut self.panes[idx];
        pane.loading = false;
        self.has_loaded[idx] = true;
        self.in_flight_loads[idx] = None;
        if item.prompt_fetch_lfs {
            if fetch_prompt.is_none() {
                if let Some(info) = &item.lfs_info {
                    *fetch_prompt = Some((idx, pane.label.clone(), info.pointer.clone()));
                }
            }
        } else {
            *all_prompt_only = false;
        }
        let showing_lfs = item.lfs_info.is_some() && item.resolved_lfs;
        self.lfs_states[idx] = PaneLfsState {
            info: item.lfs_info,
            showing_content: showing_lfs,
            requested_content: showing_lfs,
            content_loaded: showing_lfs && item.lfs_content_loaded,
            in_flight_mode: None,
        };
        match item.outcome {
            Ok(mut outcome) => {
                let mut still_absent_file = false;
                if let Some(wt_path) = item.bound_worktree {
                    if pane.save_path.is_none() {
                        pane.label.push_str(" (Worktree)");
                    }
                    pane.path = Some(wt_path.clone());
                    pane.save_path = Some(wt_path.clone());
                    self.sources[idx] = Some(PaneSource::File(wt_path));
                    *any_bound_worktree = true;
                } else if pane.path.is_none() {
                    if let Some(PaneSource::File(file_path)) =
                        self.sources.get(idx).and_then(Option::as_ref)
                    {
                        if matches!(outcome.disk_stamp, DiskStamp::Missing) {
                            still_absent_file = true;
                        } else {
                            if let Some(stripped) = pane.label.strip_suffix(" (absent)") {
                                pane.label = stripped.to_owned();
                            }
                            pane.path = Some(file_path.clone());
                            pane.save_path = Some(file_path.clone());
                        }
                    }
                }
                let shareable_path = if !still_absent_file
                    && !showing_lfs
                    && !item.force_read_only
                    && pane.path.is_some()
                    && pane.path == pane.save_path
                {
                    pane.path.clone()
                } else {
                    None
                };
                if let Some(file_path) = shareable_path {
                    // Preserve pane-local LFS fetch/cache failure notices on this
                    // pane without leaking them into other tabs sharing the pointer.
                    let lfs_failure_notice = (self.lfs_states[idx].info.is_some() && !showing_lfs)
                        .then(|| outcome.notice.take())
                        .flatten();
                    let key = FileKey::from_path(&file_path);
                    // Only replace an existing shared buffer on reload when this pane was
                    // already attached to that exact file key AND either the user confirmed
                    // discarding unsaved edits or the buffer is still clean (preventing a
                    // race where another viewport dirtied the buffer while loading).
                    let already_attached = pane.buf.file_key().as_ref() == Some(&key);
                    let existing_is_dirty = self
                        .buffer_registry
                        .get(&key)
                        .is_some_and(|buf| buf.is_dirty());
                    let replace_shared = item.is_reload
                        && already_attached
                        && (item.confirmed_discard || !existing_is_dirty);
                    let shared = if replace_shared {
                        self.buffer_registry.register_or_replace(key, outcome)
                    } else {
                        self.buffer_registry.register_or_adopt(key, outcome)
                    };
                    pane.pane_read_only = false;
                    pane.pane_notice = lfs_failure_notice;
                    pane.attach_shared(shared, item.syntax_hint.as_ref(), &self.filetype_mappings);
                    if !replace_shared {
                        self.lfs_states[idx].info = if !pane.read_only
                            && matches!(pane.disk_stamp(), DiskStamp::Present(_))
                        {
                            detect_buffer_lfs_info(&file_path, &pane.buf.borrow())
                        } else {
                            None
                        };
                    }
                } else {
                    pane.pane_read_only = still_absent_file || item.force_read_only;
                    pane.pane_notice = if still_absent_file {
                        Some("File only exists on the other side.".into())
                    } else {
                        None
                    };
                    if still_absent_file {
                        outcome.disk_stamp = DiskStamp::Untracked;
                        outcome.notice = None;
                    } else if pane.save_path.as_ref() != pane.path.as_ref() {
                        outcome.disk_stamp = pane
                            .save_path
                            .as_ref()
                            .map(|p| DiskStamp::from_path(p))
                            .unwrap_or(DiskStamp::Untracked);
                    }
                    let standalone = SharedBuffer::from_load_outcome(outcome, None);
                    pane.attach_shared(
                        standalone,
                        item.syntax_hint.as_ref(),
                        &self.filetype_mappings,
                    );
                }
            }
            Err(err) => {
                pane.pane_read_only = true;
                pane.pane_notice = Some(err);
                let standalone = SharedBuffer::from_load_outcome(
                    LoadOutcome {
                        buffer: TextBuffer::new(),
                        notice: None,
                        read_only: true,
                        disk_stamp: DiskStamp::Untracked,
                    },
                    None,
                );
                pane.attach_shared(
                    standalone,
                    item.syntax_hint.as_ref(),
                    &self.filetype_mappings,
                );
            }
        }
        pane.set_syntax_selection(self.syntax_selection);
        self.pane_markdown_text_cache[idx] = (u64::MAX, String::new());
        if let Some(old_id) = prev_dirty_doc {
            if old_id != self.panes[idx].buf.doc_id() {
                self.detached_dirty_docs.push(old_id);
            }
        }
    }

    fn poll_background(&mut self) {
        if let Some(rx) = &self.loader_rx {
            match rx.try_recv() {
                Ok(loaded) => {
                    self.loader_rx = None;
                    self.loader_cancel = None;
                    self.loader_fetching_lfs = false;
                    let mut any_bound_worktree = false;
                    let mut fetch_prompt: Option<(usize, String, LfsPointer)> = None;
                    let mut all_prompt_only = !loaded.is_empty();
                    for item in loaded {
                        self.apply_loaded_pane(
                            item,
                            &mut any_bound_worktree,
                            &mut fetch_prompt,
                            &mut all_prompt_only,
                        );
                    }
                    if any_bound_worktree
                        && self.panes.len() == 2
                        && self.panes[self.focused_pane].is_read_only()
                    {
                        if let Some(editable_idx) =
                            self.panes.iter().rposition(|p| !p.is_read_only())
                        {
                            self.focused_pane = editable_idx;
                            self.needs_focus = true;
                        }
                    }
                    if let Some((pane_idx, pane_label, pointer)) = fetch_prompt {
                        if self.pending_modal.is_none() {
                            self.pending_modal = Some(FileDiffModal::FetchLfs {
                                pane_idx,
                                pane_label,
                                pointer,
                            });
                        }
                    }
                    self.status_message = None;
                    if !all_prompt_only {
                        self.pending_jump_first = true;
                    }
                    self.schedule_diff(Duration::ZERO);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.loader_rx = None;
                    self.loader_cancel = None;
                    self.loader_fetching_lfs = false;
                    for (i, (pane, lfs)) in self.panes.iter_mut().zip(&mut self.lfs_states).enumerate() {
                        pane.loading = false;
                        self.in_flight_loads[i] = None;
                        lfs.requested_content = lfs.showing_content;
                        lfs.in_flight_mode = None;
                        if !self.has_loaded[i] {
                            pane.pane_read_only = true;
                            pane.read_only = true;
                            pane.notice = Some(
                                "Background file loader terminated unexpectedly; press Reload (Ctrl+R) to load."
                                    .into(),
                            );
                        }
                    }
                    self.set_status_message("Background file loader terminated unexpectedly.");
                }
            }
        }

        if let Some((pane_idx, rx)) = &self.save_as_rx {
            let pane_idx = *pane_idx;
            match rx.try_recv() {
                Ok(picked) => {
                    self.save_as_rx = None;
                    if let Some(target) = picked {
                        self.apply_save_as(pane_idx, target);
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.save_as_rx = None;
                }
            }
        }

        match self.diff_worker.poll_latest() {
            Some(DiffWorkerEvent::Result(result)) => {
                if result.generation < self.min_generation {
                    return;
                }
                let expected_revs = self.current_revisions();
                self.view.applied_generation = result.generation;
                self.diff_revisions = result.revisions;
                self.diff_options_applied = result.options;
                self.view.pairs = result.pairs;
                self.view.conflict_count = result.three_way_conflict_count;
                self.diff_elapsed_ms = result.elapsed_ms;
                self.view.inline_cache.clear();
                self.view.hovered_move = None;
                self.view.rebuild_nav_items(self.panes.len() == 3);
                self.diff_pending =
                    self.diff_revisions != expected_revs || self.diff_options_applied != self.options;
                if result.text_filter_warning && !self.text_filter_warning_shown {
                    self.text_filter_warning_shown = true;
                    self.set_status_message(TEXT_FILTER_WARNING_MSG);
                }
                if self.pending_jump_first && !self.diff_pending && self.layout_initialized {
                    self.pending_jump_first = false;
                    if !self.view.nav_items.is_empty() {
                        self.jump_to_nav(0);
                    }
                }
            }
            Some(DiffWorkerEvent::Failed { generation, message })
                if generation.is_none_or(|g| g + 1 >= self.next_generation) =>
            {
                self.diff_pending = false;
                self.pending_jump_first = false;
                self.set_status_message(message);
            }
            Some(DiffWorkerEvent::Failed { .. }) | None => {}
        }
    }

    fn conflict_count(&self) -> usize {
        if self.panes.len() != 3 || self.view.pairs.len() < 2 {
            return 0;
        }
        self.view.conflict_count
    }

    fn step_nav(&mut self, delta: i32) {
        if self.view.nav_items.is_empty() {
            return;
        }
        let len = self.view.nav_items.len() as isize;
        let next = match self.view.active_nav {
            Some(cur) => (cur as isize + delta as isize).rem_euclid(len) as usize,
            None if delta >= 0 => 0,
            None => (len - 1) as usize,
        };
        self.jump_to_nav(next);
    }

    fn jump_pane(&mut self, pane_idx: usize, line: usize) {
        self.jump_pane_to_pos(pane_idx, line, 0);
    }

    fn jump_pane_to_pos(&mut self, pane_idx: usize, line: usize, col: usize) {
        self.panes[pane_idx].move_cursor_to_pos(line, col);
        let clamped_line = self.panes[pane_idx].cursor.line;
        self.panes[pane_idx].scroll_line_into_view(
            clamped_line,
            self.last_row_height,
            self.last_viewport_h,
        );
    }

    fn bar_input_focused(&self) -> bool {
        self.find_input_focused || self.goto_input_focused
    }

    fn open_goto_line_bar(&mut self) {
        self.goto_open = true;
        self.goto_focus_pending = true;
        self.goto_invalid = false;
        self.goto_input.clear();
    }

    fn close_goto_line_bar(&mut self) {
        self.goto_open = false;
        self.goto_focus_pending = false;
        self.goto_input_focused = false;
        self.goto_invalid = false;
        self.needs_focus = true;
    }

    fn run_goto_line(&mut self) -> bool {
        let Some((line, col)) = parse_goto_line_spec(&self.goto_input) else {
            self.goto_invalid = true;
            return false;
        };
        let idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
        self.jump_pane_to_pos(idx, line, col.unwrap_or(0));
        self.panes[idx].request_scroll_to_cursor();
        self.close_goto_line_bar();
        true
    }

    fn close_find_bar(&mut self) {
        self.find_open = false;
        self.find_replace_mode = false;
        self.find_focus_pending = false;
        self.replace_focus_pending = false;
        self.find_input_focused = false;
        self.find_not_found = false;
        self.needs_focus = true;
        for pane in &mut self.panes {
            pane.search_match = None;
        }
    }

    fn run_find(&mut self, backwards: bool) {
        if self.find_query.is_empty() {
            self.find_open = true;
            self.find_focus_pending = true;
            return;
        }
        let idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
        let found = self.panes[idx].find(&self.find_query, self.find_case_sensitive, backwards);
        self.find_not_found = !found;
    }

    fn replace_one(&mut self) {
        if self.find_query.is_empty() {
            self.find_not_found = false;
            return;
        }
        let idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
        if !self.panes[idx].is_editable() {
            self.set_status_message(if self.panes[idx].loading {
                format!("{} is still loading.", self.panes[idx].label)
            } else {
                format!("{} is read-only.", self.panes[idx].label)
            });
            return;
        }
        if self.panes[idx].replace_selection_if_matches(
            &self.find_query,
            &self.replace_query,
            self.find_case_sensitive,
        ) {
            self.record_pane_edit(idx);
            self.schedule_diff(EDIT_DIFF_DEBOUNCE);
        }
        self.run_find(false);
    }

    fn replace_all(&mut self) {
        if self.find_query.is_empty() {
            self.find_not_found = false;
            return;
        }
        let idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
        if !self.panes[idx].is_editable() {
            self.set_status_message(if self.panes[idx].loading {
                format!("{} is still loading.", self.panes[idx].label)
            } else {
                format!("{} is read-only.", self.panes[idx].label)
            });
            return;
        }
        let count = self.panes[idx].replace_all_matches(
            &self.find_query,
            &self.replace_query,
            self.find_case_sensitive,
        );
        self.find_not_found = count == 0;
        if count > 0 {
            self.record_pane_edit(idx);
            self.schedule_diff(EDIT_DIFF_DEBOUNCE);
            self.set_status_message(format!(
                "Replaced {count} occurrence(s) in {}",
                self.panes[idx].label
            ));
        } else {
            self.set_status_message("No matches to replace.");
        }
    }

    fn cancel_active_load(&mut self) -> bool {
        if self.loader_rx.take().is_none() {
            return false;
        }
        let was_fetching = self.loader_fetching_lfs;
        self.loader_fetching_lfs = false;
        if let Some(cancel) = self.loader_cancel.take() {
            cancel.cancel();
        }
        let mut any_unloaded = false;
        for (i, (pane, lfs)) in self.panes.iter_mut().zip(&mut self.lfs_states).enumerate() {
            pane.loading = false;
            self.in_flight_loads[i] = None;
            lfs.requested_content = lfs.showing_content;
            lfs.in_flight_mode = None;
            if !self.has_loaded[i] {
                any_unloaded = true;
                pane.pane_read_only = true;
                pane.read_only = true;
                pane.notice = Some("File load cancelled; press Reload (Ctrl+R) to load.".into());
            }
        }
        self.set_status_message(if was_fetching {
            "Cancelled Git LFS fetch."
        } else if any_unloaded {
            "Cancelled file load."
        } else {
            "Cancelled file reload."
        });
        // Recompute diffs for the existing buffers because `reload_files`
        // cleared diff state before spawning the loader.
        self.schedule_diff(Duration::ZERO);
        true
    }

    fn stop_current_action(&mut self) {
        if self.goto_open {
            self.close_goto_line_bar();
            return;
        }
        if self.find_open {
            self.close_find_bar();
            return;
        }
        if self.cancel_active_load() {
            return;
        }
        for pane in &mut self.panes {
            pane.search_match = None;
        }
        self.status_message = None;
    }

    fn step_conflict(&mut self, delta: i32) {
        let clusters = conflict_nav_clusters(self.panes.len(), &self.view.pairs, &self.view.nav_items);
        if clusters.is_empty() {
            return;
        }
        let target = match (self.view.active_nav, delta >= 0) {
            (Some(cur), true) => clusters
                .iter()
                .find(|&&(first, _)| first > cur)
                .unwrap_or(&clusters[0])
                .0,
            (Some(cur), false) => clusters
                .iter()
                .rev()
                .find(|&&(_, last)| last < cur)
                .unwrap_or(clusters.last().unwrap())
                .0,
            (None, true) => clusters[0].0,
            (None, false) => clusters.last().unwrap().0,
        };
        self.jump_to_nav(target);
    }

    fn step_pane(&mut self, delta: isize) {
        let max_idx = self.panes.len().saturating_sub(1) as isize;
        let next = (self.focused_pane as isize + delta).clamp(0, max_idx) as usize;
        if next != self.focused_pane {
            self.focused_pane = next;
            self.needs_focus = true;
        }
    }

    fn swap_left_and_right_panes(&mut self) {
        if self.panes.len() < 2 || self.is_loading() || self.has_modal_open() {
            return;
        }
        let right = self.panes.len() - 1;
        let remap = |idx: usize| -> usize {
            if idx == 0 {
                right
            } else if idx == right {
                0
            } else {
                idx
            }
        };
        self.panes.swap(0, right);
        for pane in &mut self.panes {
            // Re-apply each pane's carried offset because ScrollArea state is keyed by slot index.
            let (sx, sy) = (pane.scroll_x, pane.scroll_y);
            pane.set_scroll_x(sx);
            pane.set_scroll_y(sy);
        }
        self.sources.swap(0, right);
        self.has_loaded.swap(0, right);
        self.in_flight_loads.swap(0, right);
        self.lfs_states.swap(0, right);
        self.last_scroll_y.swap(0, right);
        self.last_scroll_x.swap(0, right);
        self.pane_markdown_preview.swap(0, right);
        self.pane_markdown_scroll_ids.swap(0, right);
        self.pane_markdown_scroll_states.swap(0, right);
        self.pane_markdown_text_cache.swap(0, right);
        if self.last_wrap_width.len() > right {
            self.last_wrap_width.swap(0, right);
        }
        self.focused_pane = remap(self.focused_pane);
        if let Some((pane_idx, _)) = &mut self.save_as_rx {
            *pane_idx = remap(*pane_idx);
        }
        self.rebuild_title();
        self.clear_diff_state();
        self.needs_focus = true;
        self.schedule_diff(Duration::ZERO);
    }

    fn rebuild_title(&mut self) {
        self.title = self
            .panes
            .iter()
            .map(|p| p.label.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
    }

    fn chunk_at_pane_cursor(&self, pair: usize, left_side: bool, pane_idx: usize) -> Option<usize> {
        let pane = &self.panes[pane_idx];
        chunk_at_line(
            &self.view.pairs[pair],
            left_side,
            pane.cursor.line,
            pane.buf.diff_line_count(),
            pane.buf.ends_with_eol(),
        )
    }

    fn resolve_chunk_shortcut(&self, shortcut: ChunkShortcut) -> Option<HunkAction> {
        let pane_count = self.panes.len();
        let focused = self.focused_pane.min(pane_count.saturating_sub(1));
        if shortcut == ChunkShortcut::Delete {
            let preferred_pair = self.view.active_nav.and_then(|n| self.view.nav_items.get(n)).map(|&(p, _)| p);
            let candidates: [Option<(usize, bool)>; 2] = if pane_count == 3 && focused == 1 {
                if preferred_pair == Some(1) {
                    [Some((1, true)), Some((0, false))]
                } else {
                    [Some((0, false)), Some((1, true))]
                }
            } else if focused == 0 {
                [Some((0, true)), None]
            } else {
                [Some((focused - 1, false)), None]
            };
            for (pair, left_side) in candidates.into_iter().flatten() {
                if let Some(chunk) = self.chunk_at_pane_cursor(pair, left_side, focused) {
                    if !self.view.pairs[pair][chunk].side(left_side).is_empty() {
                        return Some(HunkAction::Delete {
                            pair,
                            chunk,
                            left_side,
                        });
                    }
                }
            }
            return None;
        }
        let (src, dst) = action_panes_for_chunk_shortcut(pane_count, focused, shortcut)?;
        let pair = src.min(dst);
        let left_to_right = src < dst;
        let focused_is_left = focused == pair;
        let chunk = self.chunk_at_pane_cursor(pair, focused_is_left, focused)?;
        Some(match shortcut {
            ChunkShortcut::PushLeft
            | ChunkShortcut::PushRight
            | ChunkShortcut::PullLeft
            | ChunkShortcut::PullRight => HunkAction::Replace {
                pair,
                chunk,
                left_to_right,
            },
            ChunkShortcut::CopyLeftUp | ChunkShortcut::CopyRightUp => HunkAction::CopyUp {
                pair,
                chunk,
                left_to_right,
            },
            ChunkShortcut::CopyLeftDown | ChunkShortcut::CopyRightDown => HunkAction::CopyDown {
                pair,
                chunk,
                left_to_right,
            },
            ChunkShortcut::Delete => unreachable!(),
        })
    }

    fn handle_shortcuts(
        &mut self,
        ui: &Ui,
        external_editor: &ExternalEditorConfig,
        popup_was_open: bool,
    ) {
        if !ui.is_enabled()
            || popup_was_open
            || egui::Popup::is_any_open(ui.ctx())
            || self.has_active_ime_preedit()
            || crate::editor_pane::ctx_has_ime_activity(ui.ctx())
        {
            return;
        }
        if !self.bar_input_focused() && !self.is_loading() {
            let mut changed = false;
            for is_redo in drain_undo_redo_shortcuts(ui.ctx()) {
                changed |= if is_redo {
                    self.redo_last()
                } else {
                    self.undo_last()
                };
            }
            if changed {
                ui.ctx().request_repaint();
            }
        }
        let Some(shortcut) = poll_tab_shortcut(ui, self.bar_input_focused()) else {
            return;
        };
        match shortcut {
            TabShortcut::Find => {
                let focused = self.focused_pane.min(self.panes.len().saturating_sub(1));
                self.pane_markdown_preview[focused] = false;
                self.find_open = true;
                self.find_focus_pending = true;
                ui.ctx().request_repaint();
            }
            TabShortcut::Replace => {
                let focused = self.focused_pane.min(self.panes.len().saturating_sub(1));
                self.pane_markdown_preview[focused] = false;
                self.find_open = true;
                self.find_replace_mode = true;
                if self.find_query.is_empty() {
                    self.find_focus_pending = true;
                } else {
                    self.replace_focus_pending = true;
                }
                ui.ctx().request_repaint();
            }
            TabShortcut::FindNext(backwards) => self.run_find(backwards),
            TabShortcut::GotoLine => {
                let focused = self.focused_pane.min(self.panes.len().saturating_sub(1));
                self.pane_markdown_preview[focused] = false;
                self.open_goto_line_bar();
                ui.ctx().request_repaint();
            }
            TabShortcut::Save => {
                self.save_focused();
                if self.has_modal_open() {
                    ui.ctx().request_repaint();
                }
            }
            TabShortcut::SaveAs => self.start_save_as(ui.ctx()),
            TabShortcut::SaveAll => {
                self.save_all();
                if self.has_modal_open() {
                    ui.ctx().request_repaint();
                }
            }
            TabShortcut::OpenExternal => {
                let idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
                self.open_pane_external(idx, external_editor);
            }
            TabShortcut::StopAction => self.stop_current_action(),
            TabShortcut::Refresh => self.request_reload(ui.ctx()),
            TabShortcut::StepChange(delta) => {
                self.step_nav(delta);
                ui.ctx().request_repaint();
            }
            TabShortcut::StepConflict(delta) => {
                self.step_conflict(delta);
                ui.ctx().request_repaint();
            }
            TabShortcut::StepPane(delta) => {
                self.step_pane(delta);
                ui.ctx().request_repaint();
            }
            TabShortcut::Chunk(chunk_shortcut) => {
                let focused = self.focused_pane.min(self.panes.len().saturating_sub(1));
                // Do not mutate hidden raw buffers with chunk shortcuts while a
                // rendered Markdown preview hides the cursor and diff lines.
                if !self.pane_markdown_preview[focused] {
                    if let Some(action) = self.resolve_chunk_shortcut(chunk_shortcut) {
                        let involves_preview = match action {
                            HunkAction::Replace { pair, .. }
                            | HunkAction::CopyUp { pair, .. }
                            | HunkAction::CopyDown { pair, .. } => {
                                self.pane_markdown_preview[pair]
                                    || self.pane_markdown_preview[pair + 1]
                            }
                            HunkAction::Delete {
                                pair, left_side, ..
                            } => {
                                let target = if left_side { pair } else { pair + 1 };
                                self.pane_markdown_preview[target]
                            }
                        };
                        if !involves_preview && self.apply_action(action) {
                            ui.ctx().request_repaint();
                        }
                    }
                }
            }
            TabShortcut::ToggleOverviewMap => {
                self.show_overview_map = !self.show_overview_map;
            }
            TabShortcut::SwapPanes => self.swap_left_and_right_panes(),
            TabShortcut::ToggleMarkdownPreview => {
                if self.has_any_markdown_pane() || self.any_markdown_preview() {
                    self.toggle_all_markdown_preview();
                    ui.ctx().request_repaint();
                }
            }
        }
    }

    fn nav_chunk_starts(&self, nav_idx: usize) -> Option<(usize, usize, usize)> {
        let &(pair_idx, chunk_idx) = self.view.nav_items.get(nav_idx)?;
        let chunk = self.view.pairs.get(pair_idx)?.get(chunk_idx)?;
        Some((pair_idx, chunk.left.start, chunk.right.start))
    }

    fn jump_to_nav(&mut self, nav_idx: usize) {
        let Some((pair_idx, left_line, right_line)) = self.nav_chunk_starts(nav_idx) else {
            return;
        };
        self.view.active_nav = Some(nav_idx);
        self.jump_pane(pair_idx, left_line);
        self.jump_pane(pair_idx + 1, right_line);
        if self.panes.len() == 3 {
            if pair_idx == 0 {
                let mapped = map_line_across_chunks(&self.view.pairs[1], right_line as f32, true)
                    .round() as usize;
                self.jump_pane(2, mapped);
            } else {
                let mapped = map_line_across_chunks(&self.view.pairs[0], left_line as f32, false)
                    .round() as usize;
                self.jump_pane(0, mapped);
            }
        }
        self.snapshot_scrolls();
    }

    fn snapshot_scrolls(&mut self) {
        for (i, pane) in self.panes.iter().enumerate() {
            self.last_scroll_y[i] = pane.scroll_y;
            self.last_scroll_x[i] = pane.scroll_x;
        }
    }

    fn save_focused(&mut self) {
        let idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
        if self.panes[idx].loading {
            self.set_status_message("Pane is still loading.");
            return;
        }
        if !self.has_loaded[idx] {
            self.set_status_message(
                "Pane has not finished loading; press Reload (Ctrl+R) first.",
            );
            return;
        }
        if !self.panes[idx].can_save() {
            self.set_status_message("Focused pane is read-only or has no file path.");
            return;
        }
        if self.panes[idx].has_external_disk_change() {
            let entries = self.build_save_conflict_entries(&[idx]);
            self.pending_modal = Some(FileDiffModal::SaveConflict { entries });
            return;
        }
        match self.panes[idx].save() {
            Ok(()) => {
                self.refresh_pane_lfs_after_save(idx);
                self.set_status_message(format!("Saved {}", self.panes[idx].label));
            }
            Err(err) => {
                self.set_status_message(err);
            }
        }
    }

    fn start_save_as(&mut self, ctx: &egui::Context) {
        if self.save_as_rx.is_some() {
            return;
        }
        let idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
        if self.panes[idx].loading {
            self.set_status_message("Pane is still loading.");
            return;
        }
        if !self.has_loaded[idx] {
            self.set_status_message(
                "Pane has not finished loading; press Reload (Ctrl+R) first.",
            );
            return;
        }
        let title = format!("Save {} As", self.panes[idx].label);
        let initial_path = self.panes[idx]
            .save_path
            .clone()
            .or_else(|| self.panes[idx].path.clone());
        let build_dialog = move || {
            let mut dialog = rfd::FileDialog::new().set_title(title);
            if let Some(path) = initial_path {
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    dialog = dialog.set_directory(parent);
                }
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    dialog = dialog.set_file_name(name);
                }
            }
            dialog
        };

        // AppKit requires `rfd::FileDialog` on the main thread on macOS, while
        // Wayland/X11/Windows run it on a worker thread to keep the event loop responsive.
        #[cfg(target_os = "macos")]
        {
            if let Some(target) = build_dialog().save_file() {
                self.apply_save_as(idx, target);
            }
            ctx.request_repaint();
        }
        #[cfg(not(target_os = "macos"))]
        {
            let (tx, rx) = mpsc::channel();
            let ctx_clone = ctx.clone();
            if let Err(err) = thread::Builder::new()
                .name("contra-save-as".into())
                .spawn(move || {
                    let _ = tx.send(build_dialog().save_file());
                    ctx_clone.request_repaint();
                })
            {
                self.set_status_message(format!("Failed to open Save As dialog: {err}"));
                return;
            }
            self.save_as_rx = Some((idx, rx));
        }
    }

    fn apply_save_as(&mut self, pane_idx: usize, target: PathBuf) {
        let Some(pane) = self.panes.get(pane_idx) else {
            return;
        };
        if pane.loading {
            self.set_status_message("Skipped Save As because the pane is reloading.");
            return;
        }
        if !self.has_loaded[pane_idx] {
            self.set_status_message("Skipped Save As because the pane has not loaded.");
            return;
        }
        if !pane.is_read_only() {
            let new_key = FileKey::from_path(&target);
            if pane.buf.file_key().as_ref() != Some(&new_key)
                && self
                    .buffer_registry
                    .get(&new_key)
                    .is_some_and(|buf| buf.is_dirty())
            {
                self.pending_modal = Some(FileDiffModal::SaveAsOverwriteDirty { pane_idx, target });
                return;
            }
        }
        self.apply_save_as_confirmed(pane_idx, target);
    }

    fn apply_save_as_confirmed(&mut self, pane_idx: usize, target: PathBuf) {
        let Some(pane) = self.panes.get_mut(pane_idx) else {
            return;
        };
        if pane.loading {
            self.set_status_message("Skipped Save As because the pane is reloading.");
            return;
        }
        if !self.has_loaded[pane_idx] {
            self.set_status_message("Skipped Save As because the pane has not loaded.");
            return;
        }
        let prev_dirty_doc = pane.buf.is_dirty().then(|| pane.buf.doc_id());
        match pane.save_as(target.clone(), &self.filetype_mappings, &self.buffer_registry) {
            Ok(rebound) => {
                if rebound {
                    if let Some(old_id) = prev_dirty_doc {
                        if old_id != self.panes[pane_idx].buf.doc_id() {
                            self.detached_dirty_docs.push(old_id);
                        }
                    }
                    self.sources[pane_idx] = Some(PaneSource::File(target));
                    self.refresh_pane_lfs_after_save(pane_idx);
                    self.paths_rebound = true;
                    self.rebuild_title();
                    self.set_status_message(format!("Saved {}", self.panes[pane_idx].label));
                } else {
                    self.set_status_message(format!(
                        "Saved copy to {}",
                        crate::path_display_name(&target)
                    ));
                }
            }
            Err(err) => {
                self.set_status_message(err);
            }
        }
    }

    /// Attempts to save every dirty writable pane and returns `true` only when
    /// no unsaved changes remain. Opens a confirmation modal and returns `false`
    /// if any dirty pane was modified on disk externally.
    pub fn save_all(&mut self) -> bool {
        self.save_all_skipping_docs(&mut HashSet::new())
    }

    /// Variant of [`Self::save_all`] used during multi-tab quit so a conflicted
    /// shared document only opens a `SaveConflict` modal on the first tab that
    /// encounters it rather than duplicating modals across tabs.
    pub fn save_all_skipping_docs(&mut self, conflicted_docs: &mut HashSet<u64>) -> bool {
        self.sync_shared_panes();
        let mut saved_indices = Vec::new();
        let mut errors = Vec::new();
        let mut conflicted = Vec::new();
        let mut skipped_conflicted = false;
        for (idx, pane) in self.panes.iter_mut().enumerate() {
            if !pane.buf.is_dirty() {
                continue;
            }
            let doc_id = pane.buf.doc_id();
            if conflicted_docs.contains(&doc_id) {
                skipped_conflicted = true;
                continue;
            }
            if pane.loading {
                errors.push(format!("{} is still loading", pane.label));
                continue;
            }
            if !pane.can_save() {
                errors.push(format!("{} cannot be saved", pane.label));
                continue;
            }
            if pane.has_external_disk_change() {
                conflicted_docs.insert(doc_id);
                conflicted.push(idx);
                continue;
            }
            match pane.save() {
                Ok(()) => saved_indices.push(idx),
                Err(err) => errors.push(err),
            }
        }
        for &idx in &saved_indices {
            self.refresh_pane_lfs_after_save(idx);
        }
        let saved = saved_indices.len();
        if !conflicted.is_empty() {
            let entries = self.build_save_conflict_entries(&conflicted);
            self.pending_modal = Some(FileDiffModal::SaveConflict { entries });
            self.set_status_message(if !errors.is_empty() {
                format!("{}; external disk change detected", errors.join("; "))
            } else {
                "External disk change detected; confirm overwrite or reload.".into()
            });
            return false;
        }
        if !errors.is_empty() {
            self.set_status_message(errors.join("; "));
            return false;
        }
        if skipped_conflicted {
            return false;
        }
        self.set_status_message(if saved == 0 {
            "No modified writable panes to save.".into()
        } else {
            format!("Saved {saved} file(s).")
        });
        !self.has_unsaved_changes()
    }

    fn select_history_pane(&self, order_of: impl Fn(&SharedBuffer) -> Option<u64>) -> Option<usize> {
        let mut best: Option<(usize, u64)> = None;
        for (idx, pane) in self.panes.iter().enumerate() {
            if !pane.is_editable() {
                continue;
            }
            let Some(order) = order_of(&pane.buf) else {
                continue;
            };
            let take = match best {
                None => true,
                Some((_, best_order)) if order > best_order => true,
                // Prefer the focused pane when two panes in this tab share one buffer.
                Some((best_idx, best_order))
                    if order == best_order && idx == self.focused_pane && best_idx != idx =>
                {
                    true
                }
                _ => false,
            };
            if take {
                best = Some((idx, order));
            }
        }
        best.map(|(idx, _)| idx)
    }

    fn next_undo_pane(&self) -> Option<usize> {
        self.select_history_pane(SharedBuffer::top_undo_order)
    }

    fn next_redo_pane(&self) -> Option<usize> {
        let floor = self.redo_floor_order;
        self.select_history_pane(|buf| buf.top_redo_order().filter(|&order| order > floor))
    }

    fn can_undo(&self) -> bool {
        !self.is_loading() && self.next_undo_pane().is_some()
    }

    fn can_redo(&self) -> bool {
        !self.is_loading() && self.next_redo_pane().is_some()
    }

    /// Updates tab-level undo/redo coordination after `pane_idx` is edited,
    /// raising `redo_floor_order` so stale redo entries on sibling panes are
    /// suppressed in this tab without wiping redo history of shared buffers
    /// used in other tabs.
    fn record_pane_edit(&mut self, pane_idx: usize) {
        self.redo_floor_order = next_history_order();
        for (i, pane) in self.panes.iter().enumerate() {
            if i != pane_idx && !pane.buf.ptr_eq(&self.panes[pane_idx].buf) {
                pane.buf.break_undo_coalescing();
            }
        }
    }

    fn undo_last(&mut self) -> bool {
        if self.is_loading() {
            return false;
        }
        let Some(pane_idx) = self.next_undo_pane() else {
            return false;
        };
        if self.panes[pane_idx].undo() {
            self.focused_pane = pane_idx;
            self.needs_focus = true;
            self.schedule_diff(Duration::ZERO);
            return true;
        }
        false
    }

    fn redo_last(&mut self) -> bool {
        if self.is_loading() {
            return false;
        }
        let Some(pane_idx) = self.next_redo_pane() else {
            return false;
        };
        if self.panes[pane_idx].redo() {
            self.focused_pane = pane_idx;
            self.needs_focus = true;
            self.schedule_diff(Duration::ZERO);
            return true;
        }
        false
    }

    fn apply_action(&mut self, action: HunkAction) -> bool {
        if self.diff_stale() {
            return false;
        }
        let (target_pane, changed) = match action {
            HunkAction::Replace {
                pair,
                chunk,
                left_to_right,
            }
            | HunkAction::CopyUp {
                pair,
                chunk,
                left_to_right,
            }
            | HunkAction::CopyDown {
                pair,
                chunk,
                left_to_right,
            } => {
                let (src, dst) = if left_to_right { (pair, pair + 1) } else { (pair + 1, pair) };
                let c = &self.view.pairs[pair][chunk];
                let raw = self.panes[src].buf.line_range_raw(c.side(left_to_right).clone());
                let dst_range = c.side(!left_to_right);
                let changed = match action {
                    HunkAction::Replace { .. } => self.panes[dst].apply_hunk(dst_range.clone(), &raw),
                    HunkAction::CopyUp { .. } => {
                        !raw.is_empty() && self.panes[dst].apply_hunk(dst_range.start..dst_range.start, &raw)
                    }
                    HunkAction::CopyDown { .. } => {
                        !raw.is_empty() && self.panes[dst].apply_hunk(dst_range.end..dst_range.end, &raw)
                    }
                    HunkAction::Delete { .. } => unreachable!(),
                };
                (dst, changed)
            }
            HunkAction::Delete {
                pair,
                chunk,
                left_side,
            } => {
                let pane_idx = if left_side { pair } else { pair + 1 };
                let target = self.view.pairs[pair][chunk].side(left_side).clone();
                let changed = !target.is_empty() && self.panes[pane_idx].apply_hunk(target, "");
                (pane_idx, changed)
            }
        };
        if changed {
            self.record_pane_edit(target_pane);
            self.focused_pane = target_pane;
            self.needs_focus = true;
            self.schedule_diff(Duration::ZERO);
        }
        changed
    }

    fn ensure_inline_for_visible(&mut self, visible_ranges: &[Range<usize>]) {
        if !self.view.show_inline || self.diff_stale() {
            return;
        }
        let mut any_filter_error = false;
        for (pair_idx, chunks) in self.view.pairs.iter().enumerate() {
            let left_vis = visible_chunk_indices(chunks, visible_ranges[pair_idx].clone(), true);
            let right_vis = visible_chunk_indices(chunks, visible_ranges[pair_idx + 1].clone(), false);
            for_each_visible_chunk(left_vis, right_vis, |chunk_idx| {
                let Some(key) = inline_cache_key_for_chunk(chunks, pair_idx, chunk_idx) else {
                    return;
                };
                if self.view.inline_cache.contains_key(&key) {
                    return;
                }
                let chunk = &chunks[key.1];
                let (left_range, right_range, ws_mode) = if chunk.kind == ChunkKind::Replace {
                    (chunk.left.clone(), chunk.right.clone(), self.options.whitespace_mode)
                } else if let Some(dst) = chunk.moved.and_then(|m| chunks.get(m.partner_chunk)) {
                    (
                        chunk.left.clone(),
                        dst.right.clone(),
                        self.options
                            .move_detection
                            .inline_whitespace_mode(self.options.whitespace_mode),
                    )
                } else {
                    return;
                };
                if self.view.inline_cache.len() >= MAX_INLINE_CACHE {
                    self.view.inline_cache.clear();
                }
                let left_rope = self.panes[pair_idx].buf.rope();
                let right_rope = self.panes[pair_idx + 1].buf.rope();
                let (inline, had_filter_error) = compute_inline_diff_checked(
                    &left_rope,
                    left_range,
                    &right_rope,
                    right_range,
                    ws_mode,
                    &self.compiled_text_filters,
                );
                any_filter_error |= had_filter_error;
                self.view.inline_cache.insert(key, inline);
            });
        }
        if any_filter_error && !self.text_filter_warning_shown {
            self.text_filter_warning_shown = true;
            self.set_status_message(TEXT_FILTER_WARNING_MSG);
        }
    }

    fn prefs(&self) -> FileDiffSettings {
        FileDiffSettings {
            algorithm: self.options.algorithm,
            move_detection: self.options.move_detection,
            ignore_whitespace: self.options.whitespace_mode,
            show_inline: self.view.show_inline,
            lock_scroll: self.lock_scroll,
            find_case_sensitive: self.find_case_sensitive,
        }
    }

    fn open_pane_external(&mut self, pane_idx: usize, external_editor: &ExternalEditorConfig) {
        let Some(pane) = self.panes.get(pane_idx) else {
            return;
        };
        let Some(path) = pane.path.clone() else {
            self.set_status_message(format!("{} has no file on disk to open externally.", pane.label));
            return;
        };
        let line = pane.cursor.line + 1;
        let label = pane.label.clone();
        let dirty = pane.buf.is_dirty();
        match external_editor.open_file(&path, line) {
            Ok(()) => {
                self.set_status_message(if dirty {
                    format!("Opened {label} in external editor (note: unsaved edits in contra)")
                } else {
                    format!("Opened {label} in external editor")
                });
            }
            Err(err) => {
                self.set_status_message(err);
            }
        }
    }

    fn open_all_external(&mut self, external_editor: &ExternalEditorConfig) {
        let targets: Vec<(String, PathBuf, usize)> = self
            .panes
            .iter()
            .filter_map(|p| p.path.clone().map(|path| (p.label.clone(), path, p.cursor.line + 1)))
            .collect();
        if targets.is_empty() {
            self.set_status_message("No on-disk files to open externally.");
            return;
        }
        let mut opened = 0usize;
        let mut errors = Vec::new();
        for (_, path, line) in targets {
            match external_editor.open_file(&path, line) {
                Ok(()) => opened += 1,
                Err(err) => errors.push(err),
            }
        }
        if !errors.is_empty() {
            self.set_status_message(errors.join("; "));
        } else {
            self.set_status_message(format!("Opened {opened} file(s) in external editor"));
        }
    }

    #[cfg(test)]
    pub(crate) fn last_rendered_syntax_highlight(&self) -> Option<bool> {
        self.panes
            .first()
            .map(EditorPane::last_rendered_syntax_highlight)
    }

    #[cfg(test)]
    pub(crate) fn pane_text_for_test(&self, idx: usize) -> Option<String> {
        self.panes.get(idx).map(|p| p.buf.rope().to_string())
    }

    #[cfg(test)]
    pub(crate) fn pane_doc_id_for_test(&self, idx: usize) -> Option<u64> {
        self.panes.get(idx).map(|p| p.buf.doc_id())
    }

    #[cfg(test)]
    pub(crate) fn edit_pane_for_test(&mut self, idx: usize, replacement: &str) -> bool {
        let changed = self.panes[idx].replace_content(replacement);
        if changed {
            self.record_pane_edit(idx);
        }
        changed
    }

    #[cfg(test)]
    pub(crate) fn undo_last_for_test(&mut self) -> bool {
        self.undo_last()
    }

    #[cfg(test)]
    pub(crate) fn redo_last_for_test(&mut self) -> bool {
        self.redo_last()
    }

    #[cfg(test)]
    pub(crate) fn reload_files_for_test(&mut self, ctx: &egui::Context) {
        self.reload_files(ctx);
    }

    #[cfg(test)]
    pub(crate) fn request_reload_for_test(&mut self, ctx: &egui::Context) {
        self.request_reload(ctx);
    }

    #[cfg(test)]
    pub(crate) fn apply_save_as_for_test(&mut self, pane_idx: usize, target: PathBuf) {
        self.apply_save_as(pane_idx, target);
    }

    #[cfg(test)]
    pub(crate) fn set_focused_pane_for_test(&mut self, idx: usize) {
        self.focused_pane = idx;
        self.needs_focus = true;
    }

    #[cfg(test)]
    pub(crate) fn whitespace_mode_for_test(&self) -> WhitespaceMode {
        self.options.whitespace_mode
    }

    pub fn is_ui_toolbar_open(&self) -> bool {
        self.ui_toolbar_open
    }

    /// Returns `true` once after a writable pane is rebound to a new file path via Save As.
    pub fn take_paths_rebound(&mut self) -> bool {
        std::mem::take(&mut self.paths_rebound)
    }

    pub fn pane_paths(&self) -> Vec<PathBuf> {
        self.panes
            .iter()
            .filter_map(|p| p.path.clone())
            .collect()
    }

    /// Captures the clean tab title (without any unsaved `*` prefix) and pane
    /// specifications needed to reopen this comparison after closing the tab.
    pub(crate) fn restore_spec(&self) -> (String, Vec<PaneSpec>) {
        let specs = self
            .panes
            .iter()
            .enumerate()
            .map(|(idx, pane)| {
                let saved_source = self.sources.get(idx).and_then(Option::clone);
                let (source, reload_source) = match saved_source {
                    Some(PaneSource::File(path)) if pane.path.is_none() => (
                        PaneSource::Empty {
                            notice: pane.notice.clone(),
                            read_only: pane.is_read_only(),
                        },
                        Some(PaneSource::File(path)),
                    ),
                    Some(src) => (src, None),
                    None => (
                        PaneSource::Empty {
                            notice: pane.notice.clone(),
                            read_only: pane.is_read_only(),
                        },
                        None,
                    ),
                };
                PaneSpec {
                    label: pane.label.clone(),
                    path: pane.path.clone(),
                    save_path: pane.save_path.clone(),
                    source,
                    reload_source,
                }
            })
            .collect();
        (self.title.clone(), specs)
    }

    pub fn set_status_message(&mut self, msg: impl Into<String>) {
        self.status_message = Some(msg.into());
        self.status_toast.bump();
    }

    fn show_toast(&mut self, ui: &Ui, anchor_rect: Rect, palette: &Palette) {
        crate::status_ui::show_status_toast(
            ui,
            self.id,
            anchor_rect,
            &mut self.status_message,
            &mut self.status_toast,
            palette,
            self.loader_rx.is_some(),
        );
    }

    pub fn clear_status_message_if(&mut self, expected: &str) {
        if self.status_message.as_deref() == Some(expected) {
            self.status_message = None;
        }
    }

    /// Draws the known diff pane layout (toolbar strip, overview maps, link maps,
    /// pane headers, and editor backgrounds) without text while custom startup
    /// fonts are still loading, while continuing to poll background file I/O.
    pub fn show_loading_chrome(
        &mut self,
        ui: &mut Ui,
        pane_splits: &DiffPaneSplits,
        palette: &Palette,
    ) {
        self.poll_background();
        let pane_count = self.panes.len();
        if pane_count < 2 {
            return;
        }
        ui.allocate_space(vec2(ui.available_width(), ui.spacing().interact_size.y));
        ui.separator();

        let full = ui.available_rect_before_wrap();
        if !full.is_positive() {
            return;
        }
        ui.allocate_rect(full, Sense::hover());
        let (left_map_rect, right_map_rect, pane_rects, link_rects) = compute_diff_layout(
            full,
            pane_count,
            self.show_overview_map,
            pane_splits.get(pane_count),
            0.0,
        );
        let painter = ui.painter();
        if self.show_overview_map {
            painter.rect_filled(left_map_rect, 0.0, palette.link_map_bg);
            painter.rect_filled(right_map_rect, 0.0, palette.link_map_bg);
        }
        for link_rect in link_rects {
            painter.rect_filled(link_rect, 0.0, palette.link_map_bg);
        }
        let header_h = pane_header_height(ui);
        for area in pane_rects {
            let header_rect =
                Rect::from_min_size(area.min, vec2(area.width(), header_h.min(area.height())));
            painter.rect_filled(header_rect, 0.0, palette.gutter_bg);
            painter.rect_stroke(
                header_rect,
                0.0,
                Stroke::new(1.0_f32, palette.gutter_border),
                egui::StrokeKind::Inside,
            );
            let editor_rect =
                Rect::from_min_max(Pos2::new(area.left(), header_rect.bottom()), area.max);
            if editor_rect.is_positive() {
                painter.rect_filled(editor_rect, 0.0, palette.editor_bg);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        prefs: &mut FileDiffSettings,
        appearance: &mut DiffAppearance<'_>,
        palette: &Palette,
        font_generation: u64,
        view_opts: EditorViewOptions,
        external_editor: &ExternalEditorConfig,
        shortcuts_enabled: bool,
    ) {
        let pane_count = self.panes.len();
        if pane_count < 2 {
            return;
        }
        let toast_anchor_rect = ui.available_rect_before_wrap();
        // Snapshot popup/context-menu state before toolbar/header ComboBoxes run so dismissing
        // a popup or context menu with Escape or selection never leaks into tab shortcuts or editors.
        let popup_was_open =
            egui::Popup::is_any_open(ui.ctx()) || self.editor_context_menu_open;
        self.poll_background();
        let external_changed = self.sync_shared_panes();
        if !self.is_loading() && self.current_revisions() != self.requested_diff_revisions {
            let debounce = if external_changed && self.diff_pending {
                EDIT_DIFF_DEBOUNCE
            } else {
                Duration::ZERO
            };
            self.schedule_diff(debounce);
        }
        // Disable interaction and shortcuts on the same frame `poll_background` opens a modal
        // (e.g. `FetchLfs`) so a simultaneous keypress or toolbar click cannot race with it.
        let modal_open = self.has_modal_open();
        let shortcuts_enabled = shortcuts_enabled && !modal_open;
        if modal_open {
            ui.disable();
        }
        let prefs_before = self.prefs();

        self.show_toolbar(ui, appearance, palette, external_editor);
        if self.ui_toolbar_open {
            self.show_ui_toolbar(ui, appearance, palette);
        }
        let bar_shortcuts = shortcuts_enabled
            && !popup_was_open
            && !self.has_active_ime_preedit()
            && !crate::editor_pane::ctx_has_ime_activity(ui.ctx())
            && !egui::Popup::is_any_open(ui.ctx());
        if self.goto_open {
            self.show_goto_line_bar(ui, palette, bar_shortcuts);
        } else {
            self.goto_input_focused = false;
        }
        if self.find_open {
            self.show_find_bar(ui, palette, bar_shortcuts);
        } else {
            self.find_input_focused = false;
        }
        if shortcuts_enabled {
            self.handle_shortcuts(ui, external_editor, popup_was_open);
        }
        prefs.merge_diff(prefs_before, self.prefs());
        ui.separator();

        let full = ui.available_rect_before_wrap();
        let font_id = FontId::monospace(*appearance.font_size);
        let metrics = self.pane_text_metrics(ui, &font_id, view_opts.show_line_numbers);
        let min_pane_w = pane_width_for_wrap_cols(
            MIN_PANE_TEXT_COLS,
            metrics.max_gutter,
            metrics.char_w,
            metrics.scrollbar_reserve,
        );
        let (left_map_rect, right_map_rect, pane_rects, link_rects) =
            self.layout_panes(ui, full, pane_count, min_pane_w, appearance.pane_splits);

        let est_row_h = editor_row_height(ui, &font_id);
        let pane_view_opts = self.resolve_view_opts(
            ui,
            view_opts,
            appearance,
            &font_id,
            &pane_rects,
        );
        let active_wrap: Vec<Option<usize>> =
            pane_view_opts.iter().map(|o| o.active_wrap_width()).collect();
        let row_h_changed = (est_row_h - self.last_row_height).abs() > 0.01 && self.last_row_height > 0.0;
        let wrap_changed = active_wrap != self.last_wrap_width;
        if self.layout_initialized && (row_h_changed || wrap_changed) {
            let old_h = self.last_row_height;
            let bias = self.last_viewport_h * 0.35;
            // Re-anchor panes independently when diff pairs have not yet caught up
            // to `min_generation` (e.g. immediately after swapping panes).
            if self.lock_scroll && self.view.applied_generation >= self.min_generation {
                let src = self.focused_pane.min(pane_count.saturating_sub(1));
                let at_top = self.panes[src].scroll_y <= 0.5;
                let src_anchor = if at_top {
                    0.0
                } else {
                    self.panes[src]
                        .visual_row_to_fractional_line((self.panes[src].scroll_y + bias) / old_h)
                };
                for (i, pane) in self.panes.iter_mut().enumerate() {
                    pane.sync_wrap_layout(pane_view_opts[i]);
                    if self.last_wrap_width.get(i) != Some(&active_wrap[i]) && active_wrap[i].is_some() {
                        pane.set_scroll_x(0.0);
                    }
                }
                let set_anchor = |pane: &mut EditorPane, anchor: f32, view_h: f32, pin_top: bool| {
                    if pin_top {
                        pane.set_scroll_y(0.0);
                    } else {
                        let vis_row = pane.fractional_line_to_visual_row(anchor);
                        let max_y = (pane.total_visual_rows() as f32 * est_row_h - view_h).max(0.0);
                        pane.set_scroll_y((vis_row * est_row_h - bias).clamp(0.0, max_y));
                    }
                };
                set_anchor(&mut self.panes[src], src_anchor, self.last_viewport_h, at_top);
                let mut anchor = src_anchor;
                for i in (src + 1)..pane_count {
                    anchor = map_line_across_chunks(&self.view.pairs[i - 1], anchor, true);
                    set_anchor(&mut self.panes[i], anchor, self.last_viewport_h, at_top && anchor <= 0.0);
                }
                anchor = src_anchor;
                for i in (0..src).rev() {
                    anchor = map_line_across_chunks(&self.view.pairs[i], anchor, false);
                    set_anchor(&mut self.panes[i], anchor, self.last_viewport_h, at_top && anchor <= 0.0);
                }
            } else {
                for (i, pane) in self.panes.iter_mut().enumerate() {
                    let at_top = pane.scroll_y <= 0.5;
                    let anchor = if at_top {
                        0.0
                    } else {
                        pane.visual_row_to_fractional_line((pane.scroll_y + bias) / old_h)
                    };
                    pane.sync_wrap_layout(pane_view_opts[i]);
                    if self.last_wrap_width.get(i) != Some(&active_wrap[i]) && active_wrap[i].is_some() {
                        pane.set_scroll_x(0.0);
                    }
                    if at_top {
                        pane.set_scroll_y(0.0);
                    } else {
                        let vis_row = pane.fractional_line_to_visual_row(anchor);
                        let max_y =
                            (pane.total_visual_rows() as f32 * est_row_h - self.last_viewport_h)
                                .max(0.0);
                        pane.set_scroll_y((vis_row * est_row_h - bias).clamp(0.0, max_y));
                    }
                }
            }
            self.snapshot_scrolls();
        } else {
            for (pane, opts) in self.panes.iter_mut().zip(&pane_view_opts) {
                pane.sync_wrap_layout(*opts);
            }
        }
        if !self.layout_initialized {
            self.last_viewport_h = (full.height() - pane_header_height(ui)).max(est_row_h);
        }
        self.layout_initialized = true;
        self.last_row_height = est_row_h;
        self.last_wrap_width = active_wrap;
        if self.pending_jump_first && !self.diff_pending && !self.is_loading() {
            self.pending_jump_first = false;
            if !self.view.nav_items.is_empty() {
                self.jump_to_nav(0);
                ui.ctx().request_repaint();
            }
        }

        let visible_ranges: Vec<Range<usize>> = self
            .panes
            .iter()
            .map(|p| {
                let vis = p.visible_logical_lines(p.scroll_y, self.last_viewport_h, est_row_h);
                vis.start..(vis.end + 2).min(p.buf.diff_line_count() + 1)
            })
            .collect();
        self.ensure_inline_for_visible(&visible_ranges);

        // Reserve the entire layout block so enclosing panels track bounds accurately.
        ui.allocate_rect(full, Sense::hover());

        let stale = self.diff_stale();
        let mut outputs: Vec<Option<PaneRenderOutput>> = Vec::with_capacity(pane_count);
        let mut any_edited = false;

        let focus_target = (self.needs_focus
            && ui.is_enabled()
            && shortcuts_enabled
            && !self.bar_input_focused()
            && !self.find_focus_pending
            && !self.replace_focus_pending
            && !self.goto_focus_pending)
            .then_some(self.focused_pane.min(pane_count.saturating_sub(1)));
        if focus_target.is_some() {
            self.needs_focus = false;
        }
        let header_focused = focus_target.unwrap_or(self.focused_pane);
        let mut open_external_pane: Option<usize> = None;
        let mut markdown_toggle_pane: Option<usize> = None;
        let mut picked_syntax: Option<SyntaxSelection> = None;
        let mut lfs_toggle: Option<(usize, bool)> = None;
        let save_as_open = self.save_as_rx.is_some();
        let fetching_lfs = self.loader_fetching_lfs;
        let mut editor_rects: Vec<Rect> = Vec::with_capacity(pane_count);
        for (pane_idx, &area) in pane_rects.iter().enumerate() {
            let defer_syntax =
                *appearance.syntax_highlight && !pane_view_opts[pane_idx].syntax_highlight;
            let md_state = (self.is_pane_markdown(pane_idx)
                || self.pane_markdown_preview[pane_idx])
                .then_some(self.pane_markdown_preview[pane_idx]);
            let header = show_pane_header(
                ui,
                self.id,
                pane_idx,
                &self.panes[pane_idx],
                &self.lfs_states[pane_idx],
                save_as_open,
                fetching_lfs,
                pane_idx == header_focused,
                *appearance.syntax_highlight,
                defer_syntax,
                md_state,
                area,
                palette,
            );
            editor_rects.push(header.editor_rect);
            if header.ext_clicked {
                open_external_pane = Some(pane_idx);
            }
            if header.markdown_toggled {
                markdown_toggle_pane = Some(pane_idx);
            }
            if let Some(sel) = header.picked_syntax {
                picked_syntax = Some(sel);
            }
            if let Some(show_content) = header.toggled_lfs {
                lfs_toggle = Some((pane_idx, show_content));
            }
        }
        if let Some(pane_idx) = markdown_toggle_pane {
            self.pane_markdown_preview[pane_idx] = !self.pane_markdown_preview[pane_idx];
            self.focused_pane = pane_idx;
            self.needs_focus = true;
            ui.ctx().request_repaint();
        }
        let mut pane_view_opts = pane_view_opts;
        if let Some(sel) = picked_syntax {
            self.set_syntax_selection(sel);
            if !matches!(sel, SyntaxSelection::PlainText) && !*appearance.syntax_highlight {
                *appearance.syntax_highlight = true;
                for opts in &mut pane_view_opts {
                    opts.syntax_highlight = true;
                }
            }
            ui.ctx().request_repaint();
        }
        let editor_keyboard_enabled =
            shortcuts_enabled && !popup_was_open && !egui::Popup::is_any_open(ui.ctx());
        let menu_state = EditorContextMenuState {
            can_undo: self.can_undo(),
            can_redo: self.can_redo(),
        };
        let mut any_context_menu_open = false;
        let mut context_action: Option<(usize, EditorContextAction)> = None;
        let md_keyboard_enabled = editor_keyboard_enabled
            && !self.bar_input_focused()
            && !self.find_focus_pending
            && !self.replace_focus_pending
            && !self.goto_focus_pending;
        for (pane_idx, &editor_rect) in editor_rects.iter().enumerate() {
            if self.pane_markdown_preview[pane_idx] {
                self.show_markdown_preview_pane(
                    ui,
                    pane_idx,
                    editor_rect,
                    appearance.markdown_cache,
                    palette,
                    pane_idx == self.focused_pane,
                    focus_target == Some(pane_idx),
                    focus_target.is_none(),
                    md_keyboard_enabled,
                );
                outputs.push(None);
                continue;
            }
            let pane_id = self.id.with(("pane", pane_idx));
            let prev_ver = self.panes[pane_idx].buf.content_version();
            let view = &self.view;
            let pane = &mut self.panes[pane_idx];
            let mut out = pane.show(
                ui,
                pane_id,
                &font_id,
                font_generation,
                pane_view_opts[pane_idx],
                palette,
                editor_rect,
                focus_target == Some(pane_idx),
                editor_keyboard_enabled,
                menu_state,
                |row| view.decorate_row(pane_idx, row, stale, palette),
            );
            if self.panes[pane_idx].buf.content_version() != prev_ver {
                self.record_pane_edit(pane_idx);
            }
            if focus_target.is_none() && out.focused {
                self.focused_pane = pane_idx;
            }
            any_context_menu_open |= out.context_menu_open;
            if let Some(action) = out.context_action.take() {
                context_action = Some((pane_idx, action));
            }
            any_edited |= out.edited;
            self.last_viewport_h = out.viewport_rect.height().max(est_row_h);
            self.last_row_height = out.row_height;
            outputs.push(Some(out));
        }
        self.editor_context_menu_open = any_context_menu_open;

        let mut pending_action = None;
        let mut clicked_nav = None;
        let mut jump_to_move_nav = None;
        let mut next_hovered_move = if stale {
            None
        } else {
            self.hovered_move_from_editors(ui.ctx(), &outputs)
        };
        for (pair_idx, raw_rect) in link_rects.iter().enumerate() {
            if let (Some(left_out), Some(right_out)) = (&outputs[pair_idx], &outputs[pair_idx + 1])
            {
                let top = left_out.viewport_rect.top().max(right_out.viewport_rect.top());
                let bottom = left_out
                    .viewport_rect
                    .bottom()
                    .min(right_out.viewport_rect.bottom());
                let rect = Rect::from_min_max(
                    Pos2::new(raw_rect.left(), top),
                    Pos2::new(raw_rect.right(), bottom),
                );
                self.paint_link_map(
                    ui,
                    pair_idx,
                    rect,
                    left_out,
                    right_out,
                    palette,
                    stale,
                    &mut pending_action,
                    &mut clicked_nav,
                    &mut jump_to_move_nav,
                    &mut next_hovered_move,
                );
            } else {
                // Keep the draggable split divider visually distinct while either
                // adjacent pane displays rendered Markdown instead of editor lines.
                let top = editor_rects[pair_idx].top().max(editor_rects[pair_idx + 1].top());
                let bottom = editor_rects[pair_idx]
                    .bottom()
                    .min(editor_rects[pair_idx + 1].bottom());
                let rect = Rect::from_min_max(
                    Pos2::new(raw_rect.left(), top),
                    Pos2::new(raw_rect.right(), bottom),
                );
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, 0.0, palette.gutter_bg);
                let border = Stroke::new(1.0_f32, palette.gutter_border);
                painter.line_segment([rect.left_top(), rect.left_bottom()], border);
                painter.line_segment([rect.right_top(), rect.right_bottom()], border);
            }
        }
        if next_hovered_move != self.view.hovered_move {
            self.view.hovered_move = next_hovered_move;
            ui.ctx().request_repaint();
        }

        if self.show_overview_map {
            if let Some(left_out) = &outputs[0] {
                let left_strip = Rect::from_min_max(
                    Pos2::new(left_map_rect.left(), left_out.viewport_rect.top()),
                    Pos2::new(left_map_rect.right(), left_out.viewport_rect.bottom()),
                );
                let left_tab_w = pane_view_opts[0].effective_tab_width();
                self.paint_diffmap(ui, 0, 0, 0, true, left_tab_w, left_strip, left_out, palette);
            } else {
                let left_strip = Rect::from_min_max(
                    Pos2::new(left_map_rect.left(), editor_rects[0].top()),
                    Pos2::new(left_map_rect.right(), editor_rects[0].bottom()),
                );
                ui.painter().rect_filled(left_strip, 0.0, palette.gutter_bg);
            }

            let last_pane = pane_count - 1;
            let last_pair = self.view.pairs.len() - 1;
            if let Some(right_out) = &outputs[last_pane] {
                let right_strip = Rect::from_min_max(
                    Pos2::new(right_map_rect.left(), right_out.viewport_rect.top()),
                    Pos2::new(right_map_rect.right(), right_out.viewport_rect.bottom()),
                );
                let right_tab_w = pane_view_opts[last_pane].effective_tab_width();
                self.paint_diffmap(
                    ui,
                    1,
                    last_pane,
                    last_pair,
                    false,
                    right_tab_w,
                    right_strip,
                    right_out,
                    palette,
                );
            } else {
                let right_strip = Rect::from_min_max(
                    Pos2::new(right_map_rect.left(), editor_rects[last_pane].top()),
                    Pos2::new(right_map_rect.right(), editor_rects[last_pane].bottom()),
                );
                ui.painter().rect_filled(right_strip, 0.0, palette.gutter_bg);
            }
        }

        self.sync_scrolls(ui.ctx(), &outputs);

        if let Some(nav_idx) = jump_to_move_nav {
            self.jump_to_nav(nav_idx);
            self.needs_focus = true;
            ui.ctx().request_repaint();
        } else if let Some(nav_idx) = clicked_nav {
            self.view.active_nav = Some(nav_idx);
            if let Some((pair_idx, left_line, right_line)) = self.nav_chunk_starts(nav_idx) {
                self.panes[pair_idx].move_cursor_to_line(left_line);
                self.panes[pair_idx + 1].move_cursor_to_line(right_line);
            }
        }
        if let Some(pane_idx) = open_external_pane {
            self.open_pane_external(pane_idx, external_editor);
        }
        if let Some((pane_idx, show_content)) = lfs_toggle {
            self.toggle_pane_lfs_content(ui.ctx(), pane_idx, show_content);
            ui.ctx().request_repaint();
        }
        if let Some((pane_idx, action)) = context_action {
            match action {
                EditorContextAction::Undo => {
                    if self.undo_last() {
                        ui.ctx().request_repaint();
                    }
                }
                EditorContextAction::Redo => {
                    if self.redo_last() {
                        ui.ctx().request_repaint();
                    }
                }
                EditorContextAction::CopiedFileName(name) => {
                    self.set_status_message(format!("Copied file name: {name}"));
                    self.focused_pane = pane_idx;
                    self.needs_focus = true;
                }
                EditorContextAction::CopiedFullPath(path) => {
                    self.set_status_message(format!("Copied full path: {path}"));
                    self.focused_pane = pane_idx;
                    self.needs_focus = true;
                }
            }
        }
        if pending_action.is_some_and(|action| self.apply_action(action)) {
            ui.ctx().request_repaint();
        } else if any_edited {
            self.schedule_diff(EDIT_DIFF_DEBOUNCE);
        }
        self.show_toast(ui, toast_anchor_rect, palette);
    }

    fn pane_text_metrics(&self, ui: &Ui, font_id: &FontId, show_line_numbers: bool) -> PaneTextMetrics {
        let char_w = ui.fonts_mut(|f| f.glyph_width(font_id, 'M').max(4.0));
        let scrollbar_reserve = if ui.spacing().scroll.floating {
            0.0
        } else {
            ui.spacing().scroll.allocated_width()
        };
        let max_gutter = self
            .panes
            .iter()
            .map(|p| gutter_width_for_lines(p.buf.editor_line_count(), char_w, show_line_numbers))
            .fold(0.0_f32, f32::max);
        PaneTextMetrics { char_w, max_gutter, scrollbar_reserve }
    }

    /// Lays out the panes and handles dragging the link-map bars between them.
    /// Dragging resizes the two adjacent panes; double-clicking a bar restores the
    /// default split. The result is written to `stored` only when a drag ends.
    fn layout_panes(
        &mut self,
        ui: &Ui,
        full: Rect,
        pane_count: usize,
        min_pane_w: f32,
        stored: &mut DiffPaneSplits,
    ) -> (Rect, Rect, Vec<Rect>, Vec<Rect>) {
        let requested: Vec<f32> = match &self.split_drag {
            Some(drag) if drag.splits.len() + 1 == pane_count => drag.splits.clone(),
            _ => stored.get(pane_count).to_vec(),
        };
        let layout =
            compute_diff_layout(full, pane_count, self.show_overview_map, &requested, min_pane_w);
        let avail = pane_area_width(full.width(), pane_count, self.show_overview_map);
        let can_resize = avail > 0.0 && min_pane_w * pane_count as f32 <= avail;
        let area_left = layout.2[0].left();
        let pointer_x = ui.ctx().pointer_interact_pos().map(|p| p.x);
        let mut any_dragged = false;
        let mut reset = false;
        for (bar, link_rect) in layout.3.iter().enumerate() {
            let resp = ui.interact(
                *link_rect,
                self.id.with(("pane_split", bar)),
                Sense::click_and_drag(),
            );
            if !can_resize {
                continue;
            }
            if resp.hovered() || resp.dragged() {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            }
            if resp.double_clicked() {
                reset = true;
            }
            if !resp.dragged() {
                continue;
            }
            any_dragged = true;
            let Some(px) = pointer_x else { continue };
            if resp.drag_started() || self.split_drag.as_ref().is_none_or(|d| d.bar != bar) {
                self.split_drag = Some(SplitDrag {
                    bar,
                    grab_offset: px - link_rect.left(),
                    splits: effective_pane_splits(&requested, pane_count, avail, min_pane_w),
                });
            }
            if let Some(drag) = &mut self.split_drag {
                let target =
                    (px - drag.grab_offset - area_left - bar as f32 * LINK_MAP_WIDTH) / avail;
                drag_pane_split(&mut drag.splits, bar, target, avail, min_pane_w);
            }
        }
        if !any_dragged {
            if let Some(drag) = self.split_drag.take() {
                stored.set(pane_count, &drag.splits);
            }
        }
        if reset {
            self.split_drag = None;
            stored.set(pane_count, DEFAULT_DIFF_PANE_SPLITS.get(pane_count));
        }
        let current: &[f32] = match &self.split_drag {
            Some(drag) => &drag.splits,
            None => stored.get(pane_count),
        };
        if current == requested.as_slice() {
            layout
        } else {
            ui.ctx().request_repaint();
            compute_diff_layout(full, pane_count, self.show_overview_map, current, min_pane_w)
        }
    }

    fn resolve_view_opts(
        &self,
        ui: &Ui,
        base: EditorViewOptions,
        appearance: &DiffAppearance<'_>,
        font_id: &FontId,
        pane_rects: &[Rect],
    ) -> Vec<EditorViewOptions> {
        let mut opts = base;
        opts.wrap_lines = *appearance.wrap_lines;
        opts.wrap_width = *appearance.wrap_width;
        // Preserve caller-side suppression (such as Frame 0 startup deferral) while
        // still letting the toolbar checkbox toggle the user's setting live.
        opts.syntax_highlight = base.syntax_highlight && *appearance.syntax_highlight;
        if !(opts.wrap_lines && *appearance.wrap_to_window) {
            return vec![opts; pane_rects.len()];
        }
        // Each pane wraps to its own width so a resized split uses all of every pane.
        // The widest gutter is used for all panes so equal-width panes still get the same
        // column count, keeping matching lines aligned row-for-row in the default split.
        let PaneTextMetrics { char_w, max_gutter, scrollbar_reserve } =
            self.pane_text_metrics(ui, font_id, opts.show_line_numbers);
        pane_rects
            .iter()
            .map(|r| EditorViewOptions {
                wrap_width: wrap_cols_for_pane_width(
                    r.width(),
                    max_gutter,
                    char_w,
                    scrollbar_reserve,
                ),
                ..opts
            })
            .collect()
    }

    fn toolbar_status_primary(&self) -> ToolbarStatusPrimary {
        if self.is_loading() {
            if self.loader_fetching_lfs {
                ToolbarStatusPrimary::FetchingLfs
            } else {
                ToolbarStatusPrimary::Loading
            }
        } else if self.diff_pending {
            ToolbarStatusPrimary::Diffing
        } else {
            let count = self.view.nav_items.len();
            let moved = self.view.moved_pair_count();
            let text = if count == 0 {
                format!("Identical ({:.1} ms)", self.diff_elapsed_ms)
            } else {
                let pos = self
                    .view
                    .active_nav
                    .map_or_else(String::new, |i| format!("{}/", i + 1));
                if moved > 0 {
                    format!(
                        "{pos}{count} diffs, {moved} moved ({:.1} ms)",
                        self.diff_elapsed_ms
                    )
                } else {
                    format!("{pos}{count} diffs ({:.1} ms)", self.diff_elapsed_ms)
                }
            };
            let conflicts = self.conflict_count();
            ToolbarStatusPrimary::Summary {
                text,
                conflicts: (conflicts > 0).then(|| format!("{conflicts} conflict(s)")),
            }
        }
    }

    fn show_toolbar(
        &mut self,
        ui: &mut Ui,
        appearance: &mut DiffAppearance<'_>,
        palette: &Palette,
        external_editor: &ExternalEditorConfig,
    ) {
        let mut options_changed = false;
        let mut reload = false;
        let mut cancel_load = false;
        let mut undo = false;
        let mut redo = false;
        let mut save_one = false;
        let mut save_as = false;
        let mut save_all = false;
        let mut open_external: Option<Option<usize>> = None;
        let mut step = 0i32;

        let focused = self.focused_pane.min(self.panes.len().saturating_sub(1));
        let can_undo = self.can_undo();
        let can_redo = self.can_redo();
        let can_save = !self.panes[focused].loading
            && self.panes[focused].can_save()
            && self.panes[focused].buf.is_dirty();
        let save_disabled_hint = if self.panes[focused].loading {
            "Focused pane is still loading"
        } else if self.panes[focused].read_only {
            "Focused pane is read-only"
        } else if self.panes[focused].save_path.is_none() {
            "Focused pane has no file path (use Save As...)"
        } else {
            "No unsaved edits in focused pane"
        };
        let any_dirty = self.has_unsaved_changes();
        let has_files = self.sources.iter().any(Option::is_some);
        let any_on_disk = self.panes.iter().any(|p| p.path.is_some());
        let pane_count = self.panes.len();
        let status_primary = self.toolbar_status_primary();
        let mut status_drawn_inline = false;

        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!self.view.nav_items.is_empty(), Button::new("Prev"))
                .on_hover_text("Jump to previous change (Alt+Up / Ctrl+E)")
                .on_disabled_hover_text("No differences to navigate")
                .clicked()
            {
                step = -1;
            }
            if ui
                .add_enabled(!self.view.nav_items.is_empty(), Button::new("Next"))
                .on_hover_text("Jump to next change (Alt+Down / Ctrl+D)")
                .on_disabled_hover_text("No differences to navigate")
                .clicked()
            {
                step = 1;
            }
            ui.separator();
            if ui
                .add_enabled(can_undo, Button::new("Undo"))
                .on_hover_text("Undo last edit across panes (Ctrl+Z)")
                .on_disabled_hover_text("Nothing to undo")
                .clicked()
            {
                undo = true;
            }
            if ui
                .add_enabled(can_redo, Button::new("Redo"))
                .on_hover_text("Redo last undone edit (Ctrl+Shift+Z / Ctrl+Y)")
                .on_disabled_hover_text("Nothing to redo")
                .clicked()
            {
                redo = true;
            }
            if ui
                .add_enabled(can_save, Button::new("Save"))
                .on_hover_text("Save focused file (Ctrl+S)")
                .on_disabled_hover_text(save_disabled_hint)
                .clicked()
            {
                save_one = true;
            }
            if ui
                .add_enabled(
                    !self.panes[focused].loading
                        && self.has_loaded[focused]
                        && self.save_as_rx.is_none(),
                    Button::new("Save As..."),
                )
                .on_hover_text("Save focused file to a new path (Ctrl+Shift+S)")
                .on_disabled_hover_text("Unavailable until loaded or while Save As dialog is open")
                .clicked()
            {
                save_as = true;
            }
            if ui
                .add_enabled(any_dirty, Button::new("Save All"))
                .on_hover_text("Save all modified files in this tab (Ctrl+Shift+L)")
                .on_disabled_hover_text("No unsaved edits in this tab")
                .clicked()
            {
                save_all = true;
            }
            if has_files
                && ui
                    .button("Reload")
                    .on_hover_text("Reload files from disk (Ctrl+R / F5)")
                    .clicked()
            {
                reload = true;
            }
            ui.menu_button("Open External", |ui| {
                for (idx, pane) in self.panes.iter().enumerate().take(pane_count) {
                    let side = pane_side_name(pane_count, idx);
                    let has_path = pane.path.is_some();
                    let label = format!("Edit {side} in external editor");
                    let resp = ui
                        .add_enabled(has_path, Button::new(label))
                        .on_disabled_hover_text("No file on disk to open externally");
                    if resp.clicked() {
                        open_external = Some(Some(idx));
                        ui.close();
                    }
                }
                ui.separator();
                if ui
                    .add_enabled(any_on_disk, Button::new("Edit All in external editor"))
                    .on_disabled_hover_text("No files on disk to open externally")
                    .clicked()
                {
                    open_external = Some(None);
                    ui.close();
                }
            })
            .response
            .on_hover_text("Open file(s) in an external editor (Alt+E for focused pane)");
            if ui
                .selectable_label(self.find_open, "Find")
                .on_hover_text("Find and replace text in focused pane (Ctrl+F / Ctrl+H)")
                .clicked()
            {
                if self.find_open {
                    self.close_find_bar();
                } else {
                    self.pane_markdown_preview[focused] = false;
                    self.find_open = true;
                    self.find_focus_pending = true;
                }
            }
            ui.separator();

            show_toolbar_combo(ui, 92.0, |ui, width| {
                ComboBox::from_id_salt(self.id.with("algo"))
                    .selected_text(self.options.algorithm.label())
                    .width(width)
                    .truncate()
                    .show_ui(ui, |ui| {
                        for choice in [DiffAlgorithmChoice::Histogram, DiffAlgorithmChoice::Myers] {
                            if ui
                                .selectable_value(&mut self.options.algorithm, choice, choice.label())
                                .on_hover_text(choice.description())
                                .changed()
                            {
                                options_changed = true;
                            }
                        }
                    })
                    .response
                    .on_hover_text(
                        "Diff algorithm: Histogram anchors on rare lines for cleaner code diffs; Myers finds the shortest edit script",
                    );
            });
            show_toolbar_combo(ui, 124.0, |ui, width| {
                ComboBox::from_id_salt(self.id.with("move_detect"))
                    .selected_text(self.options.move_detection.toolbar_label())
                    .width(width)
                    .truncate()
                    .show_ui(ui, |ui| {
                        for mode in MoveDetectionMode::ALL {
                            if ui
                                .selectable_value(
                                    &mut self.options.move_detection,
                                    mode,
                                    mode.label(),
                                )
                                .on_hover_text(mode.description())
                                .changed()
                            {
                                options_changed = true;
                            }
                        }
                    })
                    .response
                    .on_hover_text(
                        "Move detection: highlight blocks of lines moved to a different location in the file",
                    );
            });
            show_toolbar_combo(ui, 136.0, |ui, width| {
                ComboBox::from_id_salt(self.id.with("ws_mode"))
                    .selected_text(self.options.whitespace_mode.toolbar_label())
                    .width(width)
                    .truncate()
                    .show_ui(ui, |ui| {
                        for mode in WhitespaceMode::ALL {
                            if ui
                                .selectable_value(&mut self.options.whitespace_mode, mode, mode.label())
                                .on_hover_text(mode.description())
                                .changed()
                            {
                                options_changed = true;
                            }
                        }
                    })
                    .response
                    .on_hover_text("Control how whitespace differences are handled when comparing lines");
            });
            show_wrap_toolbar_combo(ui, self.id, appearance);
            ui.checkbox(&mut self.view.show_inline, "Inline diff")
                .on_hover_text("Highlight changed words and tokens within modified lines");
            ui.checkbox(&mut self.lock_scroll, "Lock scroll")
                .on_hover_text("Keep panes scrolled in sync across matching lines");
            if (self.has_any_markdown_pane() || self.any_markdown_preview())
                && ui
                    .selectable_label(self.any_markdown_preview(), "Markdown")
                    .on_hover_text("Toggle rendered Markdown preview for all panes (Alt+M)")
                    .clicked()
            {
                self.toggle_all_markdown_preview();
            }
            ui.separator();
            let ui_toggle_label = if self.ui_toolbar_open { "UI v" } else { "UI >" };
            if ui
                .selectable_label(self.ui_toolbar_open, ui_toggle_label)
                .on_hover_text(
                    "Show or hide UI toolbar (theme, diff colors, font, font size, syntax highlighting)",
                )
                .clicked()
            {
                self.ui_toolbar_open = !self.ui_toolbar_open;
            }

            status_drawn_inline = status_primary.try_show_inline(ui, palette, &mut cancel_load);
        });

        if !status_drawn_inline {
            status_primary.show_wrapped_row(ui, palette, &mut cancel_load);
        }

        if cancel_load && self.cancel_active_load() {
            self.needs_focus = true;
            ui.ctx().request_repaint();
        }
        if step != 0 {
            self.step_nav(step);
            self.needs_focus = true;
        }
        if undo && self.undo_last() {
            ui.ctx().request_repaint();
        }
        if redo && self.redo_last() {
            ui.ctx().request_repaint();
        }
        if save_one {
            self.save_focused();
            if self.has_modal_open() {
                ui.ctx().request_repaint();
            } else {
                self.needs_focus = true;
            }
        }
        if save_as {
            self.start_save_as(ui.ctx());
        }
        if save_all {
            self.save_all();
            if self.has_modal_open() {
                ui.ctx().request_repaint();
            } else {
                self.needs_focus = true;
            }
        }
        if let Some(target) = open_external {
            match target {
                Some(idx) => self.open_pane_external(idx, external_editor),
                None => self.open_all_external(external_editor),
            }
        }
        if reload {
            self.request_reload(ui.ctx());
            if !self.has_modal_open() {
                self.needs_focus = true;
            }
        }
        if options_changed {
            self.schedule_diff(Duration::ZERO);
        }
    }

    fn show_ui_toolbar(
        &self,
        ui: &mut Ui,
        appearance: &mut DiffAppearance<'_>,
        palette: &Palette,
    ) {
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            show_appearance_controls(ui, self.id, appearance, palette);
        });
    }

    fn show_find_bar(&mut self, ui: &mut Ui, palette: &Palette, shortcuts_enabled: bool) {
        let mut run_search = None;
        let mut do_replace_one = false;
        let mut do_replace_all = false;
        let mut close = false;
        let mut any_input_focused = false;
        let focused_idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
        let pane_ro = !self.panes[focused_idx].is_editable();

        ui.horizontal(|ui| {
            ui.label(format!("Find in {}:", self.panes[focused_idx].label));
            let resp = ui
                .add(
                    TextEdit::singleline(&mut self.find_query)
                        .id(self.id.with("find_input"))
                        .desired_width(220.0)
                        .hint_text("Search text..."),
                )
                .on_hover_text("Text to search for in focused pane (Enter for next, Shift+Enter for previous)");
            if self.find_focus_pending {
                resp.request_focus();
                self.find_focus_pending = false;
                any_input_focused = true;
            }
            any_input_focused |= resp.has_focus();
            if ui.is_enabled()
                && shortcuts_enabled
                && resp.lost_focus()
                && ui.input(|i| i.key_pressed(Key::Enter))
            {
                run_search = Some(ui.input(|i| i.modifiers.shift));
                resp.request_focus();
                any_input_focused = true;
            }
            if ui
                .button("Next")
                .on_hover_text("Find next match (Enter / F3)")
                .clicked()
            {
                run_search = Some(false);
            }
            if ui
                .button("Prev")
                .on_hover_text("Find previous match (Shift+Enter / Shift+F3)")
                .clicked()
            {
                run_search = Some(true);
            }
            if ui
                .selectable_label(self.find_replace_mode, "Replace")
                .on_hover_text("Toggle Replace controls (Ctrl+H)")
                .clicked()
            {
                self.find_replace_mode = !self.find_replace_mode;
                if self.find_replace_mode {
                    self.replace_focus_pending = true;
                }
            }
            ui.checkbox(&mut self.find_case_sensitive, "Match case")
                .on_hover_text("Match exact letter casing when searching");
            if self.find_not_found {
                ui.label(RichText::new("No match").color(palette.status_error));
            }
            if ui
                .button("×")
                .on_hover_text("Close Find bar (Escape)")
                .clicked()
                || (ui.is_enabled()
                    && shortcuts_enabled
                    && ui.input_mut(crate::escape_shortcut_pressed))
            {
                close = true;
            }
        });
        if self.find_replace_mode && !close {
            ui.horizontal(|ui| {
                ui.label("Replace with:");
                let resp = ui
                    .add(
                        TextEdit::singleline(&mut self.replace_query)
                            .id(self.id.with("replace_input"))
                            .desired_width(220.0)
                            .hint_text("Replacement text..."),
                    )
                    .on_hover_text("Replacement text (Enter to replace current match)");
                if self.replace_focus_pending {
                    resp.request_focus();
                    self.replace_focus_pending = false;
                    any_input_focused = true;
                }
                any_input_focused |= resp.has_focus();
                if ui.is_enabled()
                    && shortcuts_enabled
                    && resp.lost_focus()
                    && ui.input(|i| i.key_pressed(Key::Enter))
                {
                    do_replace_one = true;
                    resp.request_focus();
                    any_input_focused = true;
                }
                let can_replace = !pane_ro && !self.find_query.is_empty();
                let disabled_hint = if pane_ro {
                    "Focused pane is read-only"
                } else {
                    "Enter search text first"
                };
                if ui
                    .add_enabled(can_replace, Button::new("Replace"))
                    .on_hover_text("Replace current match and advance to next (Enter in Replace box)")
                    .on_disabled_hover_text(disabled_hint)
                    .clicked()
                {
                    do_replace_one = true;
                }
                if ui
                    .add_enabled(can_replace, Button::new("Replace All"))
                    .on_hover_text("Replace all matches in focused pane")
                    .on_disabled_hover_text(disabled_hint)
                    .clicked()
                {
                    do_replace_all = true;
                }
            });
        }
        self.find_input_focused = any_input_focused;

        if do_replace_all {
            self.replace_all();
        } else if do_replace_one {
            self.replace_one();
        } else if let Some(backwards) = run_search {
            if self.find_query.is_empty() {
                self.find_not_found = false;
            } else {
                self.run_find(backwards);
            }
        }
        if close {
            self.close_find_bar();
        }
    }

    fn show_goto_line_bar(&mut self, ui: &mut Ui, palette: &Palette, shortcuts_enabled: bool) {
        let mut submit = false;
        let mut close = false;
        let mut input_focused = false;
        let focused_idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
        let line_count = self.panes[focused_idx].buf.editor_line_count();
        let current_line = self.panes[focused_idx].cursor.line + 1;

        ui.horizontal(|ui| {
            ui.label(format!(
                "Go to line in {} (1–{}):",
                self.panes[focused_idx].label, line_count
            ));
            let resp = ui
                .add(
                    TextEdit::singleline(&mut self.goto_input)
                        .id(self.id.with("goto_line_input"))
                        .desired_width(140.0)
                        .hint_text(format!("{current_line} (line or line:col)")),
                )
                .on_hover_text("Line number (1-based) or line:col in focused pane (Enter to jump, Escape to close)");
            if resp.changed() {
                self.goto_invalid = false;
            }
            if self.goto_focus_pending {
                resp.request_focus();
                self.goto_focus_pending = false;
                input_focused = true;
            }
            input_focused |= resp.has_focus();
            if ui.is_enabled()
                && shortcuts_enabled
                && resp.lost_focus()
                && ui.input(|i| i.key_pressed(Key::Enter))
            {
                if self.goto_input.trim().is_empty() {
                    close = true;
                } else {
                    submit = true;
                }
            }
            let can_go = !self.goto_input.trim().is_empty();
            if ui
                .add_enabled(can_go, Button::new("Go"))
                .on_hover_text("Jump to line number (Enter)")
                .on_disabled_hover_text("Enter a line number first")
                .clicked()
            {
                submit = true;
            }
            if self.goto_invalid {
                ui.label(
                    RichText::new(format!("Enter a line number (1–{line_count}) or line:col"))
                        .color(palette.status_error),
                );
            }
            if ui
                .button("×")
                .on_hover_text("Close Go to Line bar (Escape)")
                .clicked()
                || (ui.is_enabled()
                    && shortcuts_enabled
                    && ui.input_mut(crate::escape_shortcut_pressed))
            {
                close = true;
            }
        });
        self.goto_input_focused = input_focused;

        if close {
            self.close_goto_line_bar();
        } else if submit && !self.run_goto_line() {
            self.goto_focus_pending = true;
            self.goto_input_focused = true;
            ui.ctx().request_repaint();
        }
    }

    fn hovered_move_from_editors(
        &self,
        ctx: &egui::Context,
        outputs: &[Option<PaneRenderOutput>],
    ) -> Option<(usize, usize)> {
        let pos = ctx.pointer_hover_pos()?;
        for (pane_idx, out_opt) in outputs.iter().enumerate() {
            let Some(out) = out_opt else {
                continue;
            };
            if !out.viewport_rect.contains(pos) {
                continue;
            }
            let vis_row = (pos.y - out.viewport_rect.top() + out.used_scroll_y) / out.row_height;
            if vis_row < 0.0 {
                return None;
            }
            let line = self.panes[pane_idx]
                .visual_row_to_fractional_line(vis_row)
                .floor()
                .max(0.0) as usize;
            let check_pair = |pair_idx: usize, left_side: bool| -> Option<(usize, usize)> {
                let chunks = self.view.pairs.get(pair_idx)?;
                let idx = chunks.partition_point(|c| {
                    let r = c.side(left_side);
                    r.end < line || (r.end == line && !r.is_empty())
                });
                for chunk in chunks.iter().skip(idx) {
                    let range = chunk.side(left_side);
                    if range.start > line {
                        break;
                    }
                    if range.contains(&line) {
                        if let Some(m) = chunk.moved {
                            return Some((pair_idx, m.move_id));
                        }
                    }
                }
                None
            };
            if pane_idx < self.view.pairs.len() {
                if let Some(found) = check_pair(pane_idx, true) {
                    return Some(found);
                }
            }
            if pane_idx > 0 {
                if let Some(found) = check_pair(pane_idx - 1, false) {
                    return Some(found);
                }
            }
            return None;
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_link_map(
        &self,
        ui: &mut Ui,
        pair_idx: usize,
        rect: Rect,
        left_out: &PaneRenderOutput,
        right_out: &PaneRenderOutput,
        palette: &Palette,
        stale: bool,
        pending_action: &mut Option<HunkAction>,
        clicked_nav: &mut Option<usize>,
        jump_to_move_nav: &mut Option<usize>,
        next_hovered_move: &mut Option<(usize, usize)>,
    ) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, palette.link_map_bg);
        painter.line_segment(
            [rect.left_top(), rect.left_bottom()],
            Stroke::new(1.0_f32, palette.gutter_border),
        );
        painter.line_segment(
            [rect.right_top(), rect.right_bottom()],
            Stroke::new(1.0_f32, palette.gutter_border),
        );

        let chunks = &self.view.pairs[pair_idx];
        let left_pane = &self.panes[pair_idx];
        let right_pane = &self.panes[pair_idx + 1];
        let left_scroll = left_out.used_scroll_y;
        let right_scroll = right_out.used_scroll_y;
        let row_h = left_out.row_height;
        let left_vis =
            left_pane.visible_logical_lines(left_scroll, left_out.viewport_rect.height(), row_h);
        let right_vis =
            right_pane.visible_logical_lines(right_scroll, right_out.viewport_rect.height(), row_h);
        let l_idx = visible_chunk_indices(chunks, left_vis, true);
        let r_idx = visible_chunk_indices(chunks, right_vis, false);

        let active_pc = self.view.active_nav.and_then(|n| self.view.nav_items.get(n).copied());
        let highlighted_move = self.view.highlighted_move();
        let left_ro = !left_pane.is_editable();
        let right_ro = !right_pane.is_editable();
        let x0 = rect.left();
        let x1 = rect.right();

        struct VisibleChunkSpan {
            chunk_idx: usize,
            left_y: (f32, f32),
            right_y: (f32, f32),
        }
        let mut visible_spans: Vec<VisibleChunkSpan> = Vec::new();
        let mut visible_move_sources: Vec<usize> = Vec::new();
        for_each_visible_chunk(l_idx, r_idx, |chunk_idx| {
            let chunk = &chunks[chunk_idx];
            let (ly0, ly1) =
                chunk_y_span(left_pane, &chunk.left, left_out.viewport_rect.top(), left_scroll, row_h);
            let (ry0, ry1) = chunk_y_span(
                right_pane,
                &chunk.right,
                right_out.viewport_rect.top(),
                right_scroll,
                row_h,
            );
            if let Some(m) = chunk.moved {
                let src_idx = if chunk.kind == ChunkKind::Delete {
                    chunk_idx
                } else {
                    m.partner_chunk
                };
                if !visible_move_sources.contains(&src_idx) {
                    visible_move_sources.push(src_idx);
                }
            } else {
                let visual = link_chunk_visual(chunk);
                let active = active_pc == Some((pair_idx, chunk_idx));
                draw_bezier_ribbon(
                    &painter,
                    x0,
                    x1,
                    (ly0, ly1),
                    (ry0, ry1),
                    palette.link_fill(visual, active),
                    Stroke::new(
                        if active { 1.6_f32 } else { 1.0_f32 },
                        palette.link_stroke(visual, active),
                    ),
                );

                let band_rect = Rect::from_min_max(
                    Pos2::new(x0, ly0.min(ry0).max(rect.top())),
                    Pos2::new(x1, ly1.max(ry1).min(rect.bottom())),
                );
                if band_rect.height() >= 2.0
                    && ui
                        .interact(
                            band_rect,
                            self.id.with(("band", pair_idx, chunk_idx)),
                            Sense::click(),
                        )
                        .clicked()
                {
                    *clicked_nav = self.view.nav_index_of(pair_idx, chunk_idx);
                }
            }
            visible_spans.push(VisibleChunkSpan {
                chunk_idx,
                left_y: (ly0, ly1),
                right_y: (ry0, ry1),
            });
        });

        // Paint source-to-destination move curves for all moved pairs with at least
        // one visible end (drawing the hovered/active curve last so it sits on top).
        self.paint_move_ribbons(
            ui,
            &painter,
            pair_idx,
            rect,
            left_out,
            right_out,
            &visible_move_sources,
            highlighted_move,
            palette,
            stale,
            clicked_nav,
            next_hovered_move,
        );

        if !stale {
            let mut left_cursor = SideButtonCursor::new();
            let mut right_cursor = SideButtonCursor::new();
            for VisibleChunkSpan {
                chunk_idx,
                left_y,
                right_y,
            } in visible_spans
            {
                let chunk = &chunks[chunk_idx];
                if !chunk.left.is_empty() && left_y.1 >= rect.top() && left_y.0 <= rect.bottom() {
                    let layout = layout_side_buttons(
                        rect,
                        true,
                        left_y,
                        chunk.right.is_empty(),
                        left_ro,
                        right_ro,
                        chunk.moved.is_some(),
                        &mut left_cursor,
                    );
                    if let Some(action) = paint_side_hunk_buttons(
                        ui,
                        self.id,
                        rect,
                        pair_idx,
                        chunk_idx,
                        true,
                        &layout,
                        palette,
                    ) {
                        *pending_action = Some(action);
                    }
                    if let Some(jump_rect) = layout.move_jump {
                        self.paint_side_move_jump(
                            ui,
                            rect,
                            pair_idx,
                            chunk_idx,
                            true,
                            jump_rect,
                            palette,
                            jump_to_move_nav,
                            next_hovered_move,
                        );
                    }
                }
                if !chunk.right.is_empty()
                    && right_y.1 >= rect.top()
                    && right_y.0 <= rect.bottom()
                {
                    let layout = layout_side_buttons(
                        rect,
                        false,
                        right_y,
                        chunk.left.is_empty(),
                        right_ro,
                        left_ro,
                        chunk.moved.is_some(),
                        &mut right_cursor,
                    );
                    if let Some(action) = paint_side_hunk_buttons(
                        ui,
                        self.id,
                        rect,
                        pair_idx,
                        chunk_idx,
                        false,
                        &layout,
                        palette,
                    ) {
                        *pending_action = Some(action);
                    }
                    if let Some(jump_rect) = layout.move_jump {
                        self.paint_side_move_jump(
                            ui,
                            rect,
                            pair_idx,
                            chunk_idx,
                            false,
                            jump_rect,
                            palette,
                            jump_to_move_nav,
                            next_hovered_move,
                        );
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_move_ribbons(
        &self,
        ui: &mut Ui,
        painter: &egui::Painter,
        pair_idx: usize,
        rect: Rect,
        left_out: &PaneRenderOutput,
        right_out: &PaneRenderOutput,
        visible_move_sources: &[usize],
        highlighted_move: Option<(usize, usize)>,
        palette: &Palette,
        stale: bool,
        clicked_nav: &mut Option<usize>,
        next_hovered_move: &mut Option<(usize, usize)>,
    ) {
        if visible_move_sources.is_empty() {
            return;
        }
        let chunks = &self.view.pairs[pair_idx];
        let row_h = left_out.row_height;
        let x0 = rect.left();
        let x1 = rect.right();
        let xm = (x0 + x1) * 0.5;

        struct MoveRibbonGeometry {
            move_id: usize,
            visual: ChunkVisual,
            clamped_l: (f32, f32),
            clamped_r: (f32, f32),
        }

        let mut ribbons: Vec<MoveRibbonGeometry> = Vec::with_capacity(visible_move_sources.len());
        for &src_idx in visible_move_sources {
            let Some(src_chunk) = chunks.get(src_idx) else {
                continue;
            };
            let Some(m) = src_chunk.moved else {
                continue;
            };
            let dst_idx = m.partner_chunk;
            let Some(dst_chunk) = chunks.get(dst_idx) else {
                continue;
            };
            let raw_l = chunk_y_span(
                &self.panes[pair_idx],
                &src_chunk.left,
                left_out.viewport_rect.top(),
                left_out.used_scroll_y,
                row_h,
            );
            let raw_r = chunk_y_span(
                &self.panes[pair_idx + 1],
                &dst_chunk.right,
                right_out.viewport_rect.top(),
                right_out.used_scroll_y,
                row_h,
            );
            let l_visible = raw_l.1 >= rect.top() && raw_l.0 <= rect.bottom();
            let r_visible = raw_r.1 >= rect.top() && raw_r.0 <= rect.bottom();
            if !l_visible && !r_visible {
                continue;
            }

            if !stale {
                let mut interact_end = |visible: bool,
                                        x_min: f32,
                                        x_max: f32,
                                        span: (f32, f32),
                                        idx: usize,
                                        chunk: &DiffChunk,
                                        partner: &DiffChunk| {
                    if !visible {
                        return;
                    }
                    let hit = Rect::from_min_max(
                        Pos2::new(x_min, span.0.max(rect.top())),
                        Pos2::new(x_max, span.1.min(rect.bottom())),
                    );
                    if hit.height() >= 2.0 {
                        let resp = ui
                            .interact(hit, self.id.with(("band", pair_idx, idx)), Sense::click())
                            .on_hover_text(move_band_tooltip(chunk, partner, m.edited));
                        if resp.hovered() {
                            *next_hovered_move = Some((pair_idx, m.move_id));
                        }
                        if resp.clicked() {
                            *clicked_nav = self.view.nav_index_of(pair_idx, idx);
                        }
                    }
                };
                // Keep left and right hit bands strictly on their respective halves so a
                // one-end-visible move never occludes opposite-side moves or unmoved chunks.
                interact_end(l_visible, x0, xm, raw_l, src_idx, src_chunk, dst_chunk);
                interact_end(r_visible, xm, x1, raw_r, dst_idx, dst_chunk, src_chunk);
            }

            let visual = if src_chunk.conflict || dst_chunk.conflict {
                ChunkVisual::Conflict
            } else {
                ChunkVisual::Moved
            };
            ribbons.push(MoveRibbonGeometry {
                move_id: m.move_id,
                visual,
                clamped_l: clamp_offscreen_move_span(raw_l, rect),
                clamped_r: clamp_offscreen_move_span(raw_r, rect),
            });
        }

        let active_move = if stale {
            self.view.active_move()
        } else {
            next_hovered_move.or(highlighted_move)
        };
        for pass_active in [false, true] {
            for r in &ribbons {
                let is_active = active_move == Some((pair_idx, r.move_id));
                if is_active != pass_active {
                    continue;
                }
                draw_bezier_ribbon(
                    painter,
                    x0,
                    x1,
                    r.clamped_l,
                    r.clamped_r,
                    palette.link_fill(r.visual, is_active),
                    Stroke::new(
                        if is_active { 1.8_f32 } else { 1.0_f32 },
                        palette.link_stroke(r.visual, is_active),
                    ),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_side_move_jump(
        &self,
        ui: &mut Ui,
        rect: Rect,
        pair_idx: usize,
        chunk_idx: usize,
        is_left: bool,
        btn_rect: Rect,
        palette: &Palette,
        jump_to_move_nav: &mut Option<usize>,
        next_hovered_move: &mut Option<(usize, usize)>,
    ) {
        let chunks = &self.view.pairs[pair_idx];
        let Some(m) = chunks[chunk_idx].moved else {
            return;
        };
        let Some(partner) = chunks.get(m.partner_chunk) else {
            return;
        };
        let partner_range = if is_left { &partner.right } else { &partner.left };
        let (clicked, hovered) = paint_move_jump_button(
            ui,
            self.id,
            rect,
            pair_idx,
            chunk_idx,
            m.partner_chunk,
            is_left,
            btn_rect,
            partner_range,
            m.edited,
            palette,
        );
        if hovered {
            *next_hovered_move = Some((pair_idx, m.move_id));
        }
        if clicked {
            *jump_to_move_nav = self.view.nav_index_of(pair_idx, m.partner_chunk);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_diffmap(
        &mut self,
        ui: &mut Ui,
        cache_slot: usize,
        pane_idx: usize,
        pair_idx: usize,
        left_side: bool,
        tab_width: usize,
        rect: Rect,
        out: &PaneRenderOutput,
        palette: &Palette,
    ) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, palette.link_map_bg);
        let height = rect.height().max(1.0);
        let buckets_len = height.ceil() as usize;
        let pane_rev = self.panes[pane_idx].buf.content_version();
        let total_vis_usize = self.panes[pane_idx].total_visual_rows().max(1);
        let total_vis = total_vis_usize as f32;
        let pane_wrap = self.last_wrap_width.get(pane_idx).copied().flatten();

        let cache = &mut self.diffmap_cache[cache_slot];
        if cache.generation != self.view.applied_generation
            || cache.pane_revision != pane_rev
            || cache.wrap_width != pane_wrap
            || cache.tab_width != tab_width
            || cache.total_vis_rows != total_vis_usize
            || cache.buckets_len != buckets_len
        {
            cache.generation = self.view.applied_generation;
            cache.pane_revision = pane_rev;
            cache.wrap_width = pane_wrap;
            cache.tab_width = tab_width;
            cache.total_vis_rows = total_vis_usize;
            cache.buckets_len = buckets_len;
            cache.runs = rasterize_diffmap(
                &self.panes[pane_idx],
                &self.view.pairs[pair_idx],
                left_side,
                total_vis,
                height,
                buckets_len,
            );
        }

        for &(row, end, kind) in &cache.runs {
            let r = Rect::from_min_max(
                Pos2::new(rect.left() + 1.0, rect.top() + row as f32),
                Pos2::new(rect.right() - 1.0, rect.top() + end as f32),
            );
            painter.rect_filled(r, 0.0, palette.map_color(kind));
        }

        let total_px = (total_vis * out.row_height).max(out.viewport_rect.height());
        let thumb_top = rect.top() + (out.used_scroll_y / total_px) * height;
        let thumb_h =
            ((out.viewport_rect.height() / total_px) * height).clamp(12.0_f32.min(height), height);
        let thumb_rect = Rect::from_min_size(Pos2::new(rect.left(), thumb_top), vec2(rect.width(), thumb_h));
        painter.rect_filled(
            thumb_rect,
            1.0,
            if palette.dark {
                crate::theme::translucent(255, 255, 255, 42)
            } else {
                crate::theme::translucent(0, 0, 0, 36)
            },
        );

        let resp = ui
            .interact(rect, self.id.with(("diffmap", pane_idx)), Sense::click_and_drag())
            .on_hover_cursor(CursorIcon::PointingHand);
        if let Some(pointer) = resp.interact_pointer_pos().filter(|_| resp.clicked() || resp.dragged()) {
            let frac = ((pointer.y - rect.top()) / height).clamp(0.0, 1.0);
            let target = (frac * total_px - out.viewport_rect.height() * 0.5).clamp(0.0, out.max_scroll_y);
            self.panes[pane_idx].set_scroll_y(target);
            ui.ctx().request_repaint();
        }
    }

    fn sync_scrolls(&mut self, ctx: &egui::Context, outputs: &[Option<PaneRenderOutput>]) {
        if !self.lock_scroll {
            self.snapshot_scrolls();
            return;
        }
        let moved_y = (0..self.panes.len())
            .filter(|&i| outputs[i].is_some())
            .map(|i| (i, (self.panes[i].scroll_y - self.last_scroll_y[i]).abs()))
            .filter(|&(_, d)| d > 0.05)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i);
        let moved_x = (0..self.panes.len())
            .filter(|&i| outputs[i].is_some())
            .map(|i| (i, (self.panes[i].scroll_x - self.last_scroll_x[i]).abs()))
            .filter(|&(_, d)| d > 0.05)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i);

        let mut adjusted = false;
        if let Some(src) = moved_y {
            if let Some(src_out) = &outputs[src] {
                let row_h = src_out.row_height;
                let src_scroll = self.panes[src].scroll_y;
                let src_max = src_out.max_scroll_y;
                let src_vh = src_out.viewport_rect.height();
                let bias_frac = scroll_anchor_bias(src_scroll, src_max, src_vh);
                let at_bottom = src_max > 0.0 && src_scroll >= src_max - 0.5;
                let src_anchor = self.panes[src]
                    .visual_row_to_fractional_line((src_scroll + src_vh * bias_frac) / row_h);
                let mut anchor_line = src_anchor;
                for (i, out_opt) in outputs.iter().enumerate().skip(src + 1) {
                    anchor_line =
                        map_scroll_anchor(&self.view.pairs[i - 1], anchor_line, true, at_bottom);
                    let Some(out) = out_opt else {
                        continue;
                    };
                    let vis_row = self.panes[i].fractional_line_to_visual_row(anchor_line);
                    let target = (vis_row * out.row_height - out.viewport_rect.height() * bias_frac)
                        .clamp(0.0, out.max_scroll_y);
                    if (self.panes[i].scroll_y - target).abs() > 0.5 {
                        self.panes[i].set_scroll_y(target);
                        adjusted = true;
                    }
                }
                anchor_line = src_anchor;
                for (i, out_opt) in outputs.iter().enumerate().take(src).rev() {
                    anchor_line =
                        map_scroll_anchor(&self.view.pairs[i], anchor_line, false, at_bottom);
                    let Some(out) = out_opt else {
                        continue;
                    };
                    let vis_row = self.panes[i].fractional_line_to_visual_row(anchor_line);
                    let target = (vis_row * out.row_height - out.viewport_rect.height() * bias_frac)
                        .clamp(0.0, out.max_scroll_y);
                    if (self.panes[i].scroll_y - target).abs() > 0.5 {
                        self.panes[i].set_scroll_y(target);
                        adjusted = true;
                    }
                }
            }
        }
        if let Some(src) = moved_x {
            let target_x = self.panes[src].scroll_x;
            for (i, (pane, out_opt)) in self.panes.iter_mut().zip(outputs).enumerate() {
                if i != src {
                    if let Some(out) = out_opt {
                        let clamped = target_x.clamp(0.0, out.max_scroll_x);
                        if (pane.scroll_x - clamped).abs() > 0.5 {
                            pane.set_scroll_x(clamped);
                            adjusted = true;
                        }
                    }
                }
            }
        }
        self.snapshot_scrolls();
        if adjusted {
            ctx.request_repaint();
        }
    }

    pub fn any_markdown_preview(&self) -> bool {
        self.pane_markdown_preview.iter().any(|&on| on)
    }

    #[cfg(test)]
    pub(crate) fn is_pane_markdown_preview(&self, pane_idx: usize) -> bool {
        self.pane_markdown_preview
            .get(pane_idx)
            .copied()
            .unwrap_or(false)
    }

    fn is_pane_markdown(&self, pane_idx: usize) -> bool {
        let pane = &self.panes[pane_idx];
        if (pane.syntax.has_resolved_target()
            || matches!(pane.syntax.selection(), SyntaxSelection::Syntax(_)))
            && is_markdown_syntax_name(pane.syntax.syntax_name())
        {
            return true;
        }
        if pane.path.as_deref().is_some_and(is_markdown_path) {
            return true;
        }
        self.sources
            .get(pane_idx)
            .and_then(|s| s.as_ref())
            .is_some_and(pane_source_is_markdown)
    }

    fn has_any_markdown_pane(&self) -> bool {
        (0..self.panes.len()).any(|i| self.is_pane_markdown(i))
    }

    fn toggle_all_markdown_preview(&mut self) {
        let next = !self.any_markdown_preview();
        self.pane_markdown_preview.fill(next);
        self.needs_focus = true;
    }

    fn pane_base_dir(&self, pane_idx: usize) -> Option<&Path> {
        if let Some(parent) = self.panes[pane_idx].path.as_deref().and_then(Path::parent) {
            return Some(parent);
        }
        match self.sources.get(pane_idx).and_then(|s| s.as_ref()) {
            Some(PaneSource::File(p)) => p.parent(),
            Some(PaneSource::GitBlob { syntax_hint, .. }) => syntax_hint.parent(),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_markdown_preview_pane(
        &mut self,
        ui: &mut Ui,
        pane_idx: usize,
        editor_rect: Rect,
        markdown_cache: &mut MarkdownCache,
        palette: &Palette,
        is_focused_pane: bool,
        take_focus: bool,
        allow_sync_focus_from_tab: bool,
        keyboard_enabled: bool,
    ) {
        ui.painter().rect_filled(editor_rect, 0.0, palette.editor_bg);
        let scroll_id = self.pane_markdown_scroll_ids[pane_idx];
        let focus_id = self.id.with(("md_preview_focus", scroll_id));
        let clicked_pane = ui.is_enabled()
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.rect_contains_pointer(editor_rect)
            && ui.input(|i| i.pointer.primary_pressed());
        if clicked_pane && self.focused_pane != pane_idx {
            self.focused_pane = pane_idx;
            ui.ctx().request_repaint();
        }

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(editor_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        child.set_clip_rect(editor_rect.intersect(ui.clip_rect()));

        let loading = self.panes[pane_idx].loading;
        let is_empty_with_notice =
            self.panes[pane_idx].buf.rope().len_chars() == 0 && self.panes[pane_idx].notice.is_some();
        if loading || is_empty_with_notice {
            if (take_focus || clicked_pane) && ui.is_enabled() {
                let requested = ui.memory_mut(|m| {
                    if m.focused() != Some(focus_id) {
                        m.request_focus(focus_id);
                        true
                    } else {
                        false
                    }
                });
                if requested {
                    ui.ctx().request_repaint();
                }
            }
            if loading {
                child.add_space(16.0);
                child.horizontal(|ui| {
                    ui.add_space(12.0);
                    ui.spinner();
                    ui.label("Loading...");
                });
            } else if let Some(notice) = self.panes[pane_idx].notice.as_deref() {
                child.add_space(16.0);
                child.horizontal(|ui| {
                    ui.add_space(12.0);
                    ui.label(RichText::new(notice).color(palette.muted));
                });
            }
            let resp = child.interact(editor_rect, focus_id, Sense::focusable_noninteractive());
            if allow_sync_focus_from_tab && resp.has_focus() && self.focused_pane != pane_idx {
                self.focused_pane = pane_idx;
                ui.ctx().request_repaint();
            }
            return;
        }

        let has_egui_focus = ui.ctx().memory(|m| m.focused()) == Some(focus_id);
        let target_y = if is_focused_pane || clicked_pane || has_egui_focus {
            self.pane_markdown_scroll_states[pane_idx].handle_keyboard_scroll(
                &child,
                focus_id,
                keyboard_enabled,
                clicked_pane,
                take_focus,
                is_focused_pane,
            )
        } else {
            None
        };

        let rev = self.panes[pane_idx].buf.content_version();
        if self.pane_markdown_text_cache[pane_idx].0 != rev {
            let text = self.panes[pane_idx].buf.rope().to_string();
            self.pane_markdown_text_cache[pane_idx] = (rev, text);
        }
        let base_dir = self.pane_base_dir(pane_idx).map(Path::to_path_buf);
        let text = &self.pane_markdown_text_cache[pane_idx].1;

        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(self.id.with(("md_preview_scroll", scroll_id)))
            .auto_shrink([false, false]);
        if let Some(y) = target_y {
            scroll = scroll.vertical_scroll_offset(y);
        }
        let out = scroll.show(&mut child, |ui| {
            let avail_w = ui.available_width();
            let pad_x = 14.0_f32.min((avail_w * 0.05).max(6.0));
            let content_w = (avail_w - pad_x * 2.0).max(40.0);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.add_space(pad_x);
                ui.allocate_ui_with_layout(
                    vec2(content_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        show_markdown(
                            ui,
                            markdown_cache,
                            text,
                            base_dir.as_deref(),
                            Some(content_w),
                        );
                    },
                );
            });
            ui.add_space(14.0);
        });
        let focus_resp = self.pane_markdown_scroll_states[pane_idx].finish_scroll(
            &child,
            focus_id,
            &out,
        );
        if allow_sync_focus_from_tab && focus_resp.has_focus() && self.focused_pane != pane_idx {
            self.focused_pane = pane_idx;
            ui.ctx().request_repaint();
        }
    }
}

fn pane_source_is_markdown(source: &PaneSource) -> bool {
    match source {
        PaneSource::File(p) => is_markdown_path(p),
        PaneSource::GitBlob { syntax_hint, .. } => is_markdown_path(syntax_hint),
        PaneSource::Empty { .. } => false,
    }
}

