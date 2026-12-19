use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use eframe::egui::epaint::{CubicBezierShape, Mesh, Vertex, WHITE_UV};
use eframe::egui::{
    self, vec2, Align, Button, Color32, ComboBox, CursorIcon, FontId, Id, Key, Layout, Modifiers,
    Pos2, Rect, RichText, Sense, Stroke, StrokeKind, TextEdit, Ui, Window,
};

use crate::diff_engine::{
    compute_inline_diff, map_line_across_chunks, visible_chunk_indices, ChunkKind,
    DiffAlgorithmChoice, DiffChunk, DiffOptions, DiffWorker, DiffWorkerEvent, InlineDiff,
    MoveDetectionMode, WhitespaceMode,
};
use crate::editor_pane::{
    drain_undo_redo_shortcuts, editor_row_height, gutter_width_for_lines, wrap_cols_for_pane_width,
    EditorContextAction, EditorContextMenuState, EditorPane, EditorViewOptions, PaneRenderOutput,
    RowDecoration,
};
use crate::external_editor::ExternalEditorConfig;
use crate::filters::{CompiledTextFilters, TextFilterRule};
use crate::fonts::{FontCatalogState, FontSlot};
use crate::git_vcs::{
    fetch_local_lfs_object, find_local_lfs_object, find_repo_root, format_byte_size,
    parse_lfs_pointer, read_git_blob_probed, GitBlobLoad, LfsCancelToken, LfsFetchError,
    LfsPointer, MAX_LFS_POINTER_BYTES,
};
use crate::settings::{FileDiffSettings, DEFAULT_UI_FONT_SIZE};
use crate::syntax::{
    selectable_syntaxes, CompiledFiletypeMappings, FiletypeMappingRule, SyntaxSelection,
    PLAIN_TEXT_SYNTAX_NAME,
};
use crate::text_buf::{DiskStamp, LoadOutcome, TextBuffer};
use crate::theme::{ChunkVisual, DiffColorStrength, Palette, ThemeId};

const LINK_MAP_WIDTH: f32 = 72.0;
const MINI_BTN_SIZE: f32 = 15.0;
const MINI_BTN_PAD: f32 = 2.0;
const MINI_BTN_STRIDE: f32 = MINI_BTN_SIZE + MINI_BTN_PAD;
const DIFFMAP_WIDTH: f32 = 12.0;
const BEZIER_SEGMENTS: usize = 14;
const EDIT_DIFF_DEBOUNCE: Duration = Duration::from_millis(120);
const MAX_INLINE_CACHE: usize = 512;
const DIFF_FONT_SIZE_PRESETS: &[f32] = &[
    8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 18.0, 20.0, 22.0, 24.0, 28.0, 32.0,
];
const WRAP_WIDTH_PRESETS: &[usize] = &[80, 100, 120, 160];

/// Global appearance and wrapping controls exposed in the diff view toolbars.
pub struct DiffAppearance<'a> {
    pub theme: &'a mut ThemeId,
    pub diff_color_strength: &'a mut DiffColorStrength,
    pub font_family: &'a mut Option<String>,
    pub font_size: &'a mut f32,
    pub wrap_lines: &'a mut bool,
    pub wrap_to_window: &'a mut bool,
    pub wrap_width: &'a mut usize,
    pub syntax_highlight: &'a mut bool,
    pub font_catalog: &'a FontCatalogState,
}

pub struct PaneSpec {
    pub label: String,
    pub path: Option<PathBuf>,
    pub save_path: Option<PathBuf>,
    pub source: PaneSource,
    pub reload_source: Option<PaneSource>,
}

#[derive(Clone)]
pub enum PaneSource {
    File(PathBuf),
    GitBlob {
        repo_root: PathBuf,
        spec: OsString,
        syntax_hint: PathBuf,
        missing_notice: String,
        /// Optional working-tree path to compare against the loaded blob; when it
        /// is a regular file with byte-for-byte identical content, the pane binds
        /// to this working-tree file as editable.
        worktree_match: Option<PathBuf>,
    },
    Empty {
        notice: Option<String>,
        read_only: bool,
    },
}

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
    FetchLfs {
        pane_idx: usize,
        pane_label: String,
        pointer: LfsPointer,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PaneLfsInfo {
    repo_root: PathBuf,
    pointer: LfsPointer,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PaneLfsState {
    info: Option<PaneLfsInfo>,
    showing_content: bool,
    requested_content: bool,
    /// `true` when `showing_content` actually loaded the cached LFS object rather
    /// than falling back to the raw pointer due to a cache miss or read error.
    content_loaded: bool,
    /// Active loader mode for this pane while `pane.loading` is `true`, so an
    /// overlapping reload batch preserves it accurately.
    in_flight_mode: Option<LfsLoadMode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LfsLoadMode {
    DetectOnly,
    /// Load cached LFS content when available; on cache miss, keep pointer with notice.
    ResolveCache,
    /// Load cached LFS content when available; on cache miss, ask whether to fetch it.
    ResolveCachePrompt,
    /// Fetch the confirmed LFS pointer via `git lfs smudge` into local cache, then load it.
    FetchAndResolve(LfsPointer),
    Disabled,
}

impl LfsLoadMode {
    fn resolves_lfs(&self) -> bool {
        matches!(
            self,
            Self::ResolveCache | Self::ResolveCachePrompt | Self::FetchAndResolve(_)
        )
    }

    fn fetch_pointer(&self) -> Option<&LfsPointer> {
        match self {
            Self::FetchAndResolve(ptr) => Some(ptr),
            _ => None,
        }
    }
}

pub(crate) struct PrefetchedFileLoad {
    rx: Receiver<Vec<LoadedPane>>,
    cancel: Arc<LfsCancelToken>,
}

pub(crate) fn prefetch_file_load(
    notifier: crate::RepaintNotifier,
    specs: &[PaneSpec],
) -> Option<PrefetchedFileLoad> {
    let mut file_jobs = Vec::new();
    for (index, spec) in specs.iter().enumerate() {
        if matches!(spec.source, PaneSource::File(_) | PaneSource::GitBlob { .. }) {
            file_jobs.push(LoadJob {
                index,
                source: spec.source.clone(),
                lfs_mode: LfsLoadMode::DetectOnly,
            });
        }
    }
    if file_jobs.is_empty() {
        None
    } else {
        let (rx, cancel) = spawn_file_loader_with_notifier(notifier, file_jobs);
        Some(PrefetchedFileLoad { rx, cancel })
    }
}

struct LoadJob {
    index: usize,
    source: PaneSource,
    lfs_mode: LfsLoadMode,
}

struct LoadedPane {
    index: usize,
    syntax_hint: Option<PathBuf>,
    outcome: Result<LoadOutcome, String>,
    force_read_only: bool,
    bound_worktree: Option<PathBuf>,
    lfs_info: Option<PaneLfsInfo>,
    resolved_lfs: bool,
    lfs_content_loaded: bool,
    prompt_fetch_lfs: bool,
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
}

#[derive(Default)]
struct CachedDiffMap {
    generation: u64,
    pane_revision: u64,
    wrap_width: Option<usize>,
    total_vis_rows: usize,
    buckets_len: usize,
    runs: Vec<(usize, usize, ChunkVisual)>,
}

struct DiffPresentation {
    pairs: Vec<Vec<DiffChunk>>,
    conflict_count: usize,
    inline_cache: HashMap<(usize, usize), Option<InlineDiff>>,
    nav_items: Vec<(usize, usize)>,
    active_nav: Option<usize>,
    hovered_move: Option<(usize, usize)>,
    show_inline: bool,
    applied_generation: u64,
}

impl DiffPresentation {
    fn nav_index_of(&self, pair_idx: usize, chunk_idx: usize) -> Option<usize> {
        self.nav_items
            .iter()
            .position(|&item| item == (pair_idx, chunk_idx))
    }

    fn active_move(&self) -> Option<(usize, usize)> {
        let (pair_idx, chunk_idx) = self.active_nav.and_then(|n| self.nav_items.get(n).copied())?;
        let move_info = self.pairs.get(pair_idx)?.get(chunk_idx)?.moved?;
        Some((pair_idx, move_info.move_id))
    }

    fn highlighted_move(&self) -> Option<(usize, usize)> {
        self.hovered_move.or_else(|| self.active_move())
    }

    fn moved_pair_count(&self) -> usize {
        self.pairs
            .iter()
            .flat_map(|chunks| chunks.iter())
            .filter(|c| c.moved.is_some() && c.kind == ChunkKind::Delete)
            .count()
    }

    fn decorate_row(&self, pane_idx: usize, row: usize, stale: bool, palette: &Palette) -> RowDecoration {
        let mut deco = RowDecoration::default();
        let active_pair_chunk = self.active_nav.and_then(|n| self.nav_items.get(n).copied());
        let highlighted_move = self.highlighted_move();

        let mut apply_pair = |pair_idx: usize, left_side: bool| {
            let Some(chunks) = self.pairs.get(pair_idx) else {
                return;
            };
            let idx = chunks.partition_point(|c| {
                let r = c.side(left_side);
                r.end < row || (r.end == row && !r.is_empty())
            });
            for (check, chunk) in chunks.iter().enumerate().skip(idx) {
                let range = chunk.side(left_side);
                if range.start > row {
                    break;
                }
                let visual = chunk_visual(chunk, left_side);
                let active = active_pair_chunk == Some((pair_idx, check))
                    || chunk
                        .moved
                        .is_some_and(|m| highlighted_move == Some((pair_idx, m.move_id)));
                if range.is_empty() && range.start == row {
                    // Moved chunks connect across the link map directly to their
                    // partner block, so omit the empty-anchor bar unless conflicted.
                    if chunk.moved.is_none() || chunk.conflict {
                        deco.top_marker = Some(palette.map_color(visual));
                    }
                } else if range.contains(&row) {
                    if deco.bg.is_none() || chunk.conflict || active {
                        deco.bg = Some(palette.line_bg(visual, active));
                    }
                    if self.show_inline && !stale {
                        if let Some(key) = inline_cache_key_for_chunk(chunks, pair_idx, check) {
                            if let Some(Some(inline)) = self.inline_cache.get(&key) {
                                let rel = row - range.start;
                                let spans = if left_side {
                                    inline.left_lines.get(rel)
                                } else {
                                    inline.right_lines.get(rel)
                                };
                                if let Some(spans) = spans {
                                    let color = palette.inline_bg(visual);
                                    for span in spans {
                                        deco.inline_spans.push((span.clone(), color));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };

        if pane_idx > 0 {
            apply_pair(pane_idx - 1, false);
        }
        if pane_idx < self.pairs.len() {
            apply_pair(pane_idx, true);
        }
        deco.inline_spans.sort_by_key(|(r, _)| r.start);
        deco
    }

    fn rebuild_nav_items(&mut self, is_three_way: bool) {
        let mut items = Vec::new();
        for (pair_idx, chunks) in self.pairs.iter().enumerate() {
            for (chunk_idx, chunk) in chunks.iter().enumerate() {
                let anchor_line = if is_three_way && pair_idx == 0 {
                    chunk.right.start
                } else {
                    chunk.left.start
                };
                items.push((anchor_line, pair_idx, chunk_idx));
            }
        }
        items.sort_unstable();
        self.nav_items = items.into_iter().map(|(_, p, c)| (p, c)).collect();
        self.active_nav = self.active_nav.filter(|&idx| idx < self.nav_items.len());
    }
}

pub struct FileDiffTab {
    id: Id,
    title: String,
    panes: Vec<EditorPane>,
    sources: Vec<Option<PaneSource>>,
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
    diff_options_applied: DiffOptions,
    diff_elapsed_ms: f32,
    diff_pending: bool,
    diffmap_cache: [CachedDiffMap; 2],
    undo_history: Vec<usize>,
    redo_history: Vec<usize>,
    focused_pane: usize,
    needs_focus: bool,
    last_scroll_y: Vec<f32>,
    last_scroll_x: Vec<f32>,
    last_row_height: f32,
    last_viewport_h: f32,
    last_wrap_width: Option<usize>,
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
    pending_modal: Option<FileDiffModal>,
    pending_jump_first: bool,
    paths_rebound: bool,
    editor_context_menu_open: bool,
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
        } = config;
        let pane_count = specs.len();
        let compiled_filetype_mappings = CompiledFiletypeMappings::compile(filetype_mappings);
        let mut panes = Vec::with_capacity(pane_count);
        let mut sources = Vec::with_capacity(pane_count);
        let mut file_jobs = Vec::new();

        let has_prefetched = prefetched_load.is_some();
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
                src @ (PaneSource::File(_) | PaneSource::GitBlob { .. }) => {
                    if let PaneSource::GitBlob { syntax_hint, .. } = &src {
                        pane.set_syntax_hint(Some(syntax_hint.clone()));
                    }
                    pane.loading = true;
                    if !has_prefetched {
                        file_jobs.push(LoadJob {
                            index,
                            source: src.clone(),
                            lfs_mode: LfsLoadMode::DetectOnly,
                        });
                    }
                    sources.push(Some(src));
                }
                PaneSource::Empty { notice, read_only } => {
                    pane.read_only = read_only;
                    pane.notice = notice;
                    if !read_only {
                        if let Some(save_p) = &pane.save_path {
                            pane.disk_stamp = DiskStamp::from_path(save_p);
                        }
                    }
                    sources.push(spec.reload_source);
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
        let focused_pane = default_focused_pane(&panes);
        let mut tab = Self {
            id: Id::new(("file_diff_tab", id_seed)),
            title,
            panes,
            sources,
            lfs_states: vec![PaneLfsState::default(); pane_count],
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
            diff_options_applied: options,
            diff_elapsed_ms: 0.0,
            diff_pending: false,
            diffmap_cache: [CachedDiffMap::default(), CachedDiffMap::default()],
            undo_history: Vec::new(),
            redo_history: Vec::new(),
            focused_pane,
            needs_focus: true,
            last_scroll_y: vec![0.0; pane_count],
            last_scroll_x: vec![0.0; pane_count],
            last_row_height: 17.0,
            last_viewport_h: 400.0,
            last_wrap_width: None,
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
            pending_modal: None,
            pending_jump_first: false,
            paths_rebound: false,
            editor_context_menu_open: false,
        };
        if !tab.is_loading() {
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
                .any(|(p, &rev)| p.buf.revision() != rev)
    }

    fn current_revisions(&self) -> Vec<u64> {
        self.panes.iter().map(|p| p.buf.revision()).collect()
    }

    fn schedule_diff(&mut self, debounce: Duration) {
        if self.is_loading() {
            return;
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        let ropes = self.panes.iter().map(|p| p.buf.rope().clone()).collect();
        let revisions = self.current_revisions();
        self.diff_pending = true;
        self.diff_worker
            .request(generation, ropes, revisions, self.options.clone(), debounce);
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
            self.status_message = Some("Close the Save As dialog before reloading.".into());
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
        self.reload_files(ctx);
    }

    fn reload_files(&mut self, ctx: &egui::Context) {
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
                })
            })
            .collect();
        self.reload_jobs(ctx, jobs, "Reloading files...");
    }

    fn toggle_pane_lfs_content(&mut self, ctx: &egui::Context, pane_idx: usize, show_content: bool) {
        if self.save_as_rx.is_some() {
            self.status_message = Some("Close the Save As dialog before toggling LFS content.".into());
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
            }],
            status,
        );
    }

    fn start_fetch_lfs(&mut self, ctx: &egui::Context, pane_idx: usize, pointer: LfsPointer) {
        if self.save_as_rx.is_some() {
            self.status_message = Some("Close the Save As dialog before fetching LFS content.".into());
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
                detect_buffer_lfs_info(source_path, &pane.buf)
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
            self.status_message = Some("Close the Save As dialog before reloading.".into());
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
                        jobs.push(LoadJob {
                            index: i,
                            source,
                            lfs_mode,
                        });
                    } else {
                        pane.loading = false;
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
            self.lfs_states[job.index].requested_content = job.lfs_mode.resolves_lfs();
            self.lfs_states[job.index].in_flight_mode = Some(job.lfs_mode.clone());
        }
        let (rx, cancel) = spawn_file_loader(ctx.clone(), jobs);
        self.loader_rx = Some(rx);
        self.loader_cancel = Some(cancel);
        self.status_message = Some(match active_fetch_size {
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
                let reason = match pane.disk_stamp {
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
        entries: Vec<SaveConflictEntry>,
        esc_pressed: bool,
    ) {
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
            self.status_message = Some(if !errors.is_empty() {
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
                        let pane = &mut self.panes[item.index];
                        pane.loading = false;
                        self.undo_history.retain(|&idx| idx != item.index);
                        self.redo_history.retain(|&idx| idx != item.index);
                        if item.prompt_fetch_lfs {
                            if fetch_prompt.is_none() {
                                if let Some(info) = &item.lfs_info {
                                    fetch_prompt =
                                        Some((item.index, pane.label.clone(), info.pointer.clone()));
                                }
                            }
                        } else {
                            all_prompt_only = false;
                        }
                        let showing_lfs = item.lfs_info.is_some() && item.resolved_lfs;
                        self.lfs_states[item.index] = PaneLfsState {
                            info: item.lfs_info,
                            showing_content: showing_lfs,
                            requested_content: showing_lfs,
                            content_loaded: showing_lfs && item.lfs_content_loaded,
                            in_flight_mode: None,
                        };
                        match item.outcome {
                            Ok(outcome) => {
                                if let Some(wt_path) = item.bound_worktree {
                                    if pane.save_path.is_none() {
                                        pane.label.push_str(" (Worktree)");
                                    }
                                    pane.path = Some(wt_path.clone());
                                    pane.save_path = Some(wt_path.clone());
                                    self.sources[item.index] = Some(PaneSource::File(wt_path));
                                    any_bound_worktree = true;
                                }
                                pane.read_only = item.force_read_only || outcome.read_only;
                                pane.notice = outcome.notice;
                                pane.disk_stamp = if pane.save_path.as_ref() == pane.path.as_ref() {
                                    outcome.disk_stamp
                                } else if let Some(save_p) = &pane.save_path {
                                    DiskStamp::from_path(save_p)
                                } else {
                                    DiskStamp::Untracked
                                };
                                pane.set_buffer(
                                    outcome.buffer,
                                    item.syntax_hint.as_ref(),
                                    &self.filetype_mappings,
                                );
                                pane.set_syntax_selection(self.syntax_selection);
                            }
                            Err(err) => {
                                pane.read_only = true;
                                pane.notice = Some(err);
                                pane.disk_stamp = DiskStamp::Untracked;
                                pane.set_buffer(
                                    TextBuffer::new(),
                                    item.syntax_hint.as_ref(),
                                    &self.filetype_mappings,
                                );
                                pane.set_syntax_selection(self.syntax_selection);
                            }
                        }
                    }
                    if any_bound_worktree
                        && self.panes.len() == 2
                        && self.panes[self.focused_pane].read_only
                    {
                        if let Some(editable_idx) = self.panes.iter().rposition(|p| !p.read_only) {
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
                    for (pane, lfs) in self.panes.iter_mut().zip(&mut self.lfs_states) {
                        pane.loading = false;
                        lfs.requested_content = lfs.showing_content;
                        lfs.in_flight_mode = None;
                    }
                    self.status_message = Some("Background file loader terminated unexpectedly.".into());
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
                if self.pending_jump_first && !self.diff_pending {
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
                self.status_message = Some(message);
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
            self.status_message = Some(if self.panes[idx].loading {
                format!("{} is still loading.", self.panes[idx].label)
            } else {
                format!("{} is read-only.", self.panes[idx].label)
            });
            return;
        }
        let prev_seq = self.panes[idx].buf.undo_seq();
        if self.panes[idx].replace_selection_if_matches(
            &self.find_query,
            &self.replace_query,
            self.find_case_sensitive,
        ) {
            self.record_pane_edit(idx, prev_seq);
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
            self.status_message = Some(if self.panes[idx].loading {
                format!("{} is still loading.", self.panes[idx].label)
            } else {
                format!("{} is read-only.", self.panes[idx].label)
            });
            return;
        }
        let prev_seq = self.panes[idx].buf.undo_seq();
        let count = self.panes[idx].replace_all_matches(
            &self.find_query,
            &self.replace_query,
            self.find_case_sensitive,
        );
        self.find_not_found = count == 0;
        if count > 0 {
            self.record_pane_edit(idx, prev_seq);
            self.schedule_diff(EDIT_DIFF_DEBOUNCE);
            self.status_message = Some(format!(
                "Replaced {count} occurrence(s) in {}",
                self.panes[idx].label
            ));
        } else {
            self.status_message = Some("No matches to replace.".into());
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
        for (pane, lfs) in self.panes.iter_mut().zip(&mut self.lfs_states) {
            pane.loading = false;
            lfs.requested_content = lfs.showing_content;
            lfs.in_flight_mode = None;
        }
        self.status_message = Some(
            if was_fetching {
                "Cancelled Git LFS fetch."
            } else {
                "Cancelled file reload."
            }
            .into(),
        );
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
        self.lfs_states.swap(0, right);
        self.last_scroll_y.swap(0, right);
        self.last_scroll_x.swap(0, right);
        for idx in &mut self.undo_history {
            *idx = remap(*idx);
        }
        for idx in &mut self.redo_history {
            *idx = remap(*idx);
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
        if !ui.is_enabled() || popup_was_open || ui.ctx().memory(|m| m.any_popup_open()) {
            return;
        }
        if !self.bar_input_focused() {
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
                self.find_open = true;
                self.find_focus_pending = true;
                ui.ctx().request_repaint();
            }
            TabShortcut::Replace => {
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
                if let Some(action) = self.resolve_chunk_shortcut(chunk_shortcut) {
                    if self.apply_action(action) {
                        ui.ctx().request_repaint();
                    }
                }
            }
            TabShortcut::ToggleOverviewMap => {
                self.show_overview_map = !self.show_overview_map;
            }
            TabShortcut::SwapPanes => self.swap_left_and_right_panes(),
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
            self.status_message = Some("Pane is still loading.".into());
            return;
        }
        if !self.panes[idx].can_save() {
            self.status_message = Some("Focused pane is read-only or has no file path.".into());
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
                self.status_message = Some(format!("Saved {}", self.panes[idx].label));
            }
            Err(err) => {
                self.status_message = Some(err);
            }
        }
    }

    fn start_save_as(&mut self, ctx: &egui::Context) {
        if self.save_as_rx.is_some() {
            return;
        }
        let idx = self.focused_pane.min(self.panes.len().saturating_sub(1));
        if self.panes[idx].loading {
            self.status_message = Some("Pane is still loading.".into());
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
                self.status_message = Some(format!("Failed to open Save As dialog: {err}"));
                return;
            }
            self.save_as_rx = Some((idx, rx));
        }
    }

    fn apply_save_as(&mut self, pane_idx: usize, target: PathBuf) {
        let Some(pane) = self.panes.get_mut(pane_idx) else {
            return;
        };
        if pane.loading {
            self.status_message = Some("Skipped Save As because the pane is reloading.".into());
            return;
        }
        match pane.save_as(target.clone(), &self.filetype_mappings) {
            Ok(rebound) => {
                if rebound {
                    self.sources[pane_idx] = Some(PaneSource::File(target));
                    self.refresh_pane_lfs_after_save(pane_idx);
                    self.paths_rebound = true;
                    self.rebuild_title();
                    self.status_message = Some(format!("Saved {}", self.panes[pane_idx].label));
                } else {
                    self.status_message = Some(format!(
                        "Saved copy to {}",
                        crate::path_display_name(&target)
                    ));
                }
            }
            Err(err) => {
                self.status_message = Some(err);
            }
        }
    }

    /// Attempts to save every dirty writable pane and returns `true` only when
    /// no unsaved changes remain. Opens a confirmation modal and returns `false`
    /// if any dirty pane was modified on disk externally.
    pub fn save_all(&mut self) -> bool {
        let mut saved_indices = Vec::new();
        let mut errors = Vec::new();
        let mut conflicted = Vec::new();
        for (idx, pane) in self.panes.iter_mut().enumerate() {
            if !pane.buf.is_dirty() {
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
            self.status_message = Some(if !errors.is_empty() {
                format!("{}; external disk change detected", errors.join("; "))
            } else {
                "External disk change detected; confirm overwrite or reload.".into()
            });
            return false;
        }
        if !errors.is_empty() {
            self.status_message = Some(errors.join("; "));
            return false;
        }
        self.status_message = Some(if saved == 0 {
            "No modified writable panes to save.".into()
        } else {
            format!("Saved {saved} file(s).")
        });
        !self.has_unsaved_changes()
    }

    fn can_undo(&self) -> bool {
        self.undo_history
            .iter()
            .rev()
            .any(|&idx| self.panes[idx].is_editable() && self.panes[idx].buf.can_undo())
    }

    fn can_redo(&self) -> bool {
        self.redo_history
            .iter()
            .rev()
            .any(|&idx| self.panes[idx].is_editable() && self.panes[idx].buf.can_redo())
    }

    /// Synchronizes the tab-wide chronological undo stack after `pane_idx` is
    /// edited, clearing redo across all panes and pruning oldest entries if the
    /// pane's bounded undo buffer trimmed history.
    fn record_pane_edit(&mut self, pane_idx: usize, prev_undo_seq: u64) {
        self.redo_history.clear();
        for (i, pane) in self.panes.iter_mut().enumerate() {
            if i != pane_idx {
                pane.buf.clear_redo();
                pane.buf.break_undo_coalescing();
            }
        }
        let pushed = self.panes[pane_idx].buf.undo_seq().wrapping_sub(prev_undo_seq) as usize;
        for _ in 0..pushed {
            self.undo_history.push(pane_idx);
        }
        let actual = self.panes[pane_idx].buf.undo_len();
        let tracked = self.undo_history.iter().filter(|&&idx| idx == pane_idx).count();
        if tracked > actual {
            let mut to_drop = tracked - actual;
            self.undo_history.retain(|&idx| {
                if idx == pane_idx && to_drop > 0 {
                    to_drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    fn undo_last(&mut self) -> bool {
        while let Some(pane_idx) = self.undo_history.pop() {
            if self.panes[pane_idx].undo() {
                self.redo_history.push(pane_idx);
                self.focused_pane = pane_idx;
                self.needs_focus = true;
                self.schedule_diff(Duration::ZERO);
                return true;
            }
        }
        false
    }

    fn redo_last(&mut self) -> bool {
        while let Some(pane_idx) = self.redo_history.pop() {
            if self.panes[pane_idx].redo() {
                self.undo_history.push(pane_idx);
                self.focused_pane = pane_idx;
                self.needs_focus = true;
                self.schedule_diff(Duration::ZERO);
                return true;
            }
        }
        false
    }

    fn apply_action(&mut self, action: HunkAction) -> bool {
        if self.diff_stale() {
            return false;
        }
        let (target_pane, prev_seq, changed) = match action {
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
                let prev_seq = self.panes[dst].buf.undo_seq();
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
                (dst, prev_seq, changed)
            }
            HunkAction::Delete {
                pair,
                chunk,
                left_side,
            } => {
                let pane_idx = if left_side { pair } else { pair + 1 };
                let target = self.view.pairs[pair][chunk].side(left_side).clone();
                let prev_seq = self.panes[pane_idx].buf.undo_seq();
                let changed = !target.is_empty() && self.panes[pane_idx].apply_hunk(target, "");
                (pane_idx, prev_seq, changed)
            }
        };
        if changed {
            self.record_pane_edit(target_pane, prev_seq);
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
                let inline = compute_inline_diff(
                    self.panes[pair_idx].buf.rope(),
                    left_range,
                    self.panes[pair_idx + 1].buf.rope(),
                    right_range,
                    ws_mode,
                    &self.compiled_text_filters,
                );
                self.view.inline_cache.insert(key, inline);
            });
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
            self.status_message = Some(format!("{} has no file on disk to open externally.", pane.label));
            return;
        };
        let line = pane.cursor.line + 1;
        let label = pane.label.clone();
        let dirty = pane.buf.is_dirty();
        match external_editor.open_file(&path, line) {
            Ok(()) => {
                self.status_message = Some(if dirty {
                    format!("Opened {label} in external editor (note: unsaved edits in contra)")
                } else {
                    format!("Opened {label} in external editor")
                });
            }
            Err(err) => {
                self.status_message = Some(err);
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
            self.status_message = Some("No on-disk files to open externally.".into());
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
            self.status_message = Some(errors.join("; "));
        } else {
            self.status_message = Some(format!("Opened {opened} file(s) in external editor"));
        }
    }

    #[cfg(test)]
    pub(crate) fn last_rendered_syntax_highlight(&self) -> Option<bool> {
        self.panes
            .first()
            .map(EditorPane::last_rendered_syntax_highlight)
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

    pub fn set_status_message(&mut self, msg: impl Into<String>) {
        self.status_message = Some(msg.into());
    }

    pub fn clear_status_message_if(&mut self, expected: &str) {
        if self.status_message.as_deref() == Some(expected) {
            self.status_message = None;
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
        // Snapshot popup/context-menu state before toolbar/header ComboBoxes run so dismissing
        // a popup or context menu with Escape or selection never leaks into tab shortcuts or editors.
        let popup_was_open =
            ui.ctx().memory(|m| m.any_popup_open()) || self.editor_context_menu_open;
        self.poll_background();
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
        let bar_shortcuts =
            shortcuts_enabled && !popup_was_open && !ui.ctx().memory(|m| m.any_popup_open());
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
        let (left_map_rect, right_map_rect, pane_rects, link_rects) =
            compute_diff_layout(full, pane_count, self.show_overview_map);

        let font_id = FontId::monospace(*appearance.font_size);
        let est_row_h = editor_row_height(ui, &font_id);
        let effective_view_opts = self.resolve_view_opts(
            ui,
            view_opts,
            appearance,
            &font_id,
            &pane_rects,
        );
        let active_wrap = effective_view_opts.active_wrap_width();
        let row_h_changed = (est_row_h - self.last_row_height).abs() > 0.01 && self.last_row_height > 0.0;
        let wrap_changed = active_wrap != self.last_wrap_width;
        if self.layout_initialized && (row_h_changed || wrap_changed) {
            let old_h = self.last_row_height;
            let bias = self.last_viewport_h * 0.35;
            if self.lock_scroll {
                let src = self.focused_pane.min(pane_count.saturating_sub(1));
                let at_top = self.panes[src].scroll_y <= 0.5;
                let src_anchor = if at_top {
                    0.0
                } else {
                    self.panes[src]
                        .visual_row_to_fractional_line((self.panes[src].scroll_y + bias) / old_h)
                };
                for pane in &mut self.panes {
                    pane.sync_wrap_layout(effective_view_opts);
                    if wrap_changed && active_wrap.is_some() {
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
                for pane in &mut self.panes {
                    let at_top = pane.scroll_y <= 0.5;
                    let anchor = if at_top {
                        0.0
                    } else {
                        pane.visual_row_to_fractional_line((pane.scroll_y + bias) / old_h)
                    };
                    pane.sync_wrap_layout(effective_view_opts);
                    if wrap_changed && active_wrap.is_some() {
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
            for pane in &mut self.panes {
                pane.sync_wrap_layout(effective_view_opts);
            }
        }
        self.layout_initialized = true;
        self.last_row_height = est_row_h;
        self.last_wrap_width = active_wrap;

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
        let mut outputs: Vec<PaneRenderOutput> = Vec::with_capacity(pane_count);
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
        let mut picked_syntax: Option<SyntaxSelection> = None;
        let mut lfs_toggle: Option<(usize, bool)> = None;
        let save_as_open = self.save_as_rx.is_some();
        let fetching_lfs = self.loader_fetching_lfs;
        let mut editor_rects: Vec<Rect> = Vec::with_capacity(pane_count);
        for (pane_idx, &area) in pane_rects.iter().enumerate() {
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
                area,
                palette,
            );
            editor_rects.push(header.editor_rect);
            if header.ext_clicked {
                open_external_pane = Some(pane_idx);
            }
            if let Some(sel) = header.picked_syntax {
                picked_syntax = Some(sel);
            }
            if let Some(show_content) = header.toggled_lfs {
                lfs_toggle = Some((pane_idx, show_content));
            }
        }
        let mut effective_view_opts = effective_view_opts;
        if let Some(sel) = picked_syntax {
            self.set_syntax_selection(sel);
            if !matches!(sel, SyntaxSelection::PlainText) && !*appearance.syntax_highlight {
                *appearance.syntax_highlight = true;
                effective_view_opts.syntax_highlight = true;
            }
            ui.ctx().request_repaint();
        }
        let editor_keyboard_enabled =
            shortcuts_enabled && !popup_was_open && !ui.ctx().memory(|m| m.any_popup_open());
        let menu_state = EditorContextMenuState {
            can_undo: self.can_undo(),
            can_redo: self.can_redo(),
        };
        let mut any_context_menu_open = false;
        let mut context_action: Option<(usize, EditorContextAction)> = None;
        for (pane_idx, editor_rect) in editor_rects.into_iter().enumerate() {
            let pane_id = self.id.with(("pane", pane_idx));
            if self.undo_history.last() != Some(&pane_idx) {
                self.panes[pane_idx].buf.break_undo_coalescing();
            }
            let prev_rev = self.panes[pane_idx].buf.revision();
            let prev_seq = self.panes[pane_idx].buf.undo_seq();
            let view = &self.view;
            let pane = &mut self.panes[pane_idx];
            let mut out = pane.show(
                ui,
                pane_id,
                &font_id,
                font_generation,
                effective_view_opts,
                palette,
                editor_rect,
                focus_target == Some(pane_idx),
                editor_keyboard_enabled,
                menu_state,
                |row| view.decorate_row(pane_idx, row, stale, palette),
            );
            if self.panes[pane_idx].buf.revision() != prev_rev {
                self.record_pane_edit(pane_idx, prev_seq);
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
            outputs.push(out);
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
            let top = outputs[pair_idx].viewport_rect.top().max(outputs[pair_idx + 1].viewport_rect.top());
            let bottom = outputs[pair_idx]
                .viewport_rect
                .bottom()
                .min(outputs[pair_idx + 1].viewport_rect.bottom());
            let rect = Rect::from_min_max(Pos2::new(raw_rect.left(), top), Pos2::new(raw_rect.right(), bottom));
            self.paint_link_map(
                ui,
                pair_idx,
                rect,
                &outputs[pair_idx],
                &outputs[pair_idx + 1],
                palette,
                stale,
                &mut pending_action,
                &mut clicked_nav,
                &mut jump_to_move_nav,
                &mut next_hovered_move,
            );
        }
        if next_hovered_move != self.view.hovered_move {
            self.view.hovered_move = next_hovered_move;
            ui.ctx().request_repaint();
        }

        if self.show_overview_map {
            let left_strip = Rect::from_min_max(
                Pos2::new(left_map_rect.left(), outputs[0].viewport_rect.top()),
                Pos2::new(left_map_rect.right(), outputs[0].viewport_rect.bottom()),
            );
            self.paint_diffmap(ui, 0, 0, 0, true, left_strip, &outputs[0], palette);

            let last_pane = pane_count - 1;
            let last_pair = self.view.pairs.len() - 1;
            let right_strip = Rect::from_min_max(
                Pos2::new(right_map_rect.left(), outputs[last_pane].viewport_rect.top()),
                Pos2::new(right_map_rect.right(), outputs[last_pane].viewport_rect.bottom()),
            );
            self.paint_diffmap(ui, 1, last_pane, last_pair, false, right_strip, &outputs[last_pane], palette);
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
                    self.status_message = Some(format!("Copied file name: {name}"));
                    self.focused_pane = pane_idx;
                    self.needs_focus = true;
                }
                EditorContextAction::CopiedFullPath(path) => {
                    self.status_message = Some(format!("Copied full path: {path}"));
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
    }

    fn resolve_view_opts(
        &self,
        ui: &Ui,
        base: EditorViewOptions,
        appearance: &DiffAppearance<'_>,
        font_id: &FontId,
        pane_rects: &[Rect],
    ) -> EditorViewOptions {
        let mut opts = base;
        opts.wrap_lines = *appearance.wrap_lines;
        opts.wrap_width = *appearance.wrap_width;
        // Preserve caller-side suppression (such as Frame 0 startup deferral) while
        // still letting the toolbar checkbox toggle the user's setting live.
        opts.syntax_highlight = base.syntax_highlight && *appearance.syntax_highlight;
        if opts.wrap_lines && *appearance.wrap_to_window {
            let char_w = ui.fonts(|f| f.glyph_width(font_id, 'M').max(4.0));
            let scrollbar_reserve = if ui.spacing().scroll.floating {
                0.0
            } else {
                ui.spacing().scroll.allocated_width()
            };
            // Share the narrowest pane's column count across all panes so matching lines
            // wrap to identical visual row counts and stay aligned side-by-side.
            let max_gutter = self
                .panes
                .iter()
                .map(|p| {
                    gutter_width_for_lines(
                        p.buf.editor_line_count(),
                        char_w,
                        opts.show_line_numbers,
                    )
                })
                .fold(0.0_f32, f32::max);
            let min_pane_w = pane_rects
                .iter()
                .map(|r| r.width())
                .fold(f32::INFINITY, f32::min);
            if min_pane_w.is_finite() {
                opts.wrap_width =
                    wrap_cols_for_pane_width(min_pane_w, max_gutter, char_w, scrollbar_reserve);
            }
        }
        opts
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
                    !self.panes[focused].loading && self.save_as_rx.is_none(),
                    Button::new("Save As..."),
                )
                .on_hover_text("Save focused file to a new path (Ctrl+Shift+S)")
                .on_disabled_hover_text("Unavailable while loading or Save As dialog is open")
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
                        ui.close_menu();
                    }
                }
                ui.separator();
                if ui
                    .add_enabled(any_on_disk, Button::new("Edit All in external editor"))
                    .on_disabled_hover_text("No files on disk to open externally")
                    .clicked()
                {
                    open_external = Some(None);
                    ui.close_menu();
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

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.is_loading() {
                    if self.loader_fetching_lfs {
                        if ui
                            .small_button("Cancel")
                            .on_hover_text("Cancel Git LFS fetch (Escape)")
                            .clicked()
                        {
                            cancel_load = true;
                        }
                        ui.label(RichText::new("Fetching LFS...").color(palette.muted));
                        ui.spinner();
                    } else {
                        ui.label(RichText::new("Loading...").color(palette.muted));
                        ui.spinner();
                    }
                } else if self.diff_pending {
                    ui.label(RichText::new("Diffing...").color(palette.muted));
                    ui.spinner();
                } else {
                    let count = self.view.nav_items.len();
                    let moved = self.view.moved_pair_count();
                    let summary = if count == 0 {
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
                    ui.label(RichText::new(summary).color(palette.muted));
                    let conflicts = self.conflict_count();
                    if conflicts > 0 {
                        ui.label(
                            RichText::new(format!("{conflicts} conflict(s)"))
                                .strong()
                                .color(palette.status_conflict),
                        );
                    }
                }
                if let Some(msg) = &self.status_message {
                    ui.separator();
                    ui.label(RichText::new(msg).color(palette.status_modified));
                }
            });
        });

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
            if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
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
                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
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
        outputs: &[PaneRenderOutput],
    ) -> Option<(usize, usize)> {
        let pos = ctx.pointer_hover_pos()?;
        for (pane_idx, out) in outputs.iter().enumerate() {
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
        rect: Rect,
        out: &PaneRenderOutput,
        palette: &Palette,
    ) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, palette.link_map_bg);
        let height = rect.height().max(1.0);
        let buckets_len = height.ceil() as usize;
        let pane_rev = self.panes[pane_idx].buf.revision();
        let total_vis_usize = self.panes[pane_idx].total_visual_rows().max(1);
        let total_vis = total_vis_usize as f32;

        let cache = &mut self.diffmap_cache[cache_slot];
        if cache.generation != self.view.applied_generation
            || cache.pane_revision != pane_rev
            || cache.wrap_width != self.last_wrap_width
            || cache.total_vis_rows != total_vis_usize
            || cache.buckets_len != buckets_len
        {
            cache.generation = self.view.applied_generation;
            cache.pane_revision = pane_rev;
            cache.wrap_width = self.last_wrap_width;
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
        let thumb_h = ((out.viewport_rect.height() / total_px) * height).clamp(12.0, height);
        let thumb_rect = Rect::from_min_size(Pos2::new(rect.left(), thumb_top), vec2(rect.width(), thumb_h));
        painter.rect_filled(
            thumb_rect,
            1.0,
            if palette.dark {
                Color32::from_rgba_unmultiplied(255, 255, 255, 42)
            } else {
                Color32::from_rgba_unmultiplied(0, 0, 0, 36)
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

    fn sync_scrolls(&mut self, ctx: &egui::Context, outputs: &[PaneRenderOutput]) {
        if !self.lock_scroll {
            self.snapshot_scrolls();
            return;
        }
        let moved_y = (0..self.panes.len())
            .map(|i| (i, (self.panes[i].scroll_y - self.last_scroll_y[i]).abs()))
            .filter(|&(_, d)| d > 0.05)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i);
        let moved_x = (0..self.panes.len())
            .map(|i| (i, (self.panes[i].scroll_x - self.last_scroll_x[i]).abs()))
            .filter(|&(_, d)| d > 0.05)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i);

        let mut adjusted = false;
        if let Some(src) = moved_y {
            let row_h = outputs[src].row_height;
            let src_scroll = self.panes[src].scroll_y;
            let src_max = outputs[src].max_scroll_y;
            let src_vh = outputs[src].viewport_rect.height();
            let bias_frac = scroll_anchor_bias(src_scroll, src_max, src_vh);
            let at_bottom = src_max > 0.0 && src_scroll >= src_max - 0.5;
            let src_anchor = self.panes[src]
                .visual_row_to_fractional_line((src_scroll + src_vh * bias_frac) / row_h);
            let mut anchor_line = src_anchor;
            for (i, out) in outputs.iter().enumerate().skip(src + 1) {
                anchor_line =
                    map_scroll_anchor(&self.view.pairs[i - 1], anchor_line, true, at_bottom);
                let vis_row = self.panes[i].fractional_line_to_visual_row(anchor_line);
                let target = (vis_row * out.row_height - out.viewport_rect.height() * bias_frac)
                    .clamp(0.0, out.max_scroll_y);
                if (self.panes[i].scroll_y - target).abs() > 0.5 {
                    self.panes[i].set_scroll_y(target);
                    adjusted = true;
                }
            }
            anchor_line = src_anchor;
            for (i, out) in outputs.iter().enumerate().take(src).rev() {
                anchor_line =
                    map_scroll_anchor(&self.view.pairs[i], anchor_line, false, at_bottom);
                let vis_row = self.panes[i].fractional_line_to_visual_row(anchor_line);
                let target = (vis_row * out.row_height - out.viewport_rect.height() * bias_frac)
                    .clamp(0.0, out.max_scroll_y);
                if (self.panes[i].scroll_y - target).abs() > 0.5 {
                    self.panes[i].set_scroll_y(target);
                    adjusted = true;
                }
            }
        }
        if let Some(src) = moved_x {
            let target_x = self.panes[src].scroll_x;
            for (i, (pane, out)) in self.panes.iter_mut().zip(outputs).enumerate() {
                if i != src {
                    let clamped = target_x.clamp(0.0, out.max_scroll_x);
                    if (pane.scroll_x - clamped).abs() > 0.5 {
                        pane.set_scroll_x(clamped);
                        adjusted = true;
                    }
                }
            }
        }
        self.snapshot_scrolls();
        if adjusted {
            ctx.request_repaint();
        }
    }
}

fn compute_diff_layout(
    full: Rect,
    pane_count: usize,
    show_overview_map: bool,
) -> (Rect, Rect, Vec<Rect>, Vec<Rect>) {
    let link_count = pane_count - 1;
    let map_w = if show_overview_map { DIFFMAP_WIDTH } else { 0.0 };
    let pane_w = ((full.width() - map_w * 2.0 - LINK_MAP_WIDTH * link_count as f32)
        / pane_count as f32)
        .max(120.0);
    let left_map = Rect::from_min_size(full.min, vec2(map_w, full.height()));
    let right_map = Rect::from_min_size(
        Pos2::new(full.max.x - map_w, full.min.y),
        vec2(map_w, full.height()),
    );
    let mut pane_rects = Vec::with_capacity(pane_count);
    let mut link_rects = Vec::with_capacity(link_count);
    let mut cursor_x = left_map.max.x;
    for i in 0..pane_count {
        pane_rects.push(Rect::from_min_size(Pos2::new(cursor_x, full.min.y), vec2(pane_w, full.height())));
        cursor_x += pane_w;
        if i < link_count {
            link_rects.push(Rect::from_min_size(
                Pos2::new(cursor_x, full.min.y),
                vec2(LINK_MAP_WIDTH, full.height()),
            ));
            cursor_x += LINK_MAP_WIDTH;
        }
    }
    (left_map, right_map, pane_rects, link_rects)
}

fn pane_side_name(pane_count: usize, idx: usize) -> &'static str {
    match (pane_count, idx) {
        (3, 0) => "Left",
        (3, 1) => "Middle",
        (3, 2) => "Right",
        (_, 0) => "Left",
        _ => "Right",
    }
}

struct PaneHeaderOutput {
    editor_rect: Rect,
    ext_clicked: bool,
    picked_syntax: Option<SyntaxSelection>,
    toggled_lfs: Option<bool>,
}

fn format_size_with_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format_byte_size(bytes)
    } else {
        format!("{} ({bytes} bytes)", format_byte_size(bytes))
    }
}

#[allow(clippy::too_many_arguments)]
fn show_pane_lfs_checkbox(
    ui: &mut Ui,
    tab_id: Id,
    pane_idx: usize,
    pane: &EditorPane,
    lfs_state: &PaneLfsState,
    save_as_open: bool,
    fetching_lfs: bool,
    pane_width: f32,
) -> Option<bool> {
    let info = lfs_state.info.as_ref()?;
    let mut checked = lfs_state.requested_content;
    let enabled = !pane.loading && !pane.buf.is_dirty() && !save_as_open && !fetching_lfs;
    let size_text = format_size_with_bytes(info.pointer.size);
    let enabled_tip = if checked && lfs_state.content_loaded {
        format!(
            "Showing Git LFS content from local cache (uncheck to view raw LFS pointer)\nOID: sha256:{}\nSize: {size_text}",
            info.pointer.oid,
        )
    } else if checked {
        format!(
            "Git LFS object unavailable in local cache; showing raw LFS pointer (uncheck to dismiss or press Ctrl+R after 'git lfs fetch')\nOID: sha256:{}\nSize: {size_text}",
            info.pointer.oid,
        )
    } else {
        format!(
            "Show actual Git LFS content (read-only; prompts before fetching if not cached locally)\nOID: sha256:{}\nSize: {size_text}",
            info.pointer.oid,
        )
    };
    let disabled_tip = if fetching_lfs && pane.loading {
        "Fetching Git LFS object... (press Escape to cancel)"
    } else if fetching_lfs {
        "Wait for the current Git LFS fetch to finish (or press Escape to cancel)"
    } else if pane.loading {
        "Loading..."
    } else if pane.buf.is_dirty() {
        "Save or discard unsaved edits before viewing Git LFS content"
    } else {
        "Close the Save As dialog before toggling Git LFS content"
    };
    let label = if pane_width < 420.0 * toolbar_ui_scale(ui) {
        "LFS"
    } else {
        "LFS content"
    };
    let mut toggled = None;
    ui.push_id(tab_id.with(("pane_lfs", pane_idx)), |ui| {
        ui.spacing_mut().button_padding.y = 1.0;
        let resp = ui
            .add_enabled(
                enabled,
                egui::Checkbox::new(&mut checked, RichText::new(label).small()),
            )
            .on_hover_text(enabled_tip)
            .on_disabled_hover_text(disabled_tip);
        if resp.changed() {
            toggled = Some(checked);
        }
    });
    toggled
}

#[allow(clippy::too_many_arguments)]
fn show_pane_syntax_combo(
    ui: &mut Ui,
    tab_id: Id,
    pane_idx: usize,
    pane: &EditorPane,
    syntax_highlight: bool,
    pane_width: f32,
    has_lfs_checkbox: bool,
    palette: &Palette,
) -> Option<SyntaxSelection> {
    let mut picked_syntax = None;
    let active_name = pane.syntax.syntax_name();
    let combo_label = if syntax_highlight {
        active_name.to_owned()
    } else {
        format!("{active_name} (off)")
    };
    let mut combo_rich = RichText::new(combo_label).small();
    if !syntax_highlight {
        combo_rich = combo_rich.color(palette.muted);
    }
    let width_cap = if has_lfs_checkbox {
        (pane_width * 0.28).max(60.0)
    } else {
        (pane_width * 0.36).max(68.0)
    };
    let combo_w = (118.0 * toolbar_ui_scale(ui)).min(width_cap);
    let current_sel = pane.syntax.selection();
    let detected_name = pane.syntax.detected_syntax_name();
    let syntax_tooltip = if !syntax_highlight {
        "Syntax highlighting is disabled (selecting Auto or a language enables it). Applies to all panes in this tab."
            .to_owned()
    } else if current_sel == SyntaxSelection::Auto {
        format!("Syntax: {active_name} (auto-detected). Click to change for all panes in this tab.")
    } else {
        format!("Syntax: {active_name} (manual). Click to change for all panes in this tab.")
    };
    ui.scope(|ui| {
        ui.spacing_mut().button_padding.y = 1.0;
        ComboBox::from_id_salt(tab_id.with(("pane_syntax", pane_idx)))
            .selected_text(combo_rich)
            .width(combo_w)
            .height(320.0)
            .truncate()
            .show_ui(ui, |ui| {
                let auto_label = format!("Auto ({detected_name})");
                if ui
                    .selectable_label(current_sel == SyntaxSelection::Auto, auto_label)
                    .clicked()
                {
                    picked_syntax = Some(SyntaxSelection::Auto);
                }
                if ui
                    .selectable_label(
                        current_sel == SyntaxSelection::PlainText,
                        PLAIN_TEXT_SYNTAX_NAME,
                    )
                    .clicked()
                {
                    picked_syntax = Some(SyntaxSelection::PlainText);
                }
                ui.separator();
                for info in selectable_syntaxes() {
                    let target = SyntaxSelection::Syntax(info.index);
                    if ui.selectable_label(current_sel == target, info.name).clicked() {
                        picked_syntax = Some(target);
                    }
                }
            })
            .response
            .on_hover_text(syntax_tooltip);
    });
    picked_syntax
}

#[allow(clippy::too_many_arguments)]
fn show_pane_header(
    ui: &mut Ui,
    tab_id: Id,
    pane_idx: usize,
    pane: &EditorPane,
    lfs_state: &PaneLfsState,
    save_as_open: bool,
    fetching_lfs: bool,
    focused: bool,
    syntax_highlight: bool,
    area: Rect,
    palette: &Palette,
) -> PaneHeaderOutput {
    let small_h = ui.text_style_height(&egui::TextStyle::Small);
    let header_h = (small_h + 10.0)
        .max(ui.spacing().interact_size.y + 6.0)
        .max(24.0);
    let header_rect = Rect::from_min_size(area.min, vec2(area.width(), header_h));
    ui.painter().rect_filled(header_rect, 0.0, palette.gutter_bg);
    ui.painter().rect_stroke(
        header_rect,
        0.0,
        Stroke::new(1.0_f32, palette.gutter_border),
        StrokeKind::Inside,
    );
    let mut header_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(header_rect.shrink2(vec2(6.0, 0.0)))
            .layout(Layout::right_to_left(Align::Center)),
    );
    header_ui.set_clip_rect(header_rect.intersect(ui.clip_rect()));
    let mut ext_clicked = false;

    let has_path = pane.path.is_some();
    let ext_resp = header_ui
        .add_enabled(has_path, Button::new(RichText::new("Ext").small()).small())
        .on_hover_text("Open file in external editor")
        .on_disabled_hover_text("No file on disk to open externally");
    if ext_resp.clicked() {
        ext_clicked = true;
    }

    let picked_syntax = show_pane_syntax_combo(
        &mut header_ui,
        tab_id,
        pane_idx,
        pane,
        syntax_highlight,
        area.width(),
        lfs_state.info.is_some(),
        palette,
    );

    let toggled_lfs = show_pane_lfs_checkbox(
        &mut header_ui,
        tab_id,
        pane_idx,
        pane,
        lfs_state,
        save_as_open,
        fetching_lfs,
        area.width(),
    );

    header_ui.label(
        RichText::new(format!(
            "Ln {}, Col {}",
            pane.cursor.line + 1,
            pane.cursor.col + 1,
        ))
        .small()
        .color(palette.muted),
    );

    header_ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        if pane.read_only {
            ui.label(RichText::new("[RO]").small().color(palette.muted));
        }
        let mut title = String::new();
        if pane.buf.is_dirty() {
            title.push('*');
        }
        title.push_str(&pane.label);
        if let (Some(src), Some(dst)) = (&pane.path, &pane.save_path) {
            if src != dst {
                title.push_str(&format!(" -> {}", crate::path_display_name(dst)));
            }
        }
        let mut rich = RichText::new(title).small();
        if focused {
            rich = rich.strong();
        }
        let label_resp = ui.add(egui::Label::new(rich).truncate());
        if let Some(path) = &pane.path {
            label_resp.on_hover_text(path.display().to_string());
        }
    });

    let mut top = header_rect.max.y;
    if let Some(notice) = &pane.notice {
        let banner_h = 22.0;
        let banner_rect = Rect::from_min_size(Pos2::new(area.min.x, top), vec2(area.width(), banner_h));
        ui.painter()
            .rect_filled(banner_rect, 0.0, Color32::from_rgba_unmultiplied(210, 140, 32, 48));
        let mut banner_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(banner_rect.shrink2(vec2(6.0, 0.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        banner_ui
            .add(
                egui::Label::new(RichText::new(notice).small().color(palette.status_error))
                    .truncate(),
            )
            .on_hover_text(notice);
        top = banner_rect.max.y;
    }
    PaneHeaderOutput {
        editor_rect: Rect::from_min_max(Pos2::new(area.min.x, top), area.max),
        ext_clicked,
        picked_syntax,
        toggled_lfs,
    }
}

/// Tracks the lowest occupied y-coordinate in each of the two link-map button
/// columns on one side so consecutive short or moved hunks never overlap.
#[derive(Clone, Copy, Debug)]
struct SideButtonCursor {
    primary_next_y: f32,
    secondary_next_y: f32,
}

impl SideButtonCursor {
    fn new() -> Self {
        Self {
            primary_next_y: f32::NEG_INFINITY,
            secondary_next_y: f32::NEG_INFINITY,
        }
    }

    fn place_primary(&mut self, desired_y: f32) -> f32 {
        let y = desired_y.max(self.primary_next_y);
        self.primary_next_y = y + MINI_BTN_STRIDE;
        y
    }

    fn place_secondary(&mut self, desired_y: f32) -> f32 {
        let y = desired_y.max(self.secondary_next_y);
        self.secondary_next_y = y + MINI_BTN_STRIDE;
        y
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct SideButtonLayout {
    copy: Option<Rect>,
    delete: Option<Rect>,
    move_jump: Option<Rect>,
}

/// Computes non-overlapping mini-button rectangles for one side of a diff chunk
/// inside `map_rect`, advancing `cursor` so subsequent chunks stay clear.
#[allow(clippy::too_many_arguments)]
fn layout_side_buttons(
    map_rect: Rect,
    is_left: bool,
    edge_y: (f32, f32),
    other_empty: bool,
    self_ro: bool,
    other_ro: bool,
    has_move_jump: bool,
    cursor: &mut SideButtonCursor,
) -> SideButtonLayout {
    let btn_size = vec2(MINI_BTN_SIZE, MINI_BTN_SIZE);
    let primary_x = if is_left {
        map_rect.left() + MINI_BTN_PAD
    } else {
        map_rect.right() - MINI_BTN_SIZE - MINI_BTN_PAD
    };
    let secondary_x = if is_left {
        primary_x + MINI_BTN_STRIDE
    } else {
        primary_x - MINI_BTN_STRIDE
    };
    let desired_top = edge_y.0 + 1.0;
    let hunk_h = edge_y.1 - edge_y.0;

    let copy = if !other_ro {
        let y = cursor.place_primary(desired_top);
        Some(Rect::from_min_size(Pos2::new(primary_x, y), btn_size))
    } else {
        None
    };

    let delete = if other_empty && !self_ro {
        let (dx, dy) = if let Some(copy_rect) = copy {
            if hunk_h >= 32.0 {
                (primary_x, cursor.place_primary(copy_rect.top() + MINI_BTN_STRIDE))
            } else {
                (secondary_x, cursor.place_secondary(copy_rect.top()))
            }
        } else {
            (primary_x, cursor.place_primary(desired_top))
        };
        Some(Rect::from_min_size(Pos2::new(dx, dy), btn_size))
    } else {
        None
    };

    let move_jump = if has_move_jump {
        let existing = usize::from(copy.is_some()) + usize::from(delete.is_some());
        let (jx, jy) = match existing {
            0 => (primary_x, cursor.place_primary(desired_top)),
            1 => {
                let first_top = copy.or(delete).map_or(desired_top, |r| r.top());
                if hunk_h >= 32.0 {
                    (primary_x, cursor.place_primary(first_top + MINI_BTN_STRIDE))
                } else {
                    (secondary_x, cursor.place_secondary(first_top))
                }
            }
            _ => {
                let first_top = copy.map_or(desired_top, |r| r.top());
                if hunk_h >= 50.0 {
                    (primary_x, cursor.place_primary(first_top + 2.0 * MINI_BTN_STRIDE))
                } else {
                    // Place move-jump in the inner column so an immediately
                    // following chunk's primary copy arrow keeps its outer lane.
                    (secondary_x, cursor.place_secondary(first_top + MINI_BTN_STRIDE))
                }
            }
        };
        Some(Rect::from_min_size(Pos2::new(jx, jy), btn_size))
    } else {
        None
    };

    SideButtonLayout {
        copy,
        delete,
        move_jump,
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_side_hunk_buttons(
    ui: &mut Ui,
    tab_id: Id,
    map_rect: Rect,
    pair_idx: usize,
    chunk_idx: usize,
    is_left: bool,
    layout: &SideButtonLayout,
    palette: &Palette,
) -> Option<HunkAction> {
    if let Some(rect) = layout.copy {
        let (tag, icon, tip) = if is_left {
            ("push_r", MiniButtonIcon::ArrowRight, "Copy chunk to right")
        } else {
            ("push_l", MiniButtonIcon::ArrowLeft, "Copy chunk to left")
        };
        if mini_action_button(
            ui,
            map_rect,
            tab_id.with((tag, pair_idx, chunk_idx)),
            rect,
            icon,
            tip,
            palette,
        ) {
            return Some(HunkAction::Replace {
                pair: pair_idx,
                chunk: chunk_idx,
                left_to_right: is_left,
            });
        }
    }
    if let Some(rect) = layout.delete {
        let (tag, tip) = if is_left {
            ("del_l", "Delete left chunk")
        } else {
            ("del_r", "Delete right chunk")
        };
        if mini_action_button(
            ui,
            map_rect,
            tab_id.with((tag, pair_idx, chunk_idx)),
            rect,
            MiniButtonIcon::Close,
            tip,
            palette,
        ) {
            return Some(HunkAction::Delete {
                pair: pair_idx,
                chunk: chunk_idx,
                left_side: is_left,
            });
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MiniButtonIcon {
    ArrowRight,
    ArrowLeft,
    ArrowDown,
    ArrowUp,
    ArrowLeftRight,
    Close,
}

fn move_jump_icon(chunk_idx: usize, partner_chunk: usize) -> MiniButtonIcon {
    // Compare chunk order in the aligned diff rather than raw line numbers so
    // net insertions/deletions earlier in one pane never invert the arrow.
    match partner_chunk.cmp(&chunk_idx) {
        std::cmp::Ordering::Greater => MiniButtonIcon::ArrowDown,
        std::cmp::Ordering::Less => MiniButtonIcon::ArrowUp,
        std::cmp::Ordering::Equal => MiniButtonIcon::ArrowLeftRight,
    }
}

/// Paints crisp vector icons for link-map mini buttons so arrow and close glyphs
/// never depend on font Unicode coverage.
fn paint_mini_button_icon(
    painter: &egui::Painter,
    rect: Rect,
    icon: MiniButtonIcon,
    color: Color32,
) {
    let c = rect.center();
    let stroke = Stroke::new(1.5_f32, color);
    let draw_arrow = |dir: egui::Vec2| {
        let perp = vec2(-dir.y, dir.x);
        painter.line_segment([c - dir * 3.5, c + dir * 3.0], stroke);
        painter.line(
            vec![
                c + dir * 0.5 - perp * 3.0,
                c + dir * 3.5,
                c + dir * 0.5 + perp * 3.0,
            ],
            stroke,
        );
    };
    match icon {
        MiniButtonIcon::ArrowRight => draw_arrow(vec2(1.0, 0.0)),
        MiniButtonIcon::ArrowLeft => draw_arrow(vec2(-1.0, 0.0)),
        MiniButtonIcon::ArrowDown => draw_arrow(vec2(0.0, 1.0)),
        MiniButtonIcon::ArrowUp => draw_arrow(vec2(0.0, -1.0)),
        MiniButtonIcon::ArrowLeftRight => {
            painter.line_segment([Pos2::new(c.x - 3.5, c.y), Pos2::new(c.x + 3.5, c.y)], stroke);
            painter.line(
                vec![
                    Pos2::new(c.x - 1.5, c.y - 2.5),
                    Pos2::new(c.x - 3.8, c.y),
                    Pos2::new(c.x - 1.5, c.y + 2.5),
                ],
                stroke,
            );
            painter.line(
                vec![
                    Pos2::new(c.x + 1.5, c.y - 2.5),
                    Pos2::new(c.x + 3.8, c.y),
                    Pos2::new(c.x + 1.5, c.y + 2.5),
                ],
                stroke,
            );
        }
        MiniButtonIcon::Close => {
            painter.line_segment(
                [Pos2::new(c.x - 2.8, c.y - 2.8), Pos2::new(c.x + 2.8, c.y + 2.8)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x + 2.8, c.y - 2.8), Pos2::new(c.x - 2.8, c.y + 2.8)],
                stroke,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_move_jump_button(
    ui: &mut Ui,
    tab_id: Id,
    map_rect: Rect,
    pair_idx: usize,
    chunk_idx: usize,
    partner_chunk: usize,
    is_left: bool,
    rect: Rect,
    partner_range: &Range<usize>,
    edited: bool,
    palette: &Palette,
) -> (bool, bool) {
    let icon = move_jump_icon(chunk_idx, partner_chunk);
    let line_desc = format_line_range_1based(partner_range);
    let edited_tag = if edited { " [edited]" } else { "" };
    let tooltip = if is_left {
        format!("Jump to moved destination (right {line_desc}){edited_tag}")
    } else {
        format!("Jump to moved source (left {line_desc}){edited_tag}")
    };

    let hit_rect = map_rect.intersect(rect);
    if hit_rect.width() < 4.0 || hit_rect.height() < 4.0 {
        return (false, false);
    }
    let tag = if is_left { "move_jump_l" } else { "move_jump_r" };
    let resp = ui
        .interact(hit_rect, tab_id.with((tag, pair_idx, chunk_idx)), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let accent = palette.map_color(ChunkVisual::Moved);
    let bg = if resp.hovered() {
        accent
    } else if palette.dark {
        Color32::from_rgba_unmultiplied(40, 44, 52, 220)
    } else {
        Color32::from_rgba_unmultiplied(250, 250, 252, 230)
    };
    let fg = if resp.hovered() { Color32::WHITE } else { accent };
    let painter = ui.painter_at(map_rect);
    painter.rect_filled(rect, 2.0, bg);
    painter.rect_stroke(rect, 2.0, Stroke::new(1.0_f32, accent), StrokeKind::Inside);
    paint_mini_button_icon(&painter, rect, icon, fg);
    (resp.clicked(), resp.hovered())
}

fn format_line_range_1based(range: &Range<usize>) -> String {
    if range.len() <= 1 {
        format!("line {}", range.start + 1)
    } else {
        format!("lines {}–{}", range.start + 1, range.end)
    }
}

fn move_band_tooltip(chunk: &DiffChunk, partner: &DiffChunk, edited: bool) -> String {
    let verb = if edited { "Moved & edited" } else { "Moved" };
    if chunk.kind == ChunkKind::Delete {
        format!(
            "{verb} to right {} (click to select)",
            format_line_range_1based(&partner.right)
        )
    } else {
        format!(
            "{verb} from left {} (click to select)",
            format_line_range_1based(&partner.left)
        )
    }
}

/// Monotonically clamps off-screen move connector endpoints just past the top or
/// bottom viewport edge so curves exit smoothly without popping during scrolling.
fn clamp_offscreen_move_span(span: (f32, f32), rect: Rect) -> (f32, f32) {
    const OFFSCREEN_PAD: f32 = 48.0;
    const MIN_OFFSCREEN_BAND: f32 = 6.0;
    let min_y = rect.top() - OFFSCREEN_PAD;
    let max_y = rect.bottom() + OFFSCREEN_PAD;
    let c0 = span.0.clamp(min_y - MIN_OFFSCREEN_BAND, max_y);
    let c1 = span.1.clamp(min_y, max_y + MIN_OFFSCREEN_BAND).max(c0 + 2.0);
    (c0, c1)
}

fn for_each_visible_chunk(
    left_vis: Range<usize>,
    right_vis: Range<usize>,
    mut f: impl FnMut(usize),
) {
    // Always yield chunk indices in strictly ascending order so per-column
    // button cursors advance monotonically even when unlocked panes view
    // disjoint regions with `right_vis` above `left_vis`.
    if left_vis.end < right_vis.start {
        for idx in left_vis {
            f(idx);
        }
        for idx in right_vis {
            f(idx);
        }
    } else if right_vis.end < left_vis.start {
        for idx in right_vis {
            f(idx);
        }
        for idx in left_vis {
            f(idx);
        }
    } else {
        for idx in left_vis.start.min(right_vis.start)..left_vis.end.max(right_vis.end) {
            f(idx);
        }
    }
}

fn rasterize_diffmap(
    pane: &EditorPane,
    chunks: &[DiffChunk],
    left_side: bool,
    total_vis_rows: f32,
    height: f32,
    buckets_len: usize,
) -> Vec<(usize, usize, ChunkVisual)> {
    let mut buckets: Vec<Option<ChunkVisual>> = vec![None; buckets_len];
    for chunk in chunks {
        let range = chunk.side(left_side);
        let visual = chunk_visual(chunk, left_side);
        let v0 = pane.line_to_visual_start(range.start);
        let v1 = pane.line_to_visual_start(range.end.max(range.start + 1));
        let y0 = ((v0 as f32 / total_vis_rows) * height).floor() as usize;
        let y1 = ((v1.max(v0 + 1) as f32 / total_vis_rows) * height).ceil() as usize;
        let end = y1.max(y0 + 2).min(buckets_len);
        for slot in &mut buckets[y0.min(buckets_len)..end] {
            if *slot != Some(ChunkVisual::Conflict) {
                *slot = Some(visual);
            }
        }
    }
    let mut runs = Vec::new();
    let mut row = 0usize;
    while row < buckets_len {
        let Some(kind) = buckets[row] else {
            row += 1;
            continue;
        };
        let mut end = row + 1;
        while end < buckets_len && buckets[end] == Some(kind) {
            end += 1;
        }
        runs.push((row, end, kind));
        row = end;
    }
    runs
}

/// Returns the file's `DiskStamp` when `path` is a regular working-tree file
/// whose raw bytes match `blob_bytes` identically.
///
/// Rejects symlinks, non-regular files, and files modified concurrently during
/// comparison so the pane only binds to an exact, stable working-tree match.
fn match_worktree_file(path: &Path, blob_bytes: &[u8]) -> Option<DiskStamp> {
    let sym_meta = fs::symlink_metadata(path).ok()?;
    if !sym_meta.file_type().is_file() || sym_meta.len() != blob_bytes.len() as u64 {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() != blob_bytes.len() as u64 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if sym_meta.dev() != meta.dev() || sym_meta.ino() != meta.ino() {
            return None;
        }
    }
    let stamp = DiskStamp::from_metadata(&meta);
    let mut buf = [0u8; 64 * 1024];
    let mut offset = 0usize;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let end = offset.checked_add(n)?;
        if end > blob_bytes.len() || buf[..n] != blob_bytes[offset..end] {
            return None;
        }
        offset = end;
    }
    if offset != blob_bytes.len() {
        return None;
    }
    let after_meta = file.metadata().ok()?;
    if DiskStamp::from_metadata(&after_meta) != stamp {
        return None;
    }
    // Re-stat the path itself so an atomic rename/delete/symlink swap after open is rejected.
    let after_path_meta = fs::symlink_metadata(path).ok()?;
    if !after_path_meta.file_type().is_file() || DiskStamp::from_metadata(&after_path_meta) != stamp
    {
        return None;
    }
    Some(stamp)
}

fn detect_buffer_lfs_info(path: &Path, buf: &TextBuffer) -> Option<PaneLfsInfo> {
    if buf.rope().len_bytes() > MAX_LFS_POINTER_BYTES {
        return None;
    }
    let text = buf.rope().to_string();
    let pointer = parse_lfs_pointer(text.as_bytes())?;
    let repo_root = find_repo_root(path).ok()?;
    Some(PaneLfsInfo { repo_root, pointer })
}

fn format_missing_lfs_notice(pointer: &LfsPointer) -> String {
    format!(
        "LFS object not in local cache (sha256:{}..., {}). Showing LFS pointer; run 'git lfs fetch' to download.",
        pointer.short_oid(),
        format_byte_size(pointer.size),
    )
}

enum LocalLfsResolution {
    /// Cached object was loaded (may be text, lossy UTF-8, or binary notice).
    Loaded(LoadOutcome),
    /// Object is absent from local cache during an explicit toggle; keep pointer and prompt to fetch.
    PromptFetch(LoadOutcome),
    /// Object is absent or unreadable during reload; keep checkbox checked with warning banner.
    FallbackChecked(LoadOutcome),
    /// Explicit remote fetch failed or was cancelled; revert checkbox to unchecked with notice.
    FetchFailed(LoadOutcome),
}

fn load_cached_lfs_object(obj_path: &Path, pointer: &LfsPointer) -> io::Result<LoadOutcome> {
    let mut outcome = TextBuffer::load_from_path(obj_path)?;
    if let DiskStamp::Present(stamp) = outcome.disk_stamp {
        if stamp.len != pointer.size {
            let mismatch = format!(
                "Cached LFS object size ({}) differs from pointer size ({}).",
                format_size_with_bytes(stamp.len),
                format_size_with_bytes(pointer.size),
            );
            outcome.notice = Some(match outcome.notice.take() {
                Some(existing) => format!("{existing} {mismatch}"),
                None => mismatch,
            });
        }
    }
    outcome.read_only = true;
    outcome.disk_stamp = DiskStamp::Untracked;
    Ok(outcome)
}

struct AppliedLfs {
    outcome: LoadOutcome,
    force_read_only: bool,
    resolved_lfs: bool,
    content_loaded: bool,
    prompt_fetch: bool,
}

fn apply_lfs_resolution(
    resolution: LocalLfsResolution,
    default_read_only: bool,
) -> AppliedLfs {
    match resolution {
        LocalLfsResolution::Loaded(outcome) => AppliedLfs {
            outcome,
            force_read_only: true,
            resolved_lfs: true,
            content_loaded: true,
            prompt_fetch: false,
        },
        LocalLfsResolution::FallbackChecked(outcome) => AppliedLfs {
            outcome,
            force_read_only: true,
            resolved_lfs: true,
            content_loaded: false,
            prompt_fetch: false,
        },
        LocalLfsResolution::PromptFetch(outcome) => AppliedLfs {
            outcome,
            force_read_only: default_read_only,
            resolved_lfs: false,
            content_loaded: false,
            prompt_fetch: true,
        },
        LocalLfsResolution::FetchFailed(outcome) => AppliedLfs {
            outcome,
            force_read_only: default_read_only,
            resolved_lfs: false,
            content_loaded: false,
            prompt_fetch: false,
        },
    }
}

fn resolve_missing_lfs_object(
    repo_root: &Path,
    pointer: &LfsPointer,
    mut pointer_outcome: LoadOutcome,
    mode: &LfsLoadMode,
    cancel: &LfsCancelToken,
) -> LocalLfsResolution {
    match mode {
        LfsLoadMode::ResolveCachePrompt => LocalLfsResolution::PromptFetch(pointer_outcome),
        LfsLoadMode::FetchAndResolve(expected) => {
            if pointer.oid != expected.oid {
                pointer_outcome.notice = Some(format!(
                    "LFS pointer changed before fetch (expected sha256:{}..., found sha256:{}...). Click 'LFS content' again to confirm.",
                    expected.short_oid(),
                    pointer.short_oid(),
                ));
                return LocalLfsResolution::FetchFailed(pointer_outcome);
            }
            match fetch_local_lfs_object(repo_root, pointer, cancel) {
                Ok(obj_path) => match load_cached_lfs_object(&obj_path, pointer) {
                    Ok(outcome) => LocalLfsResolution::Loaded(outcome),
                    Err(err) => {
                        pointer_outcome.notice = Some(format!(
                            "Fetched LFS object, but failed to read {}: {err}. Showing LFS pointer.",
                            obj_path.display()
                        ));
                        LocalLfsResolution::FetchFailed(pointer_outcome)
                    }
                },
                Err(LfsFetchError::Cancelled) => LocalLfsResolution::FetchFailed(pointer_outcome),
                Err(LfsFetchError::Failed(err)) => {
                    let detail = err.trim_end_matches('.');
                    pointer_outcome.notice = Some(format!(
                        "Failed to fetch LFS object: {detail}. Showing LFS pointer."
                    ));
                    LocalLfsResolution::FetchFailed(pointer_outcome)
                }
            }
        }
        _ => {
            pointer_outcome.read_only = true;
            pointer_outcome.notice = Some(format_missing_lfs_notice(pointer));
            LocalLfsResolution::FallbackChecked(pointer_outcome)
        }
    }
}

fn resolve_local_lfs_outcome(
    repo_root: &Path,
    pointer: &LfsPointer,
    mut pointer_outcome: LoadOutcome,
    mode: &LfsLoadMode,
    cancel: &LfsCancelToken,
) -> LocalLfsResolution {
    match find_local_lfs_object(repo_root, pointer) {
        Ok(Some(obj_path)) => match load_cached_lfs_object(&obj_path, pointer) {
            Ok(outcome) => LocalLfsResolution::Loaded(outcome),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                resolve_missing_lfs_object(repo_root, pointer, pointer_outcome, mode, cancel)
            }
            Err(err) => {
                pointer_outcome.notice = Some(format!(
                    "Failed to read cached LFS object {}: {err}. Showing LFS pointer.",
                    obj_path.display()
                ));
                if matches!(mode, LfsLoadMode::FetchAndResolve(_)) {
                    LocalLfsResolution::FetchFailed(pointer_outcome)
                } else {
                    pointer_outcome.read_only = true;
                    LocalLfsResolution::FallbackChecked(pointer_outcome)
                }
            }
        },
        Ok(None) => resolve_missing_lfs_object(repo_root, pointer, pointer_outcome, mode, cancel),
        Err(err) => {
            let detail = err.trim_end_matches('.');
            pointer_outcome.notice = Some(format!(
                "Failed to locate local LFS cache: {detail}. Showing LFS pointer."
            ));
            if matches!(mode, LfsLoadMode::FetchAndResolve(_)) {
                LocalLfsResolution::FetchFailed(pointer_outcome)
            } else {
                pointer_outcome.read_only = true;
                LocalLfsResolution::FallbackChecked(pointer_outcome)
            }
        }
    }
}

fn load_file_pane(
    index: usize,
    path: PathBuf,
    lfs_mode: &LfsLoadMode,
    cancel: &LfsCancelToken,
) -> LoadedPane {
    let mut force_read_only = false;
    let mut lfs_info = None;
    let mut resolved_lfs = false;
    let mut lfs_content_loaded = false;
    let mut prompt_fetch_lfs = false;
    let outcome = match TextBuffer::load_from_path(&path) {
        Ok(loaded) => {
            if !matches!(lfs_mode, LfsLoadMode::Disabled)
                && matches!(loaded.disk_stamp, DiskStamp::Present(_))
                && !loaded.read_only
            {
                lfs_info = detect_buffer_lfs_info(&path, &loaded.buffer);
            }
            if let Some(info) = lfs_info.as_ref().filter(|_| lfs_mode.resolves_lfs()) {
                let applied = apply_lfs_resolution(
                    resolve_local_lfs_outcome(
                        &info.repo_root,
                        &info.pointer,
                        loaded,
                        lfs_mode,
                        cancel,
                    ),
                    false,
                );
                force_read_only = applied.force_read_only;
                resolved_lfs = applied.resolved_lfs;
                lfs_content_loaded = applied.content_loaded;
                prompt_fetch_lfs = applied.prompt_fetch;
                Ok(applied.outcome)
            } else {
                Ok(loaded)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(LoadOutcome {
            buffer: TextBuffer::new(),
            notice: Some(format!("File does not exist yet: {}", path.display())),
            read_only: false,
            disk_stamp: DiskStamp::Missing,
        }),
        Err(err) => Err(format!("Failed to read {}: {err}", path.display())),
    };
    LoadedPane {
        index,
        syntax_hint: Some(path),
        outcome,
        force_read_only,
        bound_worktree: None,
        lfs_info,
        resolved_lfs,
        lfs_content_loaded,
        prompt_fetch_lfs,
    }
}

#[allow(clippy::too_many_arguments)]
fn load_git_blob_pane(
    index: usize,
    repo_root: PathBuf,
    spec: OsString,
    syntax_hint: PathBuf,
    missing_notice: String,
    worktree_match: Option<PathBuf>,
    lfs_mode: &LfsLoadMode,
    cancel: &LfsCancelToken,
) -> LoadedPane {
    let mut force_read_only = true;
    let mut bound_worktree = None;
    let mut lfs_info = None;
    let mut resolved_lfs = false;
    let mut lfs_content_loaded = false;
    let mut prompt_fetch_lfs = false;
    let outcome = match read_git_blob_probed(&repo_root, &spec, cancel) {
        Ok(GitBlobLoad::Bytes(bytes)) => {
            if !matches!(lfs_mode, LfsLoadMode::Disabled) {
                lfs_info = parse_lfs_pointer(&bytes).map(|pointer| PaneLfsInfo {
                    repo_root: repo_root.clone(),
                    pointer,
                });
            }
            let mut outcome = TextBuffer::from_bytes(&bytes);
            if let Some(info) = lfs_info.as_ref().filter(|_| lfs_mode.resolves_lfs()) {
                let applied = apply_lfs_resolution(
                    resolve_local_lfs_outcome(
                        &info.repo_root,
                        &info.pointer,
                        outcome,
                        lfs_mode,
                        cancel,
                    ),
                    true,
                );
                outcome = applied.outcome;
                force_read_only = applied.force_read_only;
                resolved_lfs = applied.resolved_lfs;
                lfs_content_loaded = applied.content_loaded;
                prompt_fetch_lfs = applied.prompt_fetch;
            } else if !outcome.read_only {
                if let Some(wt_path) = worktree_match {
                    if let Some(stamp) = match_worktree_file(&wt_path, &bytes) {
                        outcome.disk_stamp = stamp;
                        force_read_only = false;
                        bound_worktree = Some(wt_path);
                    }
                }
            }
            Ok(outcome)
        }
        Ok(GitBlobLoad::Binary) => Ok(TextBuffer::binary_load_outcome()),
        Ok(GitBlobLoad::Missing) => Ok(LoadOutcome {
            buffer: TextBuffer::new(),
            notice: Some(missing_notice),
            read_only: true,
            disk_stamp: DiskStamp::Untracked,
        }),
        Err(err) => Err(err),
    };
    LoadedPane {
        index,
        syntax_hint: Some(syntax_hint),
        outcome,
        force_read_only,
        bound_worktree,
        lfs_info,
        resolved_lfs,
        lfs_content_loaded,
        prompt_fetch_lfs,
    }
}

fn spawn_file_loader(
    ctx: egui::Context,
    jobs: Vec<LoadJob>,
) -> (Receiver<Vec<LoadedPane>>, Arc<LfsCancelToken>) {
    spawn_file_loader_with_notifier(crate::RepaintNotifier::from_ctx(ctx), jobs)
}

fn spawn_file_loader_with_notifier(
    notifier: crate::RepaintNotifier,
    jobs: Vec<LoadJob>,
) -> (Receiver<Vec<LoadedPane>>, Arc<LfsCancelToken>) {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let worker_cancel = Arc::clone(&cancel);
    thread::Builder::new()
        .name("contra-loader".into())
        .spawn(move || {
            let run_job = |job: LoadJob| match job.source {
                PaneSource::File(path) => {
                    load_file_pane(job.index, path, &job.lfs_mode, &worker_cancel)
                }
                PaneSource::GitBlob {
                    repo_root,
                    spec,
                    syntax_hint,
                    missing_notice,
                    worktree_match,
                } => load_git_blob_pane(
                    job.index,
                    repo_root,
                    spec,
                    syntax_hint,
                    missing_notice,
                    worktree_match,
                    &job.lfs_mode,
                    &worker_cancel,
                ),
                PaneSource::Empty { .. } => {
                    unreachable!("empty pane sources are not queued for async loading")
                }
            };
            // Run blocking file/Git I/O on dedicated scoped threads rather than
            // Rayon's global CPU pool so slow or blocked reads cannot starve diffs.
            let results: Vec<LoadedPane> = if jobs.len() <= 1 {
                jobs.into_iter().map(run_job).collect()
            } else {
                thread::scope(|s| {
                    let handles: Vec<_> = jobs
                        .into_iter()
                        .map(|job| {
                            let run = &run_job;
                            s.spawn(move || run(job))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("pane loader worker panicked"))
                        .collect()
                })
            };
            let _ = tx.send(results);
            notifier.request_repaint();
        })
        .expect("failed to spawn file loader thread");
    (rx, cancel)
}

fn inline_cache_key_for_chunk(
    chunks: &[DiffChunk],
    pair_idx: usize,
    chunk_idx: usize,
) -> Option<(usize, usize)> {
    let chunk = chunks.get(chunk_idx)?;
    if chunk.kind == ChunkKind::Replace {
        Some((pair_idx, chunk_idx))
    } else if let Some(m) = chunk.moved.filter(|m| m.edited) {
        let src_idx = if chunk.kind == ChunkKind::Delete {
            chunk_idx
        } else {
            m.partner_chunk
        };
        Some((pair_idx, src_idx))
    } else {
        None
    }
}

fn chunk_visual(chunk: &DiffChunk, left_side: bool) -> ChunkVisual {
    if chunk.conflict {
        return ChunkVisual::Conflict;
    }
    if chunk.moved.is_some() {
        return ChunkVisual::Moved;
    }
    match (chunk.kind, left_side) {
        (ChunkKind::Insert, false) | (ChunkKind::Delete, true) => ChunkVisual::Insert,
        (ChunkKind::Insert, true) | (ChunkKind::Delete, false) => ChunkVisual::Delete,
        (ChunkKind::Replace, _) => ChunkVisual::Replace,
    }
}

/// Maps a diff chunk to its link-map ribbon color. Both one-sided insertions and
/// deletions connect to the green highlight on whichever pane holds the lines,
/// so the middle link ribbon uses `ChunkVisual::Insert` in both directions.
fn link_chunk_visual(chunk: &DiffChunk) -> ChunkVisual {
    if chunk.conflict {
        return ChunkVisual::Conflict;
    }
    if chunk.moved.is_some() {
        return ChunkVisual::Moved;
    }
    match chunk.kind {
        ChunkKind::Insert | ChunkKind::Delete => ChunkVisual::Insert,
        ChunkKind::Replace => ChunkVisual::Replace,
    }
}

fn chunk_y_span(
    pane: &EditorPane,
    range: &Range<usize>,
    origin_y: f32,
    scroll_y: f32,
    row_h: f32,
) -> (f32, f32) {
    let v0 = pane.line_to_visual_start(range.start);
    let y0 = origin_y + (v0 as f64 * row_h as f64 - scroll_y as f64) as f32;
    let y1 = if range.is_empty() {
        y0 + 2.0
    } else {
        let v1 = pane.line_to_visual_start(range.end);
        origin_y + (v1 as f64 * row_h as f64 - scroll_y as f64) as f32
    };
    (y0, y1)
}

fn cubic_eval(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let mt = 1.0 - t;
    mt * mt * mt * p0 + 3.0 * mt * mt * t * p1 + 3.0 * mt * t * t * p2 + t * t * t * p3
}

/// Renders a filled vertical quad strip between two horizontal-tangent cubic
/// Bezier curves so both convex and concave S-curves tessellate cleanly.
fn draw_bezier_ribbon(
    painter: &egui::Painter,
    x0: f32,
    x1: f32,
    left_y: (f32, f32),
    right_y: (f32, f32),
    fill: Color32,
    stroke: Stroke,
) {
    let xm = (x0 + x1) * 0.5;
    let mut mesh = Mesh::default();
    for step in 0..=BEZIER_SEGMENTS {
        let t = step as f32 / BEZIER_SEGMENTS as f32;
        let x = cubic_eval(x0, xm, xm, x1, t);
        let yt = cubic_eval(left_y.0, left_y.0, right_y.0, right_y.0, t);
        let yb = cubic_eval(left_y.1, left_y.1, right_y.1, right_y.1, t);
        mesh.vertices.push(Vertex {
            pos: Pos2::new(x, yt),
            uv: WHITE_UV,
            color: fill,
        });
        mesh.vertices.push(Vertex {
            pos: Pos2::new(x, yb),
            uv: WHITE_UV,
            color: fill,
        });
        if step > 0 {
            let base = (step as u32 - 1) * 2;
            mesh.indices.extend_from_slice(&[base, base + 1, base + 2, base + 1, base + 3, base + 2]);
        }
    }
    painter.add(egui::Shape::mesh(mesh));

    let top_curve = CubicBezierShape::from_points_stroke(
        [
            Pos2::new(x0, left_y.0),
            Pos2::new(xm, left_y.0),
            Pos2::new(xm, right_y.0),
            Pos2::new(x1, right_y.0),
        ],
        false,
        Color32::TRANSPARENT,
        stroke,
    );
    let bot_curve = CubicBezierShape::from_points_stroke(
        [
            Pos2::new(x0, left_y.1),
            Pos2::new(xm, left_y.1),
            Pos2::new(xm, right_y.1),
            Pos2::new(x1, right_y.1),
        ],
        false,
        Color32::TRANSPARENT,
        stroke,
    );
    painter.add(top_curve);
    painter.add(bot_curve);
}

fn mini_action_button(
    ui: &mut Ui,
    clip_rect: Rect,
    id: Id,
    rect: Rect,
    icon: MiniButtonIcon,
    tooltip: &str,
    palette: &Palette,
) -> bool {
    let hit_rect = clip_rect.intersect(rect);
    if hit_rect.width() < 4.0 || hit_rect.height() < 4.0 {
        return false;
    }
    let resp = ui
        .interact(hit_rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let bg = if resp.hovered() {
        palette.status_modified
    } else if palette.dark {
        Color32::from_rgba_unmultiplied(40, 44, 52, 220)
    } else {
        Color32::from_rgba_unmultiplied(250, 250, 252, 230)
    };
    let fg = if resp.hovered() {
        Color32::WHITE
    } else {
        palette.editor_text
    };
    let painter = ui.painter_at(clip_rect);
    painter.rect_filled(rect, 2.0, bg);
    painter.rect_stroke(rect, 2.0, Stroke::new(1.0_f32, palette.gutter_border), StrokeKind::Inside);
    paint_mini_button_icon(&painter, rect, icon, fg);
    resp.clicked()
}

fn parse_positive_1based(s: &str) -> Option<usize> {
    let s = s.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: usize = s.parse().ok()?;
    value.checked_sub(1)
}

/// Parses a 1-based `line` or `line:col` specification into 0-based indices.
fn parse_goto_line_spec(input: &str) -> Option<(usize, Option<usize>)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split(':');
    let line = parse_positive_1based(parts.next()?)?;
    let col = match parts.next() {
        None => None,
        Some(col_str) => {
            if parts.next().is_some() {
                return None;
            }
            Some(parse_positive_1based(col_str)?)
        }
    };
    Some((line, col))
}

fn poll_tab_shortcut(ui: &Ui, bar_input_focused: bool) -> Option<TabShortcut> {
    if crate::refresh_shortcut_pressed(ui) {
        return Some(TabShortcut::Refresh);
    }
    const NONE: Modifiers = Modifiers::NONE;
    const SHIFT: Modifiers = Modifiers::SHIFT;
    const CMD: Modifiers = Modifiers::COMMAND;
    const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
    const ALT: Modifiers = Modifiers::ALT;
    const ALT_SHIFT: Modifiers = Modifiers::ALT.plus(Modifiers::SHIFT);

    const ALWAYS_BINDINGS: &[(Modifiers, Key, TabShortcut)] = &[
        (CMD, Key::F, TabShortcut::Find),
        (CMD, Key::H, TabShortcut::Replace),
        (CMD, Key::G, TabShortcut::GotoLine),
        (NONE, Key::F3, TabShortcut::FindNext(false)),
        (SHIFT, Key::F3, TabShortcut::FindNext(true)),
        (CMD, Key::S, TabShortcut::Save),
        (CMD_SHIFT, Key::S, TabShortcut::SaveAs),
        (CMD_SHIFT, Key::L, TabShortcut::SaveAll),
        (ALT, Key::E, TabShortcut::OpenExternal),
    ];
    const PANE_BINDINGS: &[(Modifiers, Key, TabShortcut)] = &[
        (NONE, Key::Escape, TabShortcut::StopAction),
        (NONE, Key::F9, TabShortcut::ToggleOverviewMap),
        (CMD, Key::D, TabShortcut::StepChange(1)),
        (CMD, Key::E, TabShortcut::StepChange(-1)),
        (CMD, Key::I, TabShortcut::StepConflict(-1)),
        (CMD, Key::J, TabShortcut::StepConflict(-1)),
        (CMD, Key::K, TabShortcut::StepConflict(1)),
        (ALT, Key::ArrowDown, TabShortcut::StepChange(1)),
        (ALT, Key::ArrowUp, TabShortcut::StepChange(-1)),
        (ALT, Key::PageDown, TabShortcut::StepPane(1)),
        (ALT, Key::PageUp, TabShortcut::StepPane(-1)),
        (ALT, Key::ArrowLeft, TabShortcut::Chunk(ChunkShortcut::PushLeft)),
        (ALT, Key::ArrowRight, TabShortcut::Chunk(ChunkShortcut::PushRight)),
        (ALT_SHIFT, Key::ArrowLeft, TabShortcut::Chunk(ChunkShortcut::PullLeft)),
        (ALT_SHIFT, Key::ArrowRight, TabShortcut::Chunk(ChunkShortcut::PullRight)),
        (ALT, Key::OpenBracket, TabShortcut::Chunk(ChunkShortcut::CopyLeftUp)),
        (ALT, Key::CloseBracket, TabShortcut::Chunk(ChunkShortcut::CopyRightUp)),
        (ALT, Key::Semicolon, TabShortcut::Chunk(ChunkShortcut::CopyLeftDown)),
        (ALT, Key::Quote, TabShortcut::Chunk(ChunkShortcut::CopyRightDown)),
        (ALT, Key::Delete, TabShortcut::Chunk(ChunkShortcut::Delete)),
        (ALT, Key::Backslash, TabShortcut::SwapPanes),
    ];

    ui.input_mut(|i| {
        crate::consume_exact_binding(i, ALWAYS_BINDINGS).or_else(|| {
            (!bar_input_focused)
                .then(|| crate::consume_exact_binding(i, PANE_BINDINGS))
                .flatten()
        })
    })
}

/// Selects the initial focused pane for a diff tab: the middle (merged) pane
/// for 3-way diffs, or the rightmost editable pane (falling back to the right
/// pane when all panes are read-only) for 2-way diffs.
fn default_focused_pane(panes: &[EditorPane]) -> usize {
    if panes.len() == 3 {
        1
    } else {
        panes
            .iter()
            .rposition(|p| !p.read_only)
            .unwrap_or_else(|| panes.len().saturating_sub(1))
    }
}

/// Computes the vertical viewport anchor fraction (`0.0` at top, `0.35` in the
/// middle, `1.0` at bottom) so scroll-lock smoothly reaches top-of-file and
/// bottom-of-file insertions in sibling panes.
fn scroll_anchor_bias(scroll_y: f32, max_scroll_y: f32, viewport_h: f32) -> f32 {
    const BASE_BIAS: f32 = 0.35;
    if max_scroll_y <= 0.0 || viewport_h <= 0.0 {
        return 0.0;
    }
    let y = scroll_y.clamp(0.0, max_scroll_y);
    let top_zone = (viewport_h * BASE_BIAS).max(1.0);
    let bot_zone = (viewport_h * (1.0 - BASE_BIAS)).max(1.0);
    if max_scroll_y <= top_zone + bot_zone {
        return (y / max_scroll_y).clamp(0.0, 1.0);
    }
    if y < top_zone {
        BASE_BIAS * (y / top_zone)
    } else if y > max_scroll_y - bot_zone {
        let t = ((y - (max_scroll_y - bot_zone)) / bot_zone).clamp(0.0, 1.0);
        BASE_BIAS + (1.0 - BASE_BIAS) * t
    } else {
        BASE_BIAS
    }
}

/// Maps a scroll anchor line across diff chunks, ensuring that reaching the
/// exact bottom of the shorter pane reveals any trailing zero-length EOF hunk
/// in the longer sibling pane.
fn map_scroll_anchor(
    chunks: &[DiffChunk],
    line: f32,
    forward: bool,
    at_bottom: bool,
) -> f32 {
    let mapped = map_line_across_chunks(chunks, line, forward);
    if at_bottom {
        if let Some(last) = chunks.last() {
            let src = last.side(forward);
            let dst = last.side(!forward);
            if src.is_empty() && line >= src.start as f32 {
                return mapped.max(dst.end as f32);
            }
        }
    }
    mapped
}

/// Resolves `(src_pane, dst_pane)` matching Meld's `filediff.py` push/pull/copy rules.
fn action_panes_for_chunk_shortcut(
    pane_count: usize,
    focused: usize,
    shortcut: ChunkShortcut,
) -> Option<(usize, usize)> {
    let (direction, reverse) = match shortcut {
        ChunkShortcut::PushLeft | ChunkShortcut::CopyLeftUp | ChunkShortcut::CopyLeftDown
            if pane_count == 2 =>
        {
            return Some((1, 0));
        }
        ChunkShortcut::PushRight | ChunkShortcut::CopyRightUp | ChunkShortcut::CopyRightDown
            if pane_count == 2 =>
        {
            return Some((0, 1));
        }
        ChunkShortcut::PushLeft | ChunkShortcut::CopyLeftUp | ChunkShortcut::CopyLeftDown => (-1, false),
        ChunkShortcut::PushRight | ChunkShortcut::CopyRightUp | ChunkShortcut::CopyRightDown => (1, false),
        ChunkShortcut::PullLeft => (-1, true),
        ChunkShortcut::PullRight => (1, true),
        ChunkShortcut::Delete => return None,
    };
    let neighbor = focused as isize + direction;
    if neighbor < 0 || neighbor as usize >= pane_count {
        return None;
    }
    let neighbor = neighbor as usize;
    Some(if reverse { (neighbor, focused) } else { (focused, neighbor) })
}

fn chunk_at_line(
    chunks: &[DiffChunk],
    left_side: bool,
    line: usize,
    diff_line_count: usize,
    ends_with_eol: bool,
) -> Option<usize> {
    let idx = chunks.partition_point(|c| {
        let r = c.side(left_side);
        r.end < line || (r.end == line && !r.is_empty())
    });
    // Prefer a non-empty chunk containing `line` over a preceding empty anchor
    // at the same line (e.g. a moved Delete split from an adjacent Insert).
    let mut empty_match = None;
    for (check, chunk) in chunks.iter().enumerate().skip(idx) {
        let r = chunk.side(left_side);
        if r.contains(&line) {
            return Some(check);
        }
        if r.is_empty() && r.start == line {
            empty_match.get_or_insert(check);
            continue;
        }
        // Without a trailing newline the caret clamps to the last content row (`diff_line_count - 1`),
        // so match an empty insertion anchor positioned immediately after EOF (`diff_line_count..diff_line_count`).
        if empty_match.is_none()
            && !ends_with_eol
            && r.is_empty()
            && r.start == diff_line_count
            && line + 1 == diff_line_count
        {
            empty_match = Some(check);
        }
        break;
    }
    empty_match
}

/// Returns `(first_nav, last_nav)` index spans for each merged middle-pane conflict cluster.
/// Relies on `nav_items` being sorted by middle-pane chunk start line (via `rebuild_nav_items(true)`).
fn conflict_nav_clusters(
    pane_count: usize,
    pairs: &[Vec<DiffChunk>],
    nav_items: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    if pane_count != 3 {
        return Vec::new();
    }
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut cluster_end: Option<usize> = None;
    for (nav_idx, &(pair_idx, chunk_idx)) in nav_items.iter().enumerate() {
        let chunk = &pairs[pair_idx][chunk_idx];
        if !chunk.conflict {
            continue;
        }
        let mid = chunk.side(pair_idx == 1);
        if let Some(end) = cluster_end.filter(|&end| mid.start <= end) {
            cluster_end = Some(end.max(mid.end));
            out.last_mut().unwrap().1 = nav_idx;
        } else {
            cluster_end = Some(mid.end);
            out.push((nav_idx, nav_idx));
        }
    }
    out
}

fn wrap_toolbar_label(wrap_lines: bool, wrap_to_window: bool, wrap_width: usize) -> String {
    if !wrap_lines {
        "Wrap: Off".into()
    } else if wrap_to_window {
        "Wrap: Window".into()
    } else {
        format!("Wrap: {wrap_width}")
    }
}

fn wrap_width_options(current: usize) -> Vec<usize> {
    let mut widths = Vec::with_capacity(WRAP_WIDTH_PRESETS.len() + 1);
    let mut inserted_current = WRAP_WIDTH_PRESETS.contains(&current);
    for &preset in WRAP_WIDTH_PRESETS {
        if !inserted_current && current < preset {
            widths.push(current);
            inserted_current = true;
        }
        widths.push(preset);
    }
    if !inserted_current {
        widths.push(current);
    }
    widths
}

fn show_wrap_toolbar_combo(ui: &mut Ui, id: Id, appearance: &mut DiffAppearance<'_>) {
    show_toolbar_combo(ui, 120.0, |ui, width| {
        let label = wrap_toolbar_label(
            *appearance.wrap_lines,
            *appearance.wrap_to_window,
            *appearance.wrap_width,
        );
        ComboBox::from_id_salt(id.with("wrap_mode"))
            .selected_text(label)
            .width(width)
            .truncate()
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(!*appearance.wrap_lines, "Off")
                    .on_hover_text("Do not wrap long lines")
                    .clicked()
                {
                    *appearance.wrap_lines = false;
                }
                if ui
                    .selectable_label(
                        *appearance.wrap_lines && *appearance.wrap_to_window,
                        "Window width",
                    )
                    .on_hover_text("Wrap lines dynamically to fit each diff pane's visible width")
                    .clicked()
                {
                    *appearance.wrap_lines = true;
                    *appearance.wrap_to_window = true;
                }
                ui.separator();
                for cols in wrap_width_options(*appearance.wrap_width) {
                    let selected = *appearance.wrap_lines
                        && !*appearance.wrap_to_window
                        && *appearance.wrap_width == cols;
                    if ui
                        .selectable_label(selected, format!("{cols} columns"))
                        .clicked()
                    {
                        *appearance.wrap_lines = true;
                        *appearance.wrap_to_window = false;
                        *appearance.wrap_width = cols;
                    }
                }
            })
            .response
            .on_hover_text("Line wrapping: Off, Window width, or fixed column width");
    });
}

fn format_font_size(size: f32) -> String {
    if (size - size.round()).abs() < 0.05 {
        format!("{:.0} pt", size.round())
    } else {
        format!("{size:.1} pt")
    }
}

fn font_size_options(current: f32) -> Vec<f32> {
    let mut sizes = Vec::with_capacity(DIFF_FONT_SIZE_PRESETS.len() + 1);
    let mut inserted_current = DIFF_FONT_SIZE_PRESETS
        .iter()
        .any(|&preset| (preset - current).abs() < 0.05);
    for &preset in DIFF_FONT_SIZE_PRESETS {
        if !inserted_current && current < preset {
            sizes.push(current);
            inserted_current = true;
        }
        sizes.push(preset);
    }
    if !inserted_current {
        sizes.push(current);
    }
    sizes
}

fn toolbar_ui_scale(ui: &Ui) -> f32 {
    let body_pt = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Body)
        .map_or(DEFAULT_UI_FONT_SIZE, |f| f.size);
    (body_pt / DEFAULT_UI_FONT_SIZE).max(1.0)
}

/// Allocates a fixed-width horizontal slot inside `ui.horizontal_wrapped` so egui's
/// `ComboBox` wraps cleanly onto the next row when space runs out and `.truncate()`
/// bounds label width to the slot width rather than expanding to the full row.
fn show_toolbar_combo<R>(
    ui: &mut Ui,
    base_width: f32,
    add_contents: impl FnOnce(&mut Ui, f32) -> R,
) -> R {
    let width = (base_width * toolbar_ui_scale(ui)).min(ui.max_rect().width().max(64.0));
    ui.allocate_ui_with_layout(
        vec2(width, ui.spacing().interact_size.y),
        Layout::left_to_right(Align::Center),
        |ui| add_contents(ui, width),
    )
    .inner
}

/// Groups a toolbar label with its fixed-width `ComboBox` inside a single wrapped
/// item so the label never splits across lines or separates from its dropdown when
/// `ui.horizontal_wrapped` wraps to a new row.
fn show_labeled_toolbar_combo<R>(
    ui: &mut Ui,
    label: &str,
    base_combo_width: f32,
    palette: &Palette,
    add_contents: impl FnOnce(&mut Ui, f32) -> R,
) -> R {
    let combo_width =
        (base_combo_width * toolbar_ui_scale(ui)).min(ui.max_rect().width().max(64.0));
    let font_id = egui::TextStyle::Body.resolve(ui.style());
    let label_width = ui
        .fonts(|f| {
            f.layout_no_wrap(label.to_owned(), font_id, palette.muted)
                .size()
                .x
        })
        .ceil();
    let spacing = ui.spacing().item_spacing.x;
    let total_width =
        (label_width + spacing + combo_width + 4.0).min(ui.max_rect().width().max(64.0));
    let bounded_combo_width = (total_width - label_width - spacing).clamp(48.0, combo_width);
    ui.allocate_ui_with_layout(
        vec2(total_width, ui.spacing().interact_size.y),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add(egui::Label::new(RichText::new(label).color(palette.muted)).extend());
            add_contents(ui, bounded_combo_width)
        },
    )
    .inner
}

fn show_appearance_controls(
    ui: &mut Ui,
    id: Id,
    appearance: &mut DiffAppearance<'_>,
    palette: &Palette,
) {
    show_labeled_toolbar_combo(ui, "Theme:", 144.0, palette, |ui, width| {
        ComboBox::from_id_salt(id.with("theme"))
            .selected_text(appearance.theme.label())
            .width(width)
            .truncate()
            .show_ui(ui, |ui| {
                for &theme_id in ThemeId::ALL {
                    ui.selectable_value(appearance.theme, theme_id, theme_id.label());
                }
            })
            .response
            .on_hover_text("Color theme for the application and diff panes");
    });

    show_labeled_toolbar_combo(ui, "Diff colors:", 92.0, palette, |ui, width| {
        ComboBox::from_id_salt(id.with("diff_color_strength"))
            .selected_text(appearance.diff_color_strength.label())
            .width(width)
            .truncate()
            .show_ui(ui, |ui| {
                for &strength in DiffColorStrength::ALL {
                    ui.selectable_value(appearance.diff_color_strength, strength, strength.label())
                        .on_hover_text(strength.description());
                }
            })
            .response
            .on_hover_text("Strength of diff highlight backgrounds (Subtle, Medium, or Strong)");
    });

    show_labeled_toolbar_combo(ui, "Font:", 180.0, palette, |ui, width| {
        let font_label = appearance
            .font_family
            .as_deref()
            .unwrap_or("Default font");
        ComboBox::from_id_salt(id.with("font_family"))
            .selected_text(font_label)
            .width(width)
            .height(320.0)
            .truncate()
            .show_ui(ui, |ui| {
                let is_default = appearance.font_family.is_none();
                if ui
                    .selectable_label(is_default, "Default (built-in monospace)")
                    .clicked()
                {
                    *appearance.font_family = None;
                }
                let selected_lower = appearance.font_family.as_deref().map(str::to_lowercase);
                let fonts = appearance.font_catalog.fonts_for(FontSlot::Editor);
                let in_list = fonts.zip(selected_lower.as_deref()).is_some_and(|(list, sel)| {
                    list.iter().any(|f| f.family.to_lowercase() == sel)
                });
                if let Some(custom) = appearance.font_family.as_deref().filter(|_| !in_list) {
                    let _ = ui.selectable_label(true, custom);
                }
                if appearance.font_catalog.is_scanning() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Scanning system fonts...").color(palette.muted));
                    });
                } else if let Some(fonts) = fonts {
                    for font in fonts {
                        let selected =
                            selected_lower.as_deref() == Some(font.family.to_lowercase().as_str());
                        if ui.selectable_label(selected, &font.family).clicked() {
                            *appearance.font_family = Some(font.family.clone());
                        }
                    }
                }
                if let Some(err) = appearance.font_catalog.scan_error() {
                    ui.label(RichText::new(err).small().color(palette.status_error));
                }
            })
            .response
            .on_hover_text("Monospace font family for diff text");
    });

    show_labeled_toolbar_combo(ui, "Size:", 68.0, palette, |ui, width| {
        ComboBox::from_id_salt(id.with("font_size"))
            .selected_text(format_font_size(*appearance.font_size))
            .width(width)
            .truncate()
            .show_ui(ui, |ui| {
                for size in font_size_options(*appearance.font_size) {
                    let selected = (*appearance.font_size - size).abs() < 0.05;
                    if ui.selectable_label(selected, format_font_size(size)).clicked() {
                        *appearance.font_size = size;
                    }
                }
            })
            .response
            .on_hover_text("Font size for diff text");
    });

    ui.checkbox(appearance.syntax_highlight, "Syntax highlight")
        .on_hover_text("Enable or disable language syntax highlighting in diff panes");
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestAppearance {
        theme: ThemeId,
        diff_color_strength: DiffColorStrength,
        font_family: Option<String>,
        font_size: f32,
        wrap_lines: bool,
        wrap_to_window: bool,
        wrap_width: usize,
        syntax_highlight: bool,
        font_catalog: FontCatalogState,
    }

    impl Default for TestAppearance {
        fn default() -> Self {
            Self {
                theme: ThemeId::Dark,
                diff_color_strength: DiffColorStrength::default(),
                font_family: None,
                font_size: 13.0,
                wrap_lines: false,
                wrap_to_window: false,
                wrap_width: 100,
                syntax_highlight: true,
                font_catalog: FontCatalogState::default(),
            }
        }
    }

    impl TestAppearance {
        fn borrow(&mut self) -> DiffAppearance<'_> {
            DiffAppearance {
                theme: &mut self.theme,
                diff_color_strength: &mut self.diff_color_strength,
                font_family: &mut self.font_family,
                font_size: &mut self.font_size,
                wrap_lines: &mut self.wrap_lines,
                wrap_to_window: &mut self.wrap_to_window,
                wrap_width: &mut self.wrap_width,
                syntax_highlight: &mut self.syntax_highlight,
                font_catalog: &self.font_catalog,
            }
        }
    }

    #[test]
    fn action_panes_match_meld_directionality() {
        assert_eq!(action_panes_for_chunk_shortcut(2, 0, ChunkShortcut::PushLeft), Some((1, 0)));
        assert_eq!(action_panes_for_chunk_shortcut(2, 1, ChunkShortcut::PushRight), Some((0, 1)));
        // 2-way CopyUp/CopyDown work regardless of which pane currently has focus.
        for focused in [0, 1] {
            assert_eq!(
                action_panes_for_chunk_shortcut(2, focused, ChunkShortcut::CopyLeftUp),
                Some((1, 0))
            );
            assert_eq!(
                action_panes_for_chunk_shortcut(2, focused, ChunkShortcut::CopyLeftDown),
                Some((1, 0))
            );
            assert_eq!(
                action_panes_for_chunk_shortcut(2, focused, ChunkShortcut::CopyRightUp),
                Some((0, 1))
            );
            assert_eq!(
                action_panes_for_chunk_shortcut(2, focused, ChunkShortcut::CopyRightDown),
                Some((0, 1))
            );
        }
        assert_eq!(action_panes_for_chunk_shortcut(2, 1, ChunkShortcut::PullLeft), Some((0, 1)));
        assert_eq!(action_panes_for_chunk_shortcut(2, 0, ChunkShortcut::PullLeft), None);
        assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::PushLeft), Some((1, 0)));
        assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::PushRight), Some((1, 2)));
        assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::CopyLeftUp), Some((1, 0)));
        assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::CopyRightDown), Some((1, 2)));
        assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::PullLeft), Some((0, 1)));
        assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::PullRight), Some((2, 1)));
    }

    #[test]
    fn scroll_lock_edge_ramp_reaches_header_and_footer_insertions() {
        let vh = 200.0;
        let max_y = 800.0;
        assert_eq!(scroll_anchor_bias(0.0, max_y, vh), 0.0);
        assert!((scroll_anchor_bias(70.0, max_y, vh) - 0.35).abs() < 1e-5);
        assert!((scroll_anchor_bias(400.0, max_y, vh) - 0.35).abs() < 1e-5);
        assert_eq!(scroll_anchor_bias(max_y, max_y, vh), 1.0);

        // Header insertion (left: 0..0, right: 0..40): top of left maps to line 0 of right.
        let header_chunks = vec![DiffChunk {
            left: 0..0,
            right: 0..40,
            kind: ChunkKind::Insert,
            conflict: false,
            moved: None,
        }];
        let top_bias = scroll_anchor_bias(0.0, max_y, vh);
        let mapped_top = map_scroll_anchor(&header_chunks, 0.0, true, false);
        assert_eq!(mapped_top, 0.0);
        assert_eq!(mapped_top * 20.0 - vh * top_bias, 0.0);

        // EOF insertion (left: 50..50, right: 50..90): bottom of left reaches line 90 of right.
        let footer_chunks = vec![DiffChunk {
            left: 50..50,
            right: 50..90,
            kind: ChunkKind::Insert,
            conflict: false,
            moved: None,
        }];
        let mapped_bot = map_scroll_anchor(&footer_chunks, 50.0, true, true);
        assert_eq!(mapped_bot, 90.0);
    }

    #[test]
    fn link_map_button_layout_prevents_horizontal_and_vertical_overlaps() {
        let map_rect = Rect::from_min_size(Pos2::new(0.0, 0.0), vec2(LINK_MAP_WIDTH, 400.0));
        let mut left_cursor = SideButtonCursor::new();
        let mut right_cursor = SideButtonCursor::new();

        // 1-line moved Delete followed immediately by 1-line Replace on the left,
        // plus an adjacent 1-line Insert on the right at the same y-range.
        let l1 = layout_side_buttons(map_rect, true, (100.0, 117.0), true, false, false, true, &mut left_cursor);
        let l2 = layout_side_buttons(map_rect, true, (117.0, 134.0), false, false, false, false, &mut left_cursor);
        let r1 = layout_side_buttons(map_rect, false, (100.0, 117.0), true, false, false, true, &mut right_cursor);
        let r2 = layout_side_buttons(map_rect, false, (117.0, 134.0), false, false, false, false, &mut right_cursor);

        let all_rects: Vec<Rect> = [l1, l2, r1, r2]
            .into_iter()
            .flat_map(|l| [l.copy, l.delete, l.move_jump])
            .flatten()
            .collect();
        assert_eq!(all_rects.len(), 8);
        for (i, a) in all_rects.iter().enumerate() {
            assert!(a.left() >= map_rect.left() && a.right() <= map_rect.right());
            for b in &all_rects[i + 1..] {
                assert!(
                    !a.intersects(*b),
                    "link-map mini buttons must not overlap: {a:?} vs {b:?}"
                );
            }
        }

        // Disjoint unlocked scroll with right_vis above left_vis must iterate in ascending order.
        let mut order = Vec::new();
        for_each_visible_chunk(10..13, 1..4, |idx| order.push(idx));
        assert_eq!(order, vec![1, 2, 3, 10, 11, 12]);
    }

    #[test]
    fn chunk_at_line_matches_ranges_and_empty_anchors() {
        let chunks = vec![
            DiffChunk {
                left: 2..2,
                right: 2..4,
                kind: ChunkKind::Insert,
                conflict: false,
                moved: None,
            },
            DiffChunk {
                left: 6..9,
                right: 8..10,
                kind: ChunkKind::Replace,
                conflict: false,
                moved: None,
            },
        ];
        assert_eq!(chunk_at_line(&chunks, true, 1, 10, true), None);
        assert_eq!(chunk_at_line(&chunks, true, 2, 10, true), Some(0));
        assert_eq!(chunk_at_line(&chunks, true, 6, 10, true), Some(1));
        assert_eq!(chunk_at_line(&chunks, true, 9, 10, true), None);

        let eof_insert = vec![DiffChunk {
            left: 2..2,
            right: 2..3,
            kind: ChunkKind::Insert,
            conflict: false,
            moved: None,
        }];
        assert_eq!(chunk_at_line(&eof_insert, true, 1, 2, false), Some(0));
        assert_eq!(chunk_at_line(&eof_insert, true, 1, 2, true), None);

        // When an empty anchor precedes a non-empty chunk at the same line (as after
        // splitting a partially moved Replace chunk), prefer the non-empty chunk.
        let split_pair = vec![
            DiffChunk {
                left: 0..3,
                right: 0..0,
                kind: ChunkKind::Delete,
                conflict: false,
                moved: None,
            },
            DiffChunk {
                left: 3..3,
                right: 0..4,
                kind: ChunkKind::Insert,
                conflict: false,
                moved: None,
            },
        ];
        assert_eq!(chunk_at_line(&split_pair, false, 0, 10, true), Some(1));
    }

    #[test]
    fn conflict_nav_clusters_spans_merged_entries() {
        let pairs = vec![
            vec![DiffChunk {
                left: 0..2,
                right: 1..3,
                kind: ChunkKind::Replace,
                conflict: true,
                moved: None,
            }],
            vec![DiffChunk {
                left: 2..4,
                right: 2..4,
                kind: ChunkKind::Replace,
                conflict: true,
                moved: None,
            }],
        ];
        let nav_items = vec![(0, 0), (1, 0)];
        assert_eq!(conflict_nav_clusters(3, &pairs, &nav_items), vec![(0, 1)]);
    }

    fn sync_diff_for_test(tab: &mut FileDiffTab) {
        tab.next_generation += 1;
        tab.min_generation = tab.next_generation;
        let res = crate::diff_engine::compute_diff(
            tab.next_generation,
            &[tab.panes[0].buf.rope().clone(), tab.panes[1].buf.rope().clone()],
            tab.current_revisions(),
            tab.options.clone(),
        );
        tab.view.applied_generation = res.generation;
        tab.diff_revisions = res.revisions;
        tab.diff_options_applied = res.options;
        tab.view.pairs = res.pairs;
        tab.diff_pending = false;
        tab.view.rebuild_nav_items(false);
    }

    fn make_two_way_tab(ctx: &egui::Context, left: &str, right: &str) -> FileDiffTab {
        let specs = vec![
            PaneSpec {
                label: "L".into(),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: false,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "R".into(),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: false,
                },
                reload_source: None,
            },
        ];
        let mut tab = FileDiffTab::new(
            ctx,
            1,
            "L | R".into(),
            specs,
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        let empty_mappings = CompiledFiletypeMappings::default();
        tab.panes[0].set_buffer(TextBuffer::from_str_content(left), None, &empty_mappings);
        tab.panes[1].set_buffer(TextBuffer::from_str_content(right), None, &empty_mappings);
        sync_diff_for_test(&mut tab);
        tab
    }

    #[test]
    fn middle_bar_hunk_actions_and_interleaved_edits_undo_and_redo_chronologically() {
        let ctx = egui::Context::default();
        let mut tab = make_two_way_tab(&ctx, "left_a\nsame\nleft_b\n", "right_a\nsame\nright_b\n");
        tab.focused_pane = 0;

        // Apply middle-bar Replace from Left -> Right (modifies pane 1 even though pane 0 was focused).
        assert!(tab.apply_action(HunkAction::Replace {
            pair: 0,
            chunk: 0,
            left_to_right: true,
        }));
        assert_eq!(tab.panes[1].buf.rope().to_string(), "left_a\nsame\nright_b\n");
        assert_eq!(tab.focused_pane, 1);
        assert!(tab.can_undo());

        sync_diff_for_test(&mut tab);

        // Apply middle-bar Delete on Left pane (modifies pane 0).
        assert!(tab.apply_action(HunkAction::Delete {
            pair: 0,
            chunk: 0,
            left_side: true,
        }));
        assert_eq!(tab.panes[0].buf.rope().to_string(), "left_a\nsame\n");
        assert_eq!(tab.focused_pane, 0);

        // Undo reverses pane 0 Delete first, then pane 1 Replace in exact reverse order.
        assert!(tab.undo_last());
        assert_eq!(tab.panes[0].buf.rope().to_string(), "left_a\nsame\nleft_b\n");
        assert_eq!(tab.focused_pane, 0);
        assert!(tab.can_undo());
        assert!(tab.can_redo());

        assert!(tab.undo_last());
        assert_eq!(tab.panes[1].buf.rope().to_string(), "right_a\nsame\nright_b\n");
        assert_eq!(tab.focused_pane, 1);
        assert!(!tab.can_undo());
        assert!(tab.can_redo());

        // Redo reapplies pane 1 Replace, then pane 0 Delete.
        assert!(tab.redo_last());
        assert_eq!(tab.panes[1].buf.rope().to_string(), "left_a\nsame\nright_b\n");
        assert!(tab.redo_last());
        assert_eq!(tab.panes[0].buf.rope().to_string(), "left_a\nsame\n");
        assert!(!tab.can_redo());
    }

    #[test]
    fn ctrl_z_and_ctrl_y_work_after_middle_bar_action_without_editor_focus() {
        let ctx = egui::Context::default();
        let mut tab = make_two_way_tab(&ctx, "alpha\n", "beta\n");
        let palette = Palette::dark();
        let mut prefs = FileDiffSettings::default();
        let opts = EditorViewOptions::default();

        // Apply middle-bar action modifying right pane.
        assert!(tab.apply_action(HunkAction::Replace {
            pair: 0,
            chunk: 0,
            left_to_right: true,
        }));
        assert_eq!(tab.panes[1].buf.rope().to_string(), "alpha\n");

        // Clear any egui focus and send Ctrl+Z directly.
        tab.needs_focus = false;
        let undo_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Z,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut appearance = TestAppearance::default();
        let _ = ctx.run(undo_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
            });
        });
        assert_eq!(tab.panes[1].buf.rope().to_string(), "beta\n");
        assert!(tab.can_redo());

        // Send Ctrl+Y to redo.
        let redo_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Y,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let _ = ctx.run(redo_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
            });
        });
        assert_eq!(tab.panes[1].buf.rope().to_string(), "alpha\n");
    }

    #[test]
    fn undo_respects_find_focus_settings_modal_swap_and_interleaved_typing() {
        let ctx = egui::Context::default();
        let mut tab = make_two_way_tab(&ctx, "one\n", "two\n");
        let palette = Palette::dark();
        let mut prefs = FileDiffSettings::default();
        let opts = EditorViewOptions::default();

        // Interleaved edits across panes break coalescing so each pane step undoes separately.
        let edit_pane = |tab: &mut FileDiffTab, pane_idx: usize, ch: &str| {
            if tab.undo_history.last() != Some(&pane_idx) {
                tab.panes[pane_idx].buf.break_undo_coalescing();
            }
            let prev_seq = tab.panes[pane_idx].buf.undo_seq();
            let pos = tab.panes[pane_idx].cursor;
            let c = tab.panes[pane_idx].buf.pos_to_char(pos);
            tab.panes[pane_idx].cursor = tab.panes[pane_idx].buf.replace_chars(
                c..c,
                ch,
                pos,
                None,
                crate::text_buf::EditGroup::InsertWord,
            );
            tab.record_pane_edit(pane_idx, prev_seq);
        };

        edit_pane(&mut tab, 0, "A");
        edit_pane(&mut tab, 1, "B");
        edit_pane(&mut tab, 0, "C");
        assert_eq!(tab.panes[0].buf.rope().to_string(), "ACone\n");
        assert_eq!(tab.panes[1].buf.rope().to_string(), "Btwo\n");

        // Ctrl+Z while shortcuts are disabled (e.g. Settings open) must not touch buffers or history.
        let ctrl_z = || egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Z,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut appearance = TestAppearance::default();
        let _ = ctx.run(ctrl_z(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, false);
            });
        });
        assert_eq!(tab.panes[0].buf.rope().to_string(), "ACone\n");

        // Swapping panes remaps undo_history targets cleanly.
        tab.swap_left_and_right_panes();
        assert_eq!(tab.panes[1].buf.rope().to_string(), "ACone\n");
        assert!(tab.undo_last());
        assert_eq!(tab.panes[1].buf.rope().to_string(), "Aone\n");
        assert!(tab.undo_last());
        assert_eq!(tab.panes[0].buf.rope().to_string(), "two\n");
        assert!(tab.undo_last());
        assert_eq!(tab.panes[1].buf.rope().to_string(), "one\n");

        // No-op apply_hunk leaves redo_history intact.
        assert!(tab.can_redo());
        assert!(!tab.panes[1].apply_hunk(0..1, "one\n"));
        assert!(tab.can_redo());
    }

    #[test]
    fn find_replace_save_as_and_meld_shortcuts_work() {
        let ctx = egui::Context::default();
        let mut tab = make_two_way_tab(&ctx, "foo bar foo\nbaz FOO\n", "other\n");
        let palette = Palette::for_theme(ThemeId::Dark);
        let mut prefs = FileDiffSettings::default();
        let opts = EditorViewOptions::default();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };

        // Ctrl+H opens Find & Replace bar.
        let send_key = |ctx: &egui::Context, tab: &mut FileDiffTab, prefs: &mut FileDiffSettings, mods: Modifiers, key: Key| {
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: mods,
                }],
                ..Default::default()
            };
            let mut appearance = TestAppearance::default();
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(ui, prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
                });
            });
        };

        send_key(&ctx, &mut tab, &mut prefs, Modifiers::COMMAND, Key::H);
        assert!(tab.find_open);
        assert!(tab.find_replace_mode);

        // Single replace selects first match on initial call, then replaces on next call.
        tab.find_query = "foo".into();
        tab.replace_query = "qux".into();
        tab.find_case_sensitive = false;
        tab.focused_pane = 0;
        tab.replace_one();
        assert_eq!(tab.panes[0].buf.rope().to_string(), "foo bar foo\nbaz FOO\n");
        tab.replace_one();
        assert_eq!(tab.panes[0].buf.rope().to_string(), "qux bar foo\nbaz FOO\n");

        // Replace All replaces remaining matches in one atomic undoable edit.
        tab.replace_all();
        assert_eq!(tab.panes[0].buf.rope().to_string(), "qux bar qux\nbaz qux\n");
        assert!(tab.undo_last());
        assert_eq!(tab.panes[0].buf.rope().to_string(), "qux bar foo\nbaz FOO\n");
        // No-op replace_one / replace_all must preserve redo history across panes.
        assert!(tab.can_redo());
        tab.find_query = "qux".into();
        tab.replace_query = "qux".into();
        tab.find_case_sensitive = true;
        tab.replace_one();
        tab.replace_one();
        tab.replace_all();
        assert!(tab.can_redo());
        assert!(tab.undo_last());
        assert_eq!(tab.panes[0].buf.rope().to_string(), "foo bar foo\nbaz FOO\n");

        // Escape closes Find/Replace first, then cancels an active loader and reschedules diff.
        tab.stop_current_action();
        assert!(!tab.find_open);
        let (_tx, rx) = mpsc::channel();
        tab.clear_diff_state();
        tab.loader_rx = Some(rx);
        tab.panes[0].loading = true;
        tab.stop_current_action();
        assert!(tab.loader_rx.is_none());
        assert!(!tab.panes[0].loading);
        for _ in 0..40 {
            tab.poll_background();
            if !tab.diff_pending && !tab.diff_stale() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!tab.diff_stale());

        // Save As writes to disk and rebinds writable pane path/label/sources.
        let dir = tempfile::tempdir().unwrap();
        let new_path = dir.path().join("saved_copy.rs");
        tab.apply_save_as(0, new_path.clone());
        assert_eq!(std::fs::read_to_string(&new_path).unwrap(), "foo bar foo\nbaz FOO\n");
        assert_eq!(tab.panes[0].path.as_deref(), Some(new_path.as_path()));
        assert_eq!(tab.panes[0].label, "saved_copy.rs");

        // Save As on read-only pane writes copy without making pane writable.
        tab.panes[1].read_only = true;
        let ro_copy = dir.path().join("ro_copy.txt");
        tab.apply_save_as(1, ro_copy.clone());
        assert_eq!(std::fs::read_to_string(&ro_copy).unwrap(), "other\n");
        assert!(tab.panes[1].read_only);
        assert_ne!(tab.panes[1].path.as_deref(), Some(ro_copy.as_path()));

        // Shift+Alt+Left pulls from left pane; Shift+Alt+Right pulls from right pane.
        let mut pull_tab = make_two_way_tab(&ctx, "left_line\n", "right_line\n");
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let mut appearance = TestAppearance::default();
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                pull_tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
            });
        });
        for _ in 0..40 {
            pull_tab.poll_background();
            if !pull_tab.diff_pending && !pull_tab.view.pairs[0].is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        pull_tab.focused_pane = 1;
        pull_tab.panes[1].cursor = crate::text_buf::Pos { line: 0, col: 0 };
        send_key(
            &ctx,
            &mut pull_tab,
            &mut prefs,
            Modifiers::ALT.plus(Modifiers::SHIFT),
            Key::ArrowLeft,
        );
        assert_eq!(pull_tab.panes[1].buf.rope().to_string(), "left_line\n");

        let mut pull_right_tab = make_two_way_tab(&ctx, "left_v1\n", "right_v2\n");
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let mut appearance = TestAppearance::default();
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                pull_right_tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
            });
        });
        for _ in 0..40 {
            pull_right_tab.poll_background();
            if !pull_right_tab.diff_pending && !pull_right_tab.view.pairs[0].is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        pull_right_tab.focused_pane = 0;
        pull_right_tab.panes[0].cursor = crate::text_buf::Pos { line: 0, col: 0 };
        send_key(
            &ctx,
            &mut pull_right_tab,
            &mut prefs,
            Modifiers::ALT.plus(Modifiers::SHIFT),
            Key::ArrowRight,
        );
        assert_eq!(pull_right_tab.panes[0].buf.rope().to_string(), "right_v2\n");

        // 3-way Alt+\ swaps left (0) and right (2) panes while keeping middle (1)
        // and remapping any pending save_as_rx pane index; Ctrl+I jumps to previous conflict.
        let specs = ["L", "M", "R"]
            .into_iter()
            .map(|lbl| PaneSpec {
                label: lbl.into(),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: false,
                },
                reload_source: None,
            })
            .collect();
        let mut tab3 = FileDiffTab::new(
            &ctx,
            77,
            "L | M | R".into(),
            specs,
            &prefs,
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        let empty_mappings = CompiledFiletypeMappings::default();
        tab3.panes[0].set_buffer(TextBuffer::from_str_content("left1\nsame\nleft2\n"), None, &empty_mappings);
        tab3.panes[1].set_buffer(TextBuffer::from_str_content("mid1\nsame\nmid2\n"), None, &empty_mappings);
        tab3.panes[2].set_buffer(TextBuffer::from_str_content("right1\nsame\nright2\n"), None, &empty_mappings);
        let (_stx, srx) = mpsc::channel();
        tab3.save_as_rx = Some((0, srx));
        tab3.focused_pane = 0;
        tab3.swap_left_and_right_panes();
        assert_eq!(tab3.panes[0].buf.rope().to_string(), "right1\nsame\nright2\n");
        assert_eq!(tab3.panes[1].buf.rope().to_string(), "mid1\nsame\nmid2\n");
        assert_eq!(tab3.panes[2].buf.rope().to_string(), "left1\nsame\nleft2\n");
        assert_eq!(tab3.focused_pane, 2);
        assert_eq!(tab3.save_as_rx.as_ref().map(|(i, _)| *i), Some(2));
        assert_eq!(tab3.title(), "R | M | L");
        tab3.save_as_rx = None;

        for _ in 0..40 {
            tab3.poll_background();
            if !tab3.diff_pending && tab3.conflict_count() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(tab3.conflict_count(), 2);
        tab3.view.active_nav = Some(tab3.view.nav_items.len() - 1);
        send_key(&ctx, &mut tab3, &mut prefs, Modifiers::COMMAND, Key::I);
        assert_eq!(tab3.view.active_nav, Some(0));
    }

    #[test]
    fn reload_confirms_dirty_edits_and_save_detects_external_disk_changes() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let left_path = dir.path().join("left.txt");
        let right_path = dir.path().join("right.txt");
        std::fs::write(&left_path, "left v1\n").unwrap();
        std::fs::write(&right_path, "right v1\n").unwrap();

        let specs = vec![
            PaneSpec {
                label: "left.txt".into(),
                path: Some(left_path.clone()),
                save_path: Some(left_path.clone()),
                source: PaneSource::File(left_path.clone()),
                reload_source: None,
            },
            PaneSpec {
                label: "right.txt".into(),
                path: Some(right_path.clone()),
                save_path: Some(right_path.clone()),
                source: PaneSource::File(right_path.clone()),
                reload_source: None,
            },
        ];
        let mut tab = FileDiffTab::new(
            &ctx,
            99,
            "left.txt | right.txt".into(),
            specs,
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        for _ in 0..80 {
            tab.poll_background();
            if !tab.is_loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!tab.is_loading());
        assert_eq!(tab.panes[0].buf.rope().to_string(), "left v1\n");

        // Dirtying pane 0 causes request_reload to open a confirmation modal instead of discarding edits.
        tab.panes[0].buf.replace_chars(
            0..4,
            "EDIT",
            crate::text_buf::Pos::default(),
            None,
            crate::text_buf::EditGroup::Discrete,
        );
        assert!(tab.has_unsaved_changes());
        tab.request_reload(&ctx);
        assert!(tab.has_modal_open());
        assert!(!tab.is_loading());
        assert_eq!(tab.panes[0].buf.rope().to_string(), "EDIT v1\n");

        // Escape dismisses the reload modal without discarding edits.
        let palette = Palette::dark();
        let esc = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(esc.clone(), |ctx| {
            tab.show_modal(ctx, &palette);
        });
        assert!(!tab.has_modal_open());
        assert_eq!(tab.panes[0].buf.rope().to_string(), "EDIT v1\n");

        // Dirty pane still loading must cause save_all to report an error and return false.
        tab.panes[0].loading = true;
        assert!(!tab.save_all());
        assert!(tab
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("still loading")));
        tab.panes[0].loading = false;

        // External on-disk change triggers save-conflict modal on both save_focused and save_all.
        std::fs::write(&left_path, "external change on disk!\n").unwrap();
        tab.focused_pane = 0;
        tab.save_focused();
        assert!(tab.has_modal_open());
        assert_eq!(
            std::fs::read_to_string(&left_path).unwrap(),
            "external change on disk!\n"
        );
        let _ = ctx.run(esc.clone(), |ctx| {
            tab.show_modal(ctx, &palette);
        });
        assert!(!tab.has_modal_open());

        assert!(!tab.save_all());
        assert!(tab.has_modal_open());
        assert_eq!(
            std::fs::read_to_string(&left_path).unwrap(),
            "external change on disk!\n"
        );

        // When save_path differs from path (--output), reloading a save conflict loads save_path.
        let out_path = dir.path().join("output.txt");
        std::fs::write(&out_path, "external output content\n").unwrap();
        tab.panes[0].save_path = Some(out_path.clone());
        tab.reload_conflict_panes(&ctx, &[0]);
        for _ in 0..80 {
            tab.poll_background();
            if !tab.is_loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!tab.is_loading());
        assert_eq!(tab.panes[0].buf.rope().to_string(), "external output content\n");
    }

    #[test]
    fn font_size_dropdown_formats_and_preserves_custom_half_point_sizes() {
        assert_eq!(format_font_size(13.0), "13 pt");
        assert_eq!(format_font_size(13.5), "13.5 pt");

        let standard = font_size_options(13.0);
        assert_eq!(standard.len(), DIFF_FONT_SIZE_PRESETS.len());

        let with_custom = font_size_options(13.5);
        assert_eq!(with_custom.len(), DIFF_FONT_SIZE_PRESETS.len() + 1);
        let idx = with_custom
            .iter()
            .position(|&s| (s - 13.5).abs() < f32::EPSILON)
            .expect("custom size should be inserted");
        assert_eq!(with_custom[idx - 1], 13.0);
        assert_eq!(with_custom[idx + 1], 14.0);
    }

    #[test]
    fn ui_toolbar_starts_collapsed_and_wraps_within_viewport_when_expanded() {
        let ctx = egui::Context::default();
        let mut tab = make_two_way_tab(&ctx, "a\n", "b\n");
        assert!(!tab.is_ui_toolbar_open());
        let palette = Palette::for_theme(ThemeId::HighContrastDark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut appearance = TestAppearance {
            theme: ThemeId::HighContrastDark,
            font_family: Some("Very Long Custom Monospace Font Family Name Extra Regular".into()),
            ..TestAppearance::default()
        };

        let render_toolbars = |tab: &mut FileDiffTab, appearance: &mut TestAppearance, width: f32| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 600.0))),
                ..Default::default()
            };
            let mut rect = Rect::NOTHING;
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    rect = ui
                        .scope(|ui| {
                            let mut diff_appearance = appearance.borrow();
                            tab.show_toolbar(ui, &mut diff_appearance, &palette, &ext);
                            if tab.ui_toolbar_open {
                                tab.show_ui_toolbar(ui, &mut diff_appearance, &palette);
                            }
                        })
                        .response
                        .rect;
                });
            });
            rect
        };

        // Collapsed at default width fits cleanly within viewport and takes less height than expanded.
        let collapsed_wide = render_toolbars(&mut tab, &mut appearance, 1360.0);
        assert!(
            collapsed_wide.right() <= 1361.0,
            "collapsed toolbar overflowed 1360px: {collapsed_wide:?}"
        );

        tab.ui_toolbar_open = true;
        let expanded_wide = render_toolbars(&mut tab, &mut appearance, 1360.0);
        assert!(
            expanded_wide.right() <= 1361.0,
            "expanded toolbars overflowed 1360px: {expanded_wide:?}"
        );
        assert!(
            expanded_wide.height() > collapsed_wide.height() + 10.0,
            "expanding UI toolbar should add the second toolbar row: collapsed={collapsed_wide:?}, expanded={expanded_wide:?}"
        );

        // At narrow widths (e.g. 520px), the expanded UI toolbar wraps instead of overflowing.
        let expanded_narrow = render_toolbars(&mut tab, &mut appearance, 520.0);
        assert!(
            expanded_narrow.right() <= 521.0,
            "expanded toolbars overflowed 520px: {expanded_narrow:?}"
        );
        assert!(
            expanded_narrow.height() > expanded_wide.height() + 10.0,
            "expected narrow viewport to wrap toolbar controls: wide={expanded_wide:?}, narrow={expanded_narrow:?}"
        );
    }

    #[test]
    fn wrap_toolbar_helpers_format_labels_and_preserve_custom_widths() {
        assert_eq!(wrap_toolbar_label(false, false, 100), "Wrap: Off");
        assert_eq!(wrap_toolbar_label(false, true, 100), "Wrap: Off");
        assert_eq!(wrap_toolbar_label(true, true, 100), "Wrap: Window");
        assert_eq!(wrap_toolbar_label(true, false, 100), "Wrap: 100");
        assert_eq!(wrap_toolbar_label(true, false, 72), "Wrap: 72");

        assert_eq!(wrap_width_options(100), vec![80, 100, 120, 160]);
        assert_eq!(wrap_width_options(72), vec![72, 80, 100, 120, 160]);
        assert_eq!(wrap_width_options(140), vec![80, 100, 120, 140, 160]);
        assert_eq!(wrap_width_options(200), vec![80, 100, 120, 160, 200]);
    }

    #[test]
    fn wrap_to_window_tracks_viewport_width_and_keeps_panes_aligned() {
        let ctx = egui::Context::default();
        let long_line = format!("{}\n", "a".repeat(200));
        // Asymmetric line counts (1 line vs 1001 lines) produce different gutter digit widths;
        // both panes must still share one column width so identical lines wrap identically.
        let right_text = format!("{long_line}{}", "x\n".repeat(1000));
        let mut tab = make_two_way_tab(&ctx, &long_line, &right_text);
        let palette = Palette::dark();
        let mut prefs = FileDiffSettings::default();
        let opts = EditorViewOptions::default();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut appearance = TestAppearance {
            wrap_lines: true,
            wrap_to_window: true,
            wrap_width: 100,
            ..TestAppearance::default()
        };

        let mut run_at = |tab: &mut FileDiffTab, appearance: &mut TestAppearance, width: f32| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 600.0))),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
                });
            });
            tab.last_wrap_width.expect("wrap width should be active")
        };

        let narrow_cols = run_at(&mut tab, &mut appearance, 760.0);
        let left_rows_narrow = tab.panes[0].line_to_visual_start(1);
        let right_rows_narrow = tab.panes[1].line_to_visual_start(1);
        assert!(left_rows_narrow > 1);
        assert_eq!(left_rows_narrow, right_rows_narrow);

        let wide_cols = run_at(&mut tab, &mut appearance, 1400.0);
        assert!(
            wide_cols > narrow_cols,
            "expected window-width wrap columns to grow with viewport: narrow={narrow_cols}, wide={wide_cols}"
        );
        assert_eq!(
            tab.panes[0].line_to_visual_start(1),
            tab.panes[1].line_to_visual_start(1)
        );

        // Shrinking back to narrow recomputes the exact narrow width and resets horizontal scroll.
        tab.panes[0].set_scroll_x(120.0);
        let shrunk_cols = run_at(&mut tab, &mut appearance, 760.0);
        assert_eq!(shrunk_cols, narrow_cols);
        assert_eq!(tab.panes[0].scroll_x, 0.0);
    }

    fn run_git_test(dir: &Path, args: &[&str]) {
        #[cfg(windows)]
        let null_config = "NUL";
        #[cfg(not(windows))]
        let null_config = "/dev/null";
        let status = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", null_config)
            .args(args)
            .status()
            .expect("git command should run");
        assert!(status.success(), "git {args:?} failed");
    }

    fn wait_for_tab_load(tab: &mut FileDiffTab) {
        for _ in 0..200 {
            tab.poll_background();
            if !tab.is_loading() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for FileDiffTab background load");
    }

    #[test]
    fn git_blob_right_pane_binds_to_matching_worktree_for_edited_new_and_staged_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git_test(root, &["init", "-q"]);
        run_git_test(root, &["config", "user.email", "test@example.com"]);
        run_git_test(root, &["config", "user.name", "Test"]);

        std::fs::write(root.join("edited.txt"), "v1\n").unwrap();
        std::fs::write(root.join("diverged.txt"), "base\n").unwrap();
        std::fs::write(root.join("staged.txt"), "stage base\n").unwrap();
        std::fs::write(root.join("bin.dat"), b"old\x00bin").unwrap();
        std::fs::write(root.join("latin1.txt"), b"old\xfftext\n").unwrap();
        run_git_test(root, &["add", "."]);
        run_git_test(root, &["commit", "-q", "-m", "initial"]);

        std::fs::write(root.join("edited.txt"), "v2\n").unwrap();
        std::fs::write(root.join("added.txt"), "brand new\n").unwrap();
        std::fs::write(root.join("empty.txt"), "").unwrap();
        std::fs::write(root.join("diverged.txt"), "committed\n").unwrap();
        std::fs::write(root.join("bin.dat"), b"new\x00bin").unwrap();
        std::fs::write(root.join("latin1.txt"), b"new\xfftext\n").unwrap();
        run_git_test(root, &["add", "."]);
        run_git_test(root, &["commit", "-q", "-m", "second"]);

        // Diverge one file in the working tree and stage another matching the working tree.
        std::fs::write(root.join("diverged.txt"), "worktree edit\n").unwrap();
        std::fs::write(root.join("staged.txt"), "staged and matching\n").unwrap();
        run_git_test(root, &["add", "staged.txt"]);

        let ctx = egui::Context::default();
        let make_blob_spec = |label: &str, spec: &str, rel: &str, wt_match: bool| PaneSpec {
            label: label.into(),
            path: None,
            save_path: None,
            source: PaneSource::GitBlob {
                repo_root: root.to_path_buf(),
                spec: OsString::from(spec),
                syntax_hint: root.join(rel),
                missing_notice: "Missing".into(),
                worktree_match: wt_match.then(|| root.join(rel)),
            },
            reload_source: None,
        };

        // 1. Edited file matching worktree binds as editable, focuses right pane, saves, and survives reload.
        let mut edited_tab = FileDiffTab::new(
            &ctx,
            201,
            "edited.txt".into(),
            vec![
                make_blob_spec("HEAD~1:edited.txt", "HEAD~1:edited.txt", "edited.txt", false),
                make_blob_spec("HEAD:edited.txt", "HEAD:edited.txt", "edited.txt", true),
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut edited_tab);
        assert!(edited_tab.panes[0].read_only);
        assert!(!edited_tab.panes[1].read_only);
        assert_eq!(edited_tab.focused_pane, 1);
        assert_eq!(edited_tab.panes[1].label, "HEAD:edited.txt (Worktree)");
        assert_eq!(edited_tab.panes[1].save_path.as_deref(), Some(root.join("edited.txt").as_path()));
        assert!(!edited_tab.panes[1].has_external_disk_change());

        edited_tab.panes[1].buf.replace_chars(
            0..2,
            "v3",
            crate::text_buf::Pos::default(),
            None,
            crate::text_buf::EditGroup::Discrete,
        );
        assert!(edited_tab.save_all());
        assert_eq!(std::fs::read_to_string(root.join("edited.txt")).unwrap(), "v3\n");

        // Reload keeps the pane bound to the working tree with the saved content.
        edited_tab.reload_files(&ctx);
        wait_for_tab_load(&mut edited_tab);
        assert!(!edited_tab.panes[1].read_only);
        assert_eq!(edited_tab.panes[1].label, "HEAD:edited.txt (Worktree)");
        assert_eq!(edited_tab.panes[1].buf.rope().to_string(), "v3\n");

        // External disk edits are detected via the captured DiskStamp.
        std::fs::write(root.join("edited.txt"), "external edit\n").unwrap();
        assert!(edited_tab.panes[1].has_external_disk_change());

        // 2. Newly added file matching worktree also binds as editable.
        let mut added_tab = FileDiffTab::new(
            &ctx,
            202,
            "added.txt".into(),
            vec![
                PaneSpec {
                    label: "HEAD~1:added.txt".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::Empty {
                        notice: Some("File does not exist in HEAD~1.".into()),
                        read_only: true,
                    },
                    reload_source: None,
                },
                make_blob_spec("HEAD:added.txt", "HEAD:added.txt", "added.txt", true),
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut added_tab);
        assert!(added_tab.panes[0].read_only);
        assert!(!added_tab.panes[1].read_only);
        assert_eq!(added_tab.focused_pane, 1);
        assert_eq!(added_tab.panes[1].label, "HEAD:added.txt (Worktree)");
        added_tab.panes[1].buf.replace_chars(
            0..5,
            "BRAND",
            crate::text_buf::Pos::default(),
            None,
            crate::text_buf::EditGroup::Discrete,
        );
        assert!(added_tab.save_all());
        assert_eq!(std::fs::read_to_string(root.join("added.txt")).unwrap(), "BRAND new\n");

        // 3. Staged (--cached) file matching worktree binds as editable, tracks its initial
        // DiskStamp before any save/reload, and preserves binding across pane swap.
        let mut staged_tab = FileDiffTab::new(
            &ctx,
            203,
            "staged.txt".into(),
            vec![
                make_blob_spec("HEAD:staged.txt", "HEAD:staged.txt", "staged.txt", false),
                make_blob_spec("INDEX:staged.txt", ":staged.txt", "staged.txt", true),
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut staged_tab);
        assert!(staged_tab.panes[0].read_only);
        assert!(!staged_tab.panes[1].read_only);
        assert_eq!(staged_tab.focused_pane, 1);
        assert_eq!(staged_tab.panes[1].label, "INDEX:staged.txt (Worktree)");
        assert!(!staged_tab.panes[1].has_external_disk_change());
        std::fs::write(root.join("staged.txt"), "external modification\n").unwrap();
        assert!(staged_tab.panes[1].has_external_disk_change());
        staged_tab.swap_left_and_right_panes();
        assert!(!staged_tab.panes[0].read_only);
        assert!(staged_tab.panes[1].read_only);
        assert_eq!(staged_tab.focused_pane, 0);
        assert_eq!(staged_tab.panes[0].label, "INDEX:staged.txt (Worktree)");

        // 4. Empty (0-byte) newly added file matching worktree binds as editable.
        let mut empty_tab = FileDiffTab::new(
            &ctx,
            204,
            "empty.txt".into(),
            vec![
                PaneSpec {
                    label: "HEAD~1:empty.txt".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::Empty {
                        notice: Some("File does not exist in HEAD~1.".into()),
                        read_only: true,
                    },
                    reload_source: None,
                },
                make_blob_spec("HEAD:empty.txt", "HEAD:empty.txt", "empty.txt", true),
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut empty_tab);
        assert!(!empty_tab.panes[1].read_only);
        assert_eq!(empty_tab.panes[1].label, "HEAD:empty.txt (Worktree)");

        // 5. Diverged file stays read-only, then upgrades to editable on reload once worktree matches.
        let mut diverged_tab = FileDiffTab::new(
            &ctx,
            205,
            "diverged.txt".into(),
            vec![
                make_blob_spec("HEAD~1:diverged.txt", "HEAD~1:diverged.txt", "diverged.txt", false),
                make_blob_spec("HEAD:diverged.txt", "HEAD:diverged.txt", "diverged.txt", true),
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut diverged_tab);
        assert!(diverged_tab.panes[1].read_only);
        assert!(diverged_tab.panes[1].save_path.is_none());
        assert_eq!(diverged_tab.panes[1].label, "HEAD:diverged.txt");
        assert_eq!(diverged_tab.focused_pane, 1);

        // Move focus to the read-only left pane before reloading so worktree binding
        // is verified to shift focus back to the newly editable right pane.
        diverged_tab.focused_pane = 0;
        std::fs::write(root.join("diverged.txt"), "committed\n").unwrap();
        diverged_tab.reload_files(&ctx);
        wait_for_tab_load(&mut diverged_tab);
        assert!(!diverged_tab.panes[1].read_only);
        assert_eq!(diverged_tab.panes[1].label, "HEAD:diverged.txt (Worktree)");
        assert_eq!(diverged_tab.focused_pane, 1);

        // 6. Binary and invalid UTF-8 files matching worktree remain read-only and unbound.
        for (id, name) in [(206, "bin.dat"), (207, "latin1.txt")] {
            let mut ro_tab = FileDiffTab::new(
                &ctx,
                id,
                name.into(),
                vec![
                    make_blob_spec(&format!("HEAD~1:{name}"), &format!("HEAD~1:{name}"), name, false),
                    make_blob_spec(&format!("HEAD:{name}"), &format!("HEAD:{name}"), name, true),
                ],
                &FileDiffSettings::default(),
                false,
                Vec::new(),
                &[],
                ThemeId::Dark,
            );
            wait_for_tab_load(&mut ro_tab);
            assert!(ro_tab.panes[1].read_only, "{name} should stay read-only");
            assert!(ro_tab.panes[1].save_path.is_none(), "{name} should stay unbound");
            assert_eq!(ro_tab.panes[1].label, format!("HEAD:{name}"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn match_worktree_file_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&target, "same bytes\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(match_worktree_file(&target, b"same bytes\n").is_some());
        assert!(match_worktree_file(&link, b"same bytes\n").is_none());
    }

    #[test]
    fn pane_syntax_selection_syncs_all_panes_and_respects_live_filetype_mappings() {
        let ctx = egui::Context::default();
        let specs = vec![
            PaneSpec {
                label: "left.rs".into(),
                path: Some(PathBuf::from("left.rs")),
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: false,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "right.bp".into(),
                path: Some(PathBuf::from("right.bp")),
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: false,
                },
                reload_source: None,
            },
        ];
        let mut tab = FileDiffTab::new(
            &ctx,
            301,
            "left.rs | right.bp".into(),
            specs,
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        let empty_mappings = CompiledFiletypeMappings::default();
        tab.panes[0].set_buffer(TextBuffer::from_str_content("fn main() {}\n"), None, &empty_mappings);
        tab.panes[1].set_buffer(TextBuffer::from_str_content("cc_binary { name: \"a\" }\n"), None, &empty_mappings);

        assert_eq!(tab.panes[0].syntax.syntax_name(), "Rust");
        assert_eq!(tab.panes[1].syntax.syntax_name(), PLAIN_TEXT_SYNTAX_NAME);

        // Live custom filetype mapping updates panes in Auto mode immediately.
        tab.set_filetype_mappings(&[FiletypeMappingRule {
            active: true,
            pattern: "*.bp".into(),
            syntax: "JSON".into(),
        }]);
        assert_eq!(tab.panes[0].syntax.syntax_name(), "Rust");
        assert_eq!(tab.panes[1].syntax.syntax_name(), "JSON");

        // Selecting a syntax syncs both panes together.
        let py_idx = selectable_syntaxes()
            .iter()
            .find(|s| s.name == "Python")
            .expect("Python syntax should exist")
            .index;
        tab.set_syntax_selection(SyntaxSelection::Syntax(py_idx));
        assert_eq!(tab.panes[0].syntax.syntax_name(), "Python");
        assert_eq!(tab.panes[1].syntax.syntax_name(), "Python");

        // Live mapping changes do not override an active manual selection.
        tab.set_filetype_mappings(&[FiletypeMappingRule {
            active: true,
            pattern: "*.bp".into(),
            syntax: "YAML".into(),
        }]);
        assert_eq!(tab.panes[0].syntax.syntax_name(), "Python");
        assert_eq!(tab.panes[1].syntax.syntax_name(), "Python");
        assert_eq!(tab.panes[1].syntax.detected_syntax_name(), "YAML");

        // Switching to Plain Text syncs all panes to Plain Text.
        tab.set_syntax_selection(SyntaxSelection::PlainText);
        assert_eq!(tab.panes[0].syntax.syntax_name(), PLAIN_TEXT_SYNTAX_NAME);
        assert_eq!(tab.panes[1].syntax.syntax_name(), PLAIN_TEXT_SYNTAX_NAME);

        // Switching back to Auto restores each pane's own detected syntax (with updated mappings).
        tab.set_syntax_selection(SyntaxSelection::Auto);
        assert_eq!(tab.panes[0].syntax.syntax_name(), "Rust");
        assert_eq!(tab.panes[1].syntax.syntax_name(), "YAML");

        // Rendering the diff view with pane headers (including with syntax_highlight = false) succeeds cleanly.
        let mut prefs = FileDiffSettings::default();
        let mut appearance = TestAppearance {
            syntax_highlight: false,
            ..TestAppearance::default()
        };
        let palette = Palette::dark();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(960.0, 600.0))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let syntax_highlight = appearance.syntax_highlight;
                let mut diff_appearance = appearance.borrow();
                tab.show(
                    ui,
                    &mut prefs,
                    &mut diff_appearance,
                    &palette,
                    0,
                    EditorViewOptions {
                        syntax_highlight,
                        ..EditorViewOptions::default()
                    },
                    &ext,
                    true,
                );
            });
        });

        // Save As rebinds path and updates detected syntax using active custom mappings.
        let dir = tempfile::tempdir().unwrap();
        let saved_path = dir.path().join("renamed.bp");
        tab.apply_save_as(0, saved_path.clone());
        assert_eq!(tab.panes[0].syntax.syntax_name(), "YAML");
        // Under manual override, Save As updates detected_syntax_name without losing override.
        tab.set_syntax_selection(SyntaxSelection::Syntax(py_idx));
        let saved_rs = dir.path().join("renamed.rs");
        tab.apply_save_as(0, saved_rs);
        assert_eq!(tab.panes[0].syntax.syntax_name(), "Python");
        assert_eq!(tab.panes[0].syntax.detected_syntax_name(), "Rust");
    }

    #[test]
    fn open_popup_blocks_editor_keyboard_and_escape_shortcut_and_header_scales_with_ui_font() {
        let ctx = egui::Context::default();
        let mut tab = make_two_way_tab(&ctx, "hello\n", "world\n");
        tab.find_open = true;
        tab.focused_pane = 0;

        let mut prefs = FileDiffSettings::default();
        let mut appearance = TestAppearance::default();
        let palette = Palette::dark();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let run_frame = |ctx: &egui::Context,
                         tab: &mut FileDiffTab,
                         prefs: &mut FileDiffSettings,
                         appearance: &mut TestAppearance,
                         raw: egui::RawInput| {
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let syntax_highlight = appearance.syntax_highlight;
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions {
                            syntax_highlight,
                            ..EditorViewOptions::default()
                        },
                        &ext,
                        true,
                    );
                });
            });
        };

        // Initial frames establish focus on pane 0.
        run_frame(&ctx, &mut tab, &mut prefs, &mut appearance, egui::RawInput::default());
        run_frame(&ctx, &mut tab, &mut prefs, &mut appearance, egui::RawInput::default());

        // Simulate an open dropdown popup (e.g. syntax ComboBox): typing and Escape must not
        // edit the focused buffer or close the find bar.
        let fake_popup_id = Id::new("test_syntax_popup");
        ctx.memory_mut(|m| m.open_popup(fake_popup_id));
        let blocked_input = egui::RawInput {
            events: vec![
                egui::Event::Text("X".into()),
                egui::Event::Key {
                    key: Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        run_frame(&ctx, &mut tab, &mut prefs, &mut appearance, blocked_input);
        assert_eq!(tab.panes[0].buf.rope().to_string(), "hello\n");
        assert!(tab.find_open, "Escape while a popup was open must not close the find bar");
        ctx.memory_mut(|m| m.close_popup());

        // Verify pane header height scales cleanly with large UI font sizes and clips narrow widths.
        let large_ctx = egui::Context::default();
        crate::fonts::apply_ui_font_size(&large_ctx, 28.0);
        let mut editor_rect = Rect::NOTHING;
        let narrow_area = Rect::from_min_size(Pos2::ZERO, vec2(280.0, 200.0));
        let _ = large_ctx.run(
            egui::RawInput {
                screen_rect: Some(narrow_area),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let out = show_pane_header(
                        ui,
                        Id::new("hdr_test"),
                        0,
                        &tab.panes[0],
                        &tab.lfs_states[0],
                        false,
                        false,
                        true,
                        true,
                        narrow_area,
                        &palette,
                    );
                    editor_rect = out.editor_rect;
                });
            },
        );
        assert!(
            editor_rect.top() > 28.0,
            "expected pane header height to scale beyond 24px at 28pt UI font, got {}",
            editor_rect.top()
        );
    }

    #[test]
    fn git_blob_pane_uses_syntax_hint_for_live_mappings_and_preserves_manual_selection_on_reload() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("Android.bp");
        std::fs::write(&file_path, "cc_binary { name: \"demo\" }\n").unwrap();

        let specs = vec![
            PaneSpec {
                label: "HEAD:Android.bp".into(),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: true,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "Android.bp".into(),
                path: Some(file_path.clone()),
                save_path: Some(file_path.clone()),
                source: PaneSource::File(file_path.clone()),
                reload_source: None,
            },
        ];
        let mut tab = FileDiffTab::new(
            &ctx,
            302,
            "Android.bp".into(),
            specs,
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        for _ in 0..80 {
            tab.poll_background();
            if !tab.is_loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!tab.is_loading());
        // Simulate a GitBlob pane with path == None and syntax_hint == Some("Android.bp").
        let empty = CompiledFiletypeMappings::default();
        tab.panes[0].set_buffer(
            TextBuffer::from_str_content("cc_binary { name: \"old\" }\n"),
            Some(&file_path),
            &empty,
        );
        assert_eq!(tab.panes[0].path, None);
        assert_eq!(tab.panes[0].syntax.syntax_name(), PLAIN_TEXT_SYNTAX_NAME);

        // Live custom filetype mapping resolves the GitBlob pane via its preserved syntax_hint.
        tab.set_filetype_mappings(&[FiletypeMappingRule {
            active: true,
            pattern: "*.bp".into(),
            syntax: "JSON".into(),
        }]);
        assert_eq!(tab.panes[0].syntax.syntax_name(), "JSON");
        assert_eq!(tab.panes[1].syntax.syntax_name(), "JSON");

        // Manual syntax override survives async file reload.
        let rust_idx = selectable_syntaxes()
            .iter()
            .find(|s| s.name == "Rust")
            .expect("Rust syntax should exist")
            .index;
        tab.set_syntax_selection(SyntaxSelection::Syntax(rust_idx));
        tab.reload_files(&ctx);
        for _ in 0..80 {
            tab.poll_background();
            if !tab.is_loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!tab.is_loading());
        assert_eq!(tab.panes[1].syntax.syntax_name(), "Rust");
        assert_eq!(tab.panes[1].syntax.detected_syntax_name(), "JSON");
    }

    #[test]
    fn default_focused_pane_prefers_right_pane_in_two_way_and_middle_in_three_way() {
        let ctx = egui::Context::default();
        let make_tab = |id: u64, read_only_flags: &[bool]| {
            let specs = read_only_flags
                .iter()
                .enumerate()
                .map(|(i, &read_only)| PaneSpec {
                    label: format!("P{i}"),
                    path: None,
                    save_path: None,
                    source: PaneSource::Empty {
                        notice: None,
                        read_only,
                    },
                    reload_source: None,
                })
                .collect();
            FileDiffTab::new(
                &ctx,
                id,
                "focus test".into(),
                specs,
                &FileDiffSettings::default(),
                false,
                Vec::new(),
                &[],
                ThemeId::Dark,
            )
        };

        // 2-way: both editable -> right pane (1).
        let mut both_editable = make_tab(401, &[false, false]);
        assert_eq!(both_editable.focused_pane, 1);

        // Rendering the first frames grants keyboard focus to the right pane.
        let mut prefs = FileDiffSettings::default();
        let mut appearance = TestAppearance::default();
        let palette = Palette::dark();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut run_frame = |raw: egui::RawInput, tab: &mut FileDiffTab| {
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            });
        };
        run_frame(egui::RawInput::default(), &mut both_editable);
        run_frame(egui::RawInput::default(), &mut both_editable);
        run_frame(
            egui::RawInput {
                events: vec![egui::Event::Text("x".into())],
                ..Default::default()
            },
            &mut both_editable,
        );
        assert_eq!(both_editable.focused_pane, 1);
        assert_eq!(both_editable.panes[0].buf.rope().to_string(), "");
        assert_eq!(both_editable.panes[1].buf.rope().to_string(), "x");

        // 2-way: left read-only, right editable -> right pane (1).
        assert_eq!(make_tab(402, &[true, false]).focused_pane, 1);

        // 2-way: both read-only -> right pane (1).
        assert_eq!(make_tab(403, &[true, true]).focused_pane, 1);

        // 2-way: left editable, right read-only -> only editable pane (0).
        assert_eq!(make_tab(404, &[false, true]).focused_pane, 0);

        // 3-way: middle (merged) pane (1) regardless of side editability.
        assert_eq!(make_tab(405, &[false, false, false]).focused_pane, 1);
        assert_eq!(make_tab(406, &[true, false, true]).focused_pane, 1);
    }

    #[test]
    fn editor_context_menu_integrates_undo_redo_paths_and_escape_gating() {
        let ctx = egui::Context::default();
        let mut tab = make_two_way_tab(&ctx, "left text\n", "right text\n");
        tab.panes[1].path = Some(PathBuf::from("/tmp/example/right.rs"));
        tab.panes[1].anchor = Some(crate::text_buf::Pos { line: 0, col: 0 });
        tab.panes[1].cursor = crate::text_buf::Pos { line: 0, col: 5 };
        tab.find_open = true;

        let mut prefs = FileDiffSettings::default();
        let mut appearance = TestAppearance::default();
        let palette = Palette::dark();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(960.0, 600.0));
        let mut run_frame = |tab: &mut FileDiffTab, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut diff_appearance = appearance.borrow();
                        tab.show(
                            ui,
                            &mut prefs,
                            &mut diff_appearance,
                            &palette,
                            0,
                            EditorViewOptions::default(),
                            &ext,
                            true,
                        );
                    });
                },
            )
        };
        let click_events = |pos: Pos2, button: egui::PointerButton| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ]
        };
        let find_label = |shapes: &[egui::epaint::ClippedShape], label: &str| -> Option<Pos2> {
            fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<Pos2> {
                match shape {
                    egui::epaint::Shape::Text(ts) if ts.galley.text() == label => {
                        Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
                    }
                    egui::epaint::Shape::Vec(list) => list.iter().find_map(|s| visit(s, label)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|cs| visit(&cs.shape, label))
        };

        let _ = run_frame(&mut tab, Vec::new());
        let right_pane_pos = Pos2::new(720.0, 220.0);

        // Right-click opens editor context menu; Escape closes it without closing the Find bar.
        let _ = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
        assert!(tab.editor_context_menu_open);
        let full = run_frame(&mut tab, Vec::new());
        assert!(find_label(&full.shapes, "Cut").is_some());
        let _ = run_frame(
            &mut tab,
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        assert!(!tab.editor_context_menu_open);
        assert!(tab.find_open, "Escape dismissing editor context menu must not close Find bar");

        // Context menu Cut records into FileDiffTab undo_history, and Undo/Redo reverse & reapply it.
        let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
        let cut_pos = find_label(&full.shapes, "Cut").unwrap();
        let _ = run_frame(&mut tab, click_events(cut_pos, egui::PointerButton::Primary));
        assert_eq!(tab.panes[1].buf.rope().to_string(), " text\n");
        assert!(tab.can_undo());

        let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
        let undo_pos = find_label(&full.shapes, "Undo").unwrap();
        let _ = run_frame(&mut tab, click_events(undo_pos, egui::PointerButton::Primary));
        assert_eq!(tab.panes[1].buf.rope().to_string(), "right text\n");
        assert!(tab.can_redo());

        let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
        let redo_pos = find_label(&full.shapes, "Redo").unwrap();
        let _ = run_frame(&mut tab, click_events(redo_pos, egui::PointerButton::Primary));
        assert_eq!(tab.panes[1].buf.rope().to_string(), " text\n");

        // Copy File Name and Copy File Full Path copy to clipboard and report status message.
        let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
        let name_pos = find_label(&full.shapes, "Copy File Name").unwrap();
        let out_name = run_frame(&mut tab, click_events(name_pos, egui::PointerButton::Primary));
        assert!(out_name
            .platform_output
            .commands
            .iter()
            .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "right.rs")));
        assert_eq!(tab.status_message.as_deref(), Some("Copied file name: right.rs"));

        let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
        let path_pos = find_label(&full.shapes, "Copy File Full Path").unwrap();
        let out_path = run_frame(&mut tab, click_events(path_pos, egui::PointerButton::Primary));
        assert!(out_path
            .platform_output
            .commands
            .iter()
            .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "/tmp/example/right.rs")));
        assert_eq!(
            tab.status_message.as_deref(),
            Some("Copied full path: /tmp/example/right.rs")
        );
    }

    #[cfg(unix)]
    #[test]
    fn loader_reports_permission_error_instead_of_treating_inaccessible_file_as_missing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        let secret = locked.join("secret.txt");
        fs::write(&secret, "top secret\n").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        // Skip when running as root (CAP_DAC_OVERRIDE bypasses 0o000).
        let can_bypass = fs::metadata(&secret).is_ok();
        if can_bypass {
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));
            return;
        }

        let ctx = egui::Context::default();
        let (rx, _cancel) = spawn_file_loader(
            ctx,
            vec![LoadJob {
                index: 0,
                source: PaneSource::File(secret.clone()),
                lfs_mode: LfsLoadMode::DetectOnly,
            }],
        );
        let loaded = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));

        assert_eq!(loaded.len(), 1);
        assert!(
            loaded[0].outcome.is_err(),
            "inaccessible file must surface an error rather than opening as a new editable file"
        );
    }

    #[test]
    fn link_chunk_visual_uses_insert_green_for_both_one_sided_directions() {
        let make = |kind: ChunkKind, conflict: bool, moved: Option<crate::diff_engine::ChunkMoveInfo>| DiffChunk {
            left: 0..usize::from(kind != ChunkKind::Insert),
            right: 0..usize::from(kind != ChunkKind::Delete),
            kind,
            conflict,
            moved,
        };
        assert_eq!(link_chunk_visual(&make(ChunkKind::Insert, false, None)), ChunkVisual::Insert);
        assert_eq!(link_chunk_visual(&make(ChunkKind::Delete, false, None)), ChunkVisual::Insert);
        assert_eq!(link_chunk_visual(&make(ChunkKind::Replace, false, None)), ChunkVisual::Replace);
        assert_eq!(link_chunk_visual(&make(ChunkKind::Insert, true, None)), ChunkVisual::Conflict);
        assert_eq!(link_chunk_visual(&make(ChunkKind::Replace, true, None)), ChunkVisual::Conflict);

        let move_info = Some(crate::diff_engine::ChunkMoveInfo {
            partner_chunk: 1,
            move_id: 0,
            edited: false,
        });
        assert_eq!(link_chunk_visual(&make(ChunkKind::Delete, false, move_info)), ChunkVisual::Moved);
        assert_eq!(link_chunk_visual(&make(ChunkKind::Insert, false, move_info)), ChunkVisual::Moved);
        assert_eq!(link_chunk_visual(&make(ChunkKind::Delete, true, move_info)), ChunkVisual::Conflict);
        assert_eq!(chunk_visual(&make(ChunkKind::Delete, false, move_info), true), ChunkVisual::Moved);
        assert_eq!(chunk_visual(&make(ChunkKind::Delete, true, move_info), true), ChunkVisual::Conflict);
    }

    #[test]
    fn fuzzy_moved_chunks_populate_inline_diff_and_decorate_both_sides() {
        let ctx = egui::Context::default();
        let prefs = FileDiffSettings {
            move_detection: MoveDetectionMode::Fuzzy,
            show_inline: true,
            ..FileDiffSettings::default()
        };
        let mut tab = FileDiffTab::new(
            &ctx,
            9901,
            "move-inline-test".into(),
            vec![
                PaneSpec {
                    label: "Left".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::Empty {
                        notice: None,
                        read_only: false,
                    },
                    reload_source: None,
                },
                PaneSpec {
                    label: "Right".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::Empty {
                        notice: None,
                        read_only: false,
                    },
                    reload_source: None,
                },
            ],
            &prefs,
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        tab.panes[0].set_buffer(
            TextBuffer::from_str_content(
                "fn process_items(items: &[Item]) -> usize {\n\
                 \x20   let mut count = 0;\n\
                 \x20   for item in items {\n\
                 \x20       if item.is_ready() {\n\
                 \x20           count += 1;\n\
                 \x20       }\n\
                 \x20   }\n\
                 \x20   count\n\
                 }\n\
                 fn stay_in_place() {\n\
                 \x20   anchor();\n\
                 }\n\
                 const ANCHOR_END: usize = 1;\n",
            ),
            None,
            &tab.filetype_mappings,
        );
        tab.panes[1].set_buffer(
            TextBuffer::from_str_content(
                "fn stay_in_place() {\n\
                 \x20   anchor();\n\
                 }\n\
                 const ANCHOR_END: usize = 1;\n\
                 fn process_ready_items(items: &[Item]) -> usize {\n\
                 \x20   let mut total = 0;\n\
                 \x20   for item in items {\n\
                 \x20       if item.is_ready() {\n\
                 \x20           total += 1;\n\
                 \x20       }\n\
                 \x20   }\n\
                 \x20   total\n\
                 }\n",
            ),
            None,
            &tab.filetype_mappings,
        );
        sync_diff_for_test(&mut tab);
        assert_eq!(tab.view.moved_pair_count(), 1);
        tab.ensure_inline_for_visible(&[0..14, 0..14]);
        let palette = Palette::for_theme(ThemeId::Dark);
        // Line 0 on left (`process_items`) and line 4 on right (`process_ready_items`)
        // should both have Moved backgrounds and non-empty inline diff spans.
        let left_deco = tab.view.decorate_row(0, 0, false, &palette);
        let right_deco = tab.view.decorate_row(1, 4, false, &palette);
        assert!(left_deco.bg.is_some());
        assert!(right_deco.bg.is_some());
        assert!(!left_deco.inline_spans.is_empty());
        assert!(!right_deco.inline_spans.is_empty());

        // Empty anchors of non-conflicted moved chunks should not emit stray top_marker bars.
        let src_chunk_idx = tab.view.pairs[0]
            .iter()
            .position(|c| c.kind == ChunkKind::Delete && c.moved.is_some())
            .unwrap();
        let move_info = tab.view.pairs[0][src_chunk_idx].moved.unwrap();
        let right_anchor_row = tab.view.pairs[0][src_chunk_idx].right.start;
        let left_anchor_row = tab.view.pairs[0][move_info.partner_chunk].left.start;
        assert_eq!(tab.view.decorate_row(1, right_anchor_row, false, &palette).top_marker, None);
        assert_eq!(tab.view.decorate_row(0, left_anchor_row, false, &palette).top_marker, None);

        // Jumping to the partner chunk activates the same move_id and moves both cursors.
        assert_eq!(
            move_jump_icon(src_chunk_idx, move_info.partner_chunk),
            MiniButtonIcon::ArrowDown
        );
        assert_eq!(
            move_jump_icon(move_info.partner_chunk, src_chunk_idx),
            MiniButtonIcon::ArrowUp
        );

        let partner_nav = tab.view.nav_index_of(0, move_info.partner_chunk).unwrap();
        tab.jump_to_nav(partner_nav);
        assert_eq!(tab.view.active_nav, Some(partner_nav));
        assert_eq!(tab.view.active_move(), Some((0, move_info.move_id)));
        assert_eq!(tab.panes[1].cursor.line, tab.view.pairs[0][move_info.partner_chunk].right.start);

        // Off-screen move clamping stays monotonic and bounded as endpoints scroll past edges.
        let view_rect = Rect::from_min_max(Pos2::new(0.0, 100.0), Pos2::new(46.0, 500.0));
        let mut prev_c0 = f32::NEG_INFINITY;
        let mut prev_c1 = f32::NEG_INFINITY;
        for step in -20..=40 {
            let y0 = step as f32 * 30.0;
            let (c0, c1) = clamp_offscreen_move_span((y0, y0 + 24.0), view_rect);
            assert!(c0 >= prev_c0 && c1 >= prev_c1 && c1 > c0);
            prev_c0 = c0;
            prev_c1 = c1;
        }
    }

    fn write_lfs_cache_object(repo_root: &Path, oid: &str, bytes: &[u8]) {
        let obj = repo_root
            .join(".git")
            .join("lfs")
            .join("objects")
            .join(&oid[0..2])
            .join(&oid[2..4])
            .join(oid);
        fs::create_dir_all(obj.parent().unwrap()).unwrap();
        fs::write(&obj, bytes).unwrap();
    }

    fn lfs_pointer_text(oid: &str, size: usize) -> String {
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n")
    }

    #[test]
    fn lfs_git_blob_and_worktree_pointers_toggle_independently_and_handle_missing_binary_and_save()
    {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git_test(root, &["init", "-q"]);
        run_git_test(root, &["config", "user.name", "Test"]);
        run_git_test(root, &["config", "user.email", "test@example.com"]);

        let oid_old = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let oid_new = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let oid_missing = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let oid_bin = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

        let content_old = "{\n  \"version\": 1\n}\n";
        let content_new = "{\n  \"version\": 2\n}\n";
        let content_missing = "downloaded later\n";
        let content_bin: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

        let ptr_old = lfs_pointer_text(oid_old, content_old.len());
        let ptr_new = lfs_pointer_text(oid_new, content_new.len());
        let ptr_missing = lfs_pointer_text(oid_missing, content_missing.len());
        let ptr_bin = lfs_pointer_text(oid_bin, content_bin.len());

        fs::write(root.join("data.json"), &ptr_old).unwrap();
        fs::write(root.join("missing.txt"), &ptr_missing).unwrap();
        fs::write(root.join("image.png"), &ptr_bin).unwrap();
        run_git_test(root, &["add", "."]);
        run_git_test(root, &["commit", "-q", "-m", "init lfs pointers"]);

        // Working tree `data.json` has a different unsmudged LFS pointer.
        fs::write(root.join("data.json"), &ptr_new).unwrap();
        write_lfs_cache_object(root, oid_old, content_old.as_bytes());
        write_lfs_cache_object(root, oid_new, content_new.as_bytes());
        write_lfs_cache_object(root, oid_bin, content_bin);

        let ctx = egui::Context::default();
        let mut tab = FileDiffTab::new(
            &ctx,
            9910,
            "HEAD <> data.json".into(),
            vec![
                PaneSpec {
                    label: "HEAD:data.json".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::GitBlob {
                        repo_root: root.to_path_buf(),
                        spec: OsString::from("HEAD:data.json"),
                        syntax_hint: root.join("data.json"),
                        missing_notice: "Missing".into(),
                        worktree_match: None,
                    },
                    reload_source: None,
                },
                PaneSpec {
                    label: "data.json".into(),
                    path: Some(root.join("data.json")),
                    save_path: Some(root.join("data.json")),
                    source: PaneSource::File(root.join("data.json")),
                    reload_source: None,
                },
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut tab);

        // Both panes default to showing raw LFS pointers (non-persisted, unchecked).
        assert!(tab.lfs_states[0].info.is_some());
        assert!(tab.lfs_states[1].info.is_some());
        assert!(!tab.lfs_states[0].showing_content);
        assert!(!tab.lfs_states[1].showing_content);
        assert_eq!(tab.panes[0].buf.rope().to_string(), ptr_old);
        assert_eq!(tab.panes[1].buf.rope().to_string(), ptr_new);
        assert!(tab.panes[0].read_only);
        assert!(!tab.panes[1].read_only);

        // Toggling pane 0 ON resolves only pane 0 (independent per pane) and keeps JSON syntax.
        tab.toggle_pane_lfs_content(&ctx, 0, true);
        wait_for_tab_load(&mut tab);
        assert!(tab.lfs_states[0].showing_content);
        assert!(!tab.lfs_states[1].showing_content);
        assert_eq!(tab.panes[0].buf.rope().to_string(), content_old);
        assert_eq!(tab.panes[1].buf.rope().to_string(), ptr_new);
        assert!(tab.panes[0].read_only);
        assert!(!tab.panes[1].read_only);
        assert_eq!(tab.panes[0].syntax.syntax_name(), "JSON");

        // Toggling pane 1 ON resolves the worktree pointer read-only without mutating disk.
        tab.toggle_pane_lfs_content(&ctx, 1, true);
        wait_for_tab_load(&mut tab);
        assert!(tab.lfs_states[1].showing_content);
        assert_eq!(tab.panes[1].buf.rope().to_string(), content_new);
        assert!(tab.panes[1].read_only);
        assert_eq!(fs::read_to_string(root.join("data.json")).unwrap(), ptr_new);

        // Swapping panes carries `lfs_states` along with `panes` and `sources`.
        tab.toggle_pane_lfs_content(&ctx, 0, false);
        wait_for_tab_load(&mut tab);
        assert!(!tab.lfs_states[0].showing_content);
        assert!(tab.lfs_states[1].showing_content);
        tab.swap_left_and_right_panes();
        assert!(tab.lfs_states[0].showing_content);
        assert!(!tab.lfs_states[1].showing_content);
        assert_eq!(tab.panes[0].buf.rope().to_string(), content_new);
        assert_eq!(tab.panes[1].buf.rope().to_string(), ptr_old);

        // Unchecking the swapped worktree pane restores pointer content and editability.
        tab.toggle_pane_lfs_content(&ctx, 0, false);
        wait_for_tab_load(&mut tab);
        assert!(!tab.lfs_states[0].showing_content);
        assert!(!tab.panes[0].read_only);
        assert_eq!(tab.panes[0].buf.rope().to_string(), ptr_new);

        // Dirty edits block LFS toggle; saving non-pointer text clears `lfs_states[0].info`.
        let full_len = tab.panes[0].buf.rope().len_chars();
        tab.panes[0].buf.replace_chars(
            0..full_len,
            "{\"plain\": true}\n",
            crate::text_buf::Pos::default(),
            None,
            crate::text_buf::EditGroup::Discrete,
        );
        assert!(tab.panes[0].buf.is_dirty());
        tab.toggle_pane_lfs_content(&ctx, 0, true);
        assert!(!tab.is_loading());
        assert!(!tab.lfs_states[0].requested_content);

        tab.focused_pane = 0;
        tab.save_focused();
        assert!(!tab.panes[0].buf.is_dirty());
        assert!(
            tab.lfs_states[0].info.is_none(),
            "saving regular text over an unsmudged pointer must clear LFS state"
        );

        // Missing local cache object shows a notice alongside the pointer, and Ctrl+R picks it up
        // once fetched into the local cache.
        let mut missing_tab = FileDiffTab::new(
            &ctx,
            9911,
            "missing & binary".into(),
            vec![
                PaneSpec {
                    label: "HEAD:missing.txt".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::GitBlob {
                        repo_root: root.to_path_buf(),
                        spec: OsString::from("HEAD:missing.txt"),
                        syntax_hint: root.join("missing.txt"),
                        missing_notice: "Missing".into(),
                        worktree_match: None,
                    },
                    reload_source: None,
                },
                PaneSpec {
                    label: "HEAD:image.png".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::GitBlob {
                        repo_root: root.to_path_buf(),
                        spec: OsString::from("HEAD:image.png"),
                        syntax_hint: root.join("image.png"),
                        missing_notice: "Missing".into(),
                        worktree_match: None,
                    },
                    reload_source: None,
                },
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut missing_tab);

        // Missing local cache object opens the fetch confirmation dialog and leaves the
        // checkbox unchecked until the user confirms or cancels.
        missing_tab.toggle_pane_lfs_content(&ctx, 0, true);
        wait_for_tab_load(&mut missing_tab);
        assert!(missing_tab.lfs_states[0].info.is_some());
        assert!(!missing_tab.lfs_states[0].showing_content);
        assert!(!missing_tab.lfs_states[0].requested_content);
        assert!(matches!(
            missing_tab.pending_modal,
            Some(FileDiffModal::FetchLfs { pane_idx: 0, .. })
        ));
        assert_eq!(missing_tab.panes[0].buf.rope().to_string(), ptr_missing);
        assert_eq!(missing_tab.panes[0].notice, None);

        // Dismissing the fetch dialog with Escape leaves the pointer cleanly displayed.
        let palette = Palette::dark();
        let esc_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(esc_input, |ctx| {
            missing_tab.show_modal(ctx, &palette);
        });
        assert!(!missing_tab.has_modal_open());
        assert!(!missing_tab.lfs_states[0].showing_content);
        assert_eq!(missing_tab.panes[0].notice, None);

        // If a pane was already showing LFS content and its cache disappears before Ctrl+R,
        // reload falls back to a warning banner (without popping a surprise modal), and a
        // subsequent Ctrl+R once cached loads the actual content.
        missing_tab.lfs_states[0].showing_content = true;
        missing_tab.lfs_states[0].requested_content = true;
        missing_tab.reload_files(&ctx);
        wait_for_tab_load(&mut missing_tab);
        assert!(!missing_tab.has_modal_open());
        assert!(missing_tab.lfs_states[0].showing_content);
        assert!(!missing_tab.lfs_states[0].content_loaded);
        assert!(missing_tab.panes[0]
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("not in local cache") && n.contains("git lfs fetch")));

        write_lfs_cache_object(root, oid_missing, content_missing.as_bytes());
        missing_tab.reload_files(&ctx);
        wait_for_tab_load(&mut missing_tab);
        assert!(missing_tab.lfs_states[0].showing_content);
        assert!(missing_tab.lfs_states[0].content_loaded);
        assert_eq!(missing_tab.panes[0].buf.rope().to_string(), content_missing);
        assert_eq!(missing_tab.panes[0].notice, None);

        // Binary cached LFS object triggers binary notice while keeping checkbox toggleable back.
        missing_tab.toggle_pane_lfs_content(&ctx, 1, true);
        wait_for_tab_load(&mut missing_tab);
        assert!(missing_tab.lfs_states[1].info.is_some());
        assert!(missing_tab.lfs_states[1].showing_content);
        assert!(missing_tab.panes[1].buf.rope().to_string().is_empty());
        assert!(missing_tab.panes[1]
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("Binary file")));

        missing_tab.toggle_pane_lfs_content(&ctx, 1, false);
        wait_for_tab_load(&mut missing_tab);
        assert!(!missing_tab.lfs_states[1].showing_content);
        assert_eq!(missing_tab.panes[1].buf.rope().to_string(), ptr_bin);
        assert_eq!(missing_tab.panes[1].notice, None);

        // A pointer file outside any Git repo must not be marked as an LFS file.
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_file = outside_dir.path().join("pointer.txt");
        fs::write(&outside_file, &ptr_old).unwrap();
        let (rx, _cancel) = spawn_file_loader(
            ctx,
            vec![LoadJob {
                index: 0,
                source: PaneSource::File(outside_file),
                lfs_mode: LfsLoadMode::DetectOnly,
            }],
        );
        let loaded = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(loaded[0].lfs_info.is_none());
    }

    #[test]
    fn pane_header_lfs_checkbox_renders_only_for_lfs_panes_clicks_and_cancels_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git_test(root, &["init", "-q"]);
        run_git_test(root, &["config", "user.name", "Test"]);
        run_git_test(root, &["config", "user.email", "test@example.com"]);

        let oid = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let actual = "hello from local lfs cache\n";
        let ptr = lfs_pointer_text(oid, actual.len());
        fs::write(root.join("item.txt"), &ptr).unwrap();
        run_git_test(root, &["add", "item.txt"]);
        run_git_test(root, &["commit", "-q", "-m", "init"]);
        fs::write(root.join("item.txt"), "smudged worktree content\n").unwrap();
        write_lfs_cache_object(root, oid, actual.as_bytes());

        let ctx = egui::Context::default();
        let mut prefs = FileDiffSettings::default();
        let mut appearance = TestAppearance::default();

        let mut tab = FileDiffTab::new(
            &ctx,
            9912,
            "HEAD <> item.txt".into(),
            vec![
                PaneSpec {
                    label: "HEAD:item.txt".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::GitBlob {
                        repo_root: root.to_path_buf(),
                        spec: OsString::from("HEAD:item.txt"),
                        syntax_hint: root.join("item.txt"),
                        missing_notice: "Missing".into(),
                        worktree_match: None,
                    },
                    reload_source: None,
                },
                PaneSpec {
                    label: "item.txt".into(),
                    path: Some(root.join("item.txt")),
                    save_path: Some(root.join("item.txt")),
                    source: PaneSource::File(root.join("item.txt")),
                    reload_source: None,
                },
            ],
            &prefs,
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut tab);
        assert!(tab.lfs_states[0].info.is_some());
        assert!(tab.lfs_states[1].info.is_none());

        // Verify non-LFS pane 1 renders no "LFS content" checkbox, while LFS pane 0 does and
        // responds to clicks.
        let find_label = |shapes: &[egui::epaint::ClippedShape], label: &str| -> Option<Pos2> {
            fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<Pos2> {
                match shape {
                    egui::epaint::Shape::Text(ts) if ts.galley.text() == label => {
                        Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
                    }
                    egui::epaint::Shape::Vec(list) => list.iter().find_map(|s| visit(s, label)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|cs| visit(&cs.shape, label))
        };
        let click_events = |pos: Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ]
        };

        let palette = Palette::dark();
        let area = Rect::from_min_size(Pos2::ZERO, vec2(600.0, 200.0));
        let full_non_lfs = ctx.run(
            egui::RawInput {
                screen_rect: Some(area),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = show_pane_header(
                        ui,
                        tab.id,
                        1,
                        &tab.panes[1],
                        &tab.lfs_states[1],
                        false,
                        false,
                        false,
                        true,
                        area,
                        &palette,
                    );
                });
            },
        );
        assert!(
            find_label(&full_non_lfs.shapes, "LFS content").is_none(),
            "non-LFS pane header must not render 'LFS content' checkbox"
        );

        let full = ctx.run(
            egui::RawInput {
                screen_rect: Some(area),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = show_pane_header(
                        ui,
                        tab.id,
                        0,
                        &tab.panes[0],
                        &tab.lfs_states[0],
                        false,
                        false,
                        true,
                        true,
                        area,
                        &palette,
                    );
                });
            },
        );
        let click_pos = find_label(&full.shapes, "LFS content")
            .expect("LFS pane header must render 'LFS content' checkbox");

        // Clicking the checkbox in pane 0's header returns `toggled_lfs == Some(true)`.
        let mut toggled = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(area),
                events: click_events(click_pos),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let out = show_pane_header(
                        ui,
                        tab.id,
                        0,
                        &tab.panes[0],
                        &tab.lfs_states[0],
                        false,
                        false,
                        true,
                        true,
                        area,
                        &palette,
                    );
                    toggled = out.toggled_lfs;
                });
            },
        );
        assert_eq!(toggled, Some(true));

        // Cancelling an in-flight LFS load reverts `requested_content` back to `showing_content`.
        let (_tx, rx) = mpsc::channel();
        tab.panes[0].loading = true;
        tab.lfs_states[0].requested_content = true;
        tab.loader_rx = Some(rx);
        tab.stop_current_action();
        assert!(!tab.panes[0].loading);
        assert!(!tab.lfs_states[0].requested_content);
        assert!(!tab.lfs_states[0].showing_content);

        // Running a full `FileDiffTab::show` frame and clicking the rendered checkbox toggles
        // LFS content end-to-end.
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let tab_rect = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 500.0));
        let tab_out = ctx.run(
            egui::RawInput {
                screen_rect: Some(tab_rect),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        );
        let live_click = find_label(&tab_out.shapes, "LFS content")
            .expect("FileDiffTab::show should render 'LFS content' checkbox on LFS pane");
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(tab_rect),
                events: click_events(live_click),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        );
        wait_for_tab_load(&mut tab);
        assert!(tab.lfs_states[0].showing_content);
        assert!(tab.lfs_states[0].content_loaded);
        assert_eq!(tab.panes[0].buf.rope().to_string(), actual);
        assert_eq!(tab.panes[1].buf.rope().to_string(), "smudged worktree content\n");

        // Narrow pane header switches the LFS checkbox label to compact "LFS".
        let narrow = Rect::from_min_size(Pos2::ZERO, vec2(320.0, 200.0));
        let narrow_out = ctx.run(
            egui::RawInput {
                screen_rect: Some(narrow),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = show_pane_header(
                        ui,
                        tab.id,
                        0,
                        &tab.panes[0],
                        &tab.lfs_states[0],
                        false,
                        false,
                        true,
                        true,
                        narrow,
                        &palette,
                    );
                });
            },
        );
        assert!(
            find_label(&narrow_out.shapes, "LFS").is_some(),
            "narrow pane header should use compact 'LFS' checkbox label"
        );
        assert!(
            find_label(&narrow_out.shapes, "LFS content").is_none(),
            "narrow pane header should not render wide 'LFS content' label"
        );
    }

    #[test]
    fn lfs_edge_cases_worktree_match_output_save_size_mismatch_invalid_utf8_and_overlapping_load() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git_test(root, &["init", "-q"]);
        run_git_test(root, &["config", "user.name", "Test"]);
        run_git_test(root, &["config", "user.email", "test@example.com"]);

        let oid_mismatch = "1010101010101010101010101010101010101010101010101010101010101010";
        let oid_bin_mismatch = "2020202020202020202020202020202020202020202020202020202020202020";
        let oid_bad_utf8 = "3030303030303030303030303030303030303030303030303030303030303030";
        let oid_wt = "4040404040404040404040404040404040404040404040404040404040404040";
        let oid_missing = "5050505050505050505050505050505050505050505050505050505050505050";

        // Rounded-equal mismatch: 1025 bytes on disk vs 1026 bytes declared in pointer (both "1.0 KiB").
        let mismatch_bytes = "a".repeat(1025);
        let ptr_mismatch = lfs_pointer_text(oid_mismatch, 1026);
        // Binary cached object with mismatched size preserves BOTH binary and size-mismatch notices.
        let bin_bytes: &[u8] = b"\x00\x01\x02\x03";
        let ptr_bin_mismatch = lfs_pointer_text(oid_bin_mismatch, 999);
        // Invalid UTF-8 cached object decodes lossily and stays read-only with a notice.
        let invalid_utf8_bytes: &[u8] = b"hello \xff world\n";
        let ptr_bad_utf8 = lfs_pointer_text(oid_bad_utf8, invalid_utf8_bytes.len());
        let wt_actual = "actual worktree lfs content\n";
        let ptr_wt = lfs_pointer_text(oid_wt, wt_actual.len());
        let ptr_missing = lfs_pointer_text(oid_missing, 42);

        fs::write(root.join("mismatch.txt"), &ptr_mismatch).unwrap();
        fs::write(root.join("bin_mismatch.dat"), &ptr_bin_mismatch).unwrap();
        fs::write(root.join("bad_utf8.txt"), &ptr_bad_utf8).unwrap();
        fs::write(root.join("wt_blob.txt"), &ptr_wt).unwrap();
        fs::write(root.join("missing.txt"), &ptr_missing).unwrap();
        run_git_test(root, &["add", "."]);
        run_git_test(root, &["commit", "-q", "-m", "lfs edge cases"]);

        write_lfs_cache_object(root, oid_mismatch, mismatch_bytes.as_bytes());
        write_lfs_cache_object(root, oid_bin_mismatch, bin_bytes);
        write_lfs_cache_object(root, oid_bad_utf8, invalid_utf8_bytes);
        write_lfs_cache_object(root, oid_wt, wt_actual.as_bytes());

        let ctx = egui::Context::default();

        // 1. Size-mismatch prints exact byte counts; binary+mismatch combines both notices;
        //    invalid UTF-8 decodes lossily; missing object sets `content_loaded == false`.
        let (rx, _cancel) = spawn_file_loader(
            ctx.clone(),
            vec![
                LoadJob {
                    index: 0,
                    source: PaneSource::File(root.join("mismatch.txt")),
                    lfs_mode: LfsLoadMode::ResolveCache,
                },
                LoadJob {
                    index: 1,
                    source: PaneSource::File(root.join("bin_mismatch.dat")),
                    lfs_mode: LfsLoadMode::ResolveCache,
                },
                LoadJob {
                    index: 2,
                    source: PaneSource::File(root.join("bad_utf8.txt")),
                    lfs_mode: LfsLoadMode::ResolveCache,
                },
                LoadJob {
                    index: 3,
                    source: PaneSource::File(root.join("missing.txt")),
                    lfs_mode: LfsLoadMode::ResolveCache,
                },
            ],
        );
        let mut loaded = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        loaded.sort_by_key(|item| item.index);

        let m0 = loaded[0].outcome.as_ref().unwrap();
        assert!(loaded[0].lfs_content_loaded);
        assert!(m0
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("1025 bytes") && n.contains("1026 bytes")));

        let m1 = loaded[1].outcome.as_ref().unwrap();
        assert!(loaded[1].lfs_content_loaded);
        assert!(m1
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("Binary file") && n.contains("4 B") && n.contains("999 B")));

        let m2 = loaded[2].outcome.as_ref().unwrap();
        assert!(loaded[2].lfs_content_loaded);
        assert!(m2.read_only);
        assert!(m2.buffer.rope().to_string().contains('\u{FFFD}'));
        assert!(m2
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("Invalid UTF-8")));

        let m3 = loaded[3].outcome.as_ref().unwrap();
        assert!(loaded[3].resolved_lfs);
        assert!(!loaded[3].lfs_content_loaded);
        assert_eq!(m3.buffer.rope().to_string(), ptr_missing);

        // 2. GitBlob with `worktree_match`: when right pane starts unbound (worktree is smudged),
        //    checking LFS content and later reloading after replacing the blob with non-LFS text
        //    must rebind to the matching working-tree file instead of staying read-only.
        fs::write(root.join("wt_blob.txt"), wt_actual).unwrap();
        let mut wt_tab = FileDiffTab::new(
            &ctx,
            9920,
            "wt_blob.txt".into(),
            vec![
                PaneSpec {
                    label: "HEAD:mismatch.txt".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::GitBlob {
                        repo_root: root.to_path_buf(),
                        spec: OsString::from("HEAD:mismatch.txt"),
                        syntax_hint: root.join("mismatch.txt"),
                        missing_notice: "Missing".into(),
                        worktree_match: None,
                    },
                    reload_source: None,
                },
                PaneSpec {
                    label: "INDEX:wt_blob.txt".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::GitBlob {
                        repo_root: root.to_path_buf(),
                        spec: OsString::from(":wt_blob.txt"),
                        syntax_hint: root.join("wt_blob.txt"),
                        missing_notice: "Missing".into(),
                        worktree_match: Some(root.join("wt_blob.txt")),
                    },
                    reload_source: None,
                },
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut wt_tab);
        assert!(wt_tab.panes[1].read_only, "pointer blob != smudged worktree");
        assert!(wt_tab.lfs_states[1].info.is_some());

        wt_tab.toggle_pane_lfs_content(&ctx, 1, true);
        wait_for_tab_load(&mut wt_tab);
        assert!(wt_tab.lfs_states[1].showing_content);
        assert!(wt_tab.lfs_states[1].content_loaded);
        assert_eq!(wt_tab.panes[1].buf.rope().to_string(), wt_actual);

        // Stage the plain non-LFS file so `:wt_blob.txt` now matches worktree and is no longer LFS.
        run_git_test(root, &["add", "wt_blob.txt"]);
        wt_tab.reload_files(&ctx);
        wait_for_tab_load(&mut wt_tab);
        assert!(wt_tab.lfs_states[1].info.is_none());
        assert!(!wt_tab.lfs_states[1].showing_content);
        assert!(!wt_tab.panes[1].read_only, "non-LFS blob matching worktree must bind editable");
        assert_eq!(wt_tab.panes[1].label, "INDEX:wt_blob.txt (Worktree)");

        // 3. Overlapping load: toggling pane 1 while pane 0 is already loading with `requested_content`
        //    preserves pane 0's LFS resolution job in the combined batch.
        let mut overlap_tab = FileDiffTab::new(
            &ctx,
            9921,
            "overlap".into(),
            vec![
                PaneSpec {
                    label: "HEAD:mismatch.txt".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::GitBlob {
                        repo_root: root.to_path_buf(),
                        spec: OsString::from("HEAD:mismatch.txt"),
                        syntax_hint: root.join("mismatch.txt"),
                        missing_notice: "Missing".into(),
                        worktree_match: None,
                    },
                    reload_source: None,
                },
                PaneSpec {
                    label: "HEAD:bad_utf8.txt".into(),
                    path: None,
                    save_path: None,
                    source: PaneSource::GitBlob {
                        repo_root: root.to_path_buf(),
                        spec: OsString::from("HEAD:bad_utf8.txt"),
                        syntax_hint: root.join("bad_utf8.txt"),
                        missing_notice: "Missing".into(),
                        worktree_match: None,
                    },
                    reload_source: None,
                },
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut overlap_tab);
        let (_hold_tx, hold_rx) = mpsc::channel();
        overlap_tab.panes[0].loading = true;
        overlap_tab.lfs_states[0].requested_content = true;
        overlap_tab.loader_rx = Some(hold_rx);
        overlap_tab.toggle_pane_lfs_content(&ctx, 1, true);
        wait_for_tab_load(&mut overlap_tab);
        assert!(overlap_tab.lfs_states[0].showing_content);
        assert!(overlap_tab.lfs_states[0].content_loaded);
        assert!(overlap_tab.lfs_states[1].showing_content);
        assert!(overlap_tab.lfs_states[1].content_loaded);

        // 4. Separate `--output` save target clears stale LFS state on save and keeps LFS disabled
        //    on conflict reload; Save As outside a Git repo clears LFS state as well.
        let output_target = root.join("merged_out.txt");
        let mut out_tab = FileDiffTab::new(
            &ctx,
            9922,
            "output-lfs".into(),
            vec![
                PaneSpec {
                    label: "mismatch.txt".into(),
                    path: Some(root.join("mismatch.txt")),
                    save_path: Some(output_target.clone()),
                    source: PaneSource::File(root.join("mismatch.txt")),
                    reload_source: None,
                },
                PaneSpec {
                    label: "bad_utf8.txt".into(),
                    path: Some(root.join("bad_utf8.txt")),
                    save_path: Some(root.join("bad_utf8.txt")),
                    source: PaneSource::File(root.join("bad_utf8.txt")),
                    reload_source: None,
                },
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut out_tab);
        assert!(out_tab.lfs_states[0].info.is_some());
        assert!(out_tab.lfs_states[1].info.is_some());

        // Editing pane 0 and saving to `--output` clears pane 0's stale LFS state.
        out_tab.panes[0].buf.replace_chars(
            0..7,
            "merged!",
            crate::text_buf::Pos::default(),
            None,
            crate::text_buf::EditGroup::Discrete,
        );
        out_tab.focused_pane = 0;
        out_tab.save_focused();
        assert!(!out_tab.panes[0].buf.is_dirty());
        assert!(
            out_tab.lfs_states[0].info.is_none(),
            "saving to a separate --output path must clear stale LFS state for the input source"
        );

        // Conflict reload of `--output` containing an LFS pointer keeps LFS disabled because
        // `sources[0]` still points to the input file rather than `output_target`.
        fs::write(&output_target, &ptr_wt).unwrap();
        out_tab.reload_conflict_panes(&ctx, &[0]);
        wait_for_tab_load(&mut out_tab);
        assert_eq!(out_tab.panes[0].buf.rope().to_string(), ptr_wt);
        assert!(out_tab.lfs_states[0].info.is_none());

        // Save As of an unsmudged pointer pane to a path outside any Git repo clears LFS state.
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_saved = outside_dir.path().join("exported_pointer.txt");
        out_tab.apply_save_as(1, outside_saved);
        assert!(
            out_tab.lfs_states[1].info.is_none(),
            "Save As outside a Git repo must clear LFS state"
        );
    }

    fn find_rendered_label(shapes: &[egui::epaint::ClippedShape], label: &str) -> Option<Pos2> {
        fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<Pos2> {
            match shape {
                egui::epaint::Shape::Text(ts) if ts.galley.text() == label => {
                    Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
                }
                egui::epaint::Shape::Vec(list) => list.iter().find_map(|s| visit(s, label)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| visit(&cs.shape, label))
    }

    fn primary_click_events(pos: Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ]
    }

    fn render_diff_modal(
        ctx: &egui::Context,
        tab: &mut FileDiffTab,
        palette: &Palette,
        rect: Rect,
    ) -> egui::FullOutput {
        let mut out = egui::FullOutput::default();
        // Run two frames so a newly opened `egui::Window` completes its sizing pass.
        for _ in 0..2 {
            out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ctx| {
                    tab.show_modal(ctx, palette);
                },
            );
        }
        out
    }

    fn make_git_head_vs_worktree_tab(
        ctx: &egui::Context,
        id_seed: u64,
        repo_root: &Path,
        rel_name: &str,
    ) -> FileDiffTab {
        let mut tab = FileDiffTab::new(
            ctx,
            id_seed,
            format!("HEAD <> {rel_name}"),
            vec![
                PaneSpec {
                    label: format!("HEAD:{rel_name}"),
                    path: None,
                    save_path: None,
                    source: PaneSource::GitBlob {
                        repo_root: repo_root.to_path_buf(),
                        spec: OsString::from(format!("HEAD:{rel_name}")),
                        syntax_hint: repo_root.join(rel_name),
                        missing_notice: "Missing".into(),
                        worktree_match: None,
                    },
                    reload_source: None,
                },
                PaneSpec {
                    label: rel_name.into(),
                    path: Some(repo_root.join(rel_name)),
                    save_path: Some(repo_root.join(rel_name)),
                    source: PaneSource::File(repo_root.join(rel_name)),
                    reload_source: None,
                },
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut tab);
        tab
    }

    #[test]
    fn lfs_fetch_modal_cancel_error_toctou_reload_and_cancel_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git_test(root, &["init", "-q"]);
        run_git_test(root, &["config", "user.name", "Test"]);
        run_git_test(root, &["config", "user.email", "test@example.com"]);

        let oid = "9999999999999999999999999999999999999999999999999999999999999999";
        let other_oid = "8888888888888888888888888888888888888888888888888888888888888888";
        let ptr = lfs_pointer_text(oid, 128);
        let other_ptr = lfs_pointer_text(other_oid, 9_999_999);
        fs::write(root.join("uncached.txt"), &ptr).unwrap();
        run_git_test(root, &["add", "uncached.txt"]);
        run_git_test(root, &["commit", "-q", "-m", "init"]);

        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let modal_rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0));
        let mut tab = make_git_head_vs_worktree_tab(&ctx, 9930, root, "uncached.txt");
        assert!(!tab.panes[1].read_only);

        // Checking LFS content on pane 1 opens FetchLfs without losing editability or jumping scroll.
        tab.pending_jump_first = false;
        tab.toggle_pane_lfs_content(&ctx, 1, true);
        wait_for_tab_load(&mut tab);
        assert!(!tab.pending_jump_first, "prompt-only load must not jump scroll position");
        assert!(matches!(
            tab.pending_modal,
            Some(FileDiffModal::FetchLfs { pane_idx: 1, .. })
        ));
        assert!(!tab.panes[1].read_only);

        // Render modal and click Cancel button.
        let modal_out = render_diff_modal(&ctx, &mut tab, &palette, modal_rect);
        assert!(find_rendered_label(&modal_out.shapes, "Fetch").is_some());
        let cancel_pos = find_rendered_label(&modal_out.shapes, "Cancel")
            .expect("FetchLfs modal should render Cancel button");
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(modal_rect),
                events: primary_click_events(cancel_pos),
                ..Default::default()
            },
            |ctx| {
                tab.show_modal(ctx, &palette);
            },
        );
        assert!(!tab.has_modal_open());
        assert!(!tab.is_loading());
        assert!(!tab.lfs_states[1].showing_content);
        assert!(!tab.panes[1].read_only);

        // TOCTOU guard: if the file changes to a different OID while the modal is open, clicking
        // Fetch refuses to download the unconfirmed object and alerts the user.
        tab.toggle_pane_lfs_content(&ctx, 1, true);
        wait_for_tab_load(&mut tab);
        assert!(tab.has_modal_open());
        fs::write(root.join("uncached.txt"), &other_ptr).unwrap();
        let modal_toctou = render_diff_modal(&ctx, &mut tab, &palette, modal_rect);
        let fetch_toctou_pos = find_rendered_label(&modal_toctou.shapes, "Fetch")
            .expect("FetchLfs modal should render Fetch button");
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(modal_rect),
                events: primary_click_events(fetch_toctou_pos),
                ..Default::default()
            },
            |ctx| {
                tab.show_modal(ctx, &palette);
            },
        );
        wait_for_tab_load(&mut tab);
        assert!(!tab.lfs_states[1].showing_content);
        assert!(tab.panes[1]
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("LFS pointer changed before fetch")));

        // Restore original pointer, re-open modal, and click Fetch on remote-less repo:
        // fails cleanly without double periods, reverts checkbox, and keeps worktree editable.
        fs::write(root.join("uncached.txt"), &ptr).unwrap();
        tab.reload_files(&ctx);
        wait_for_tab_load(&mut tab);
        tab.toggle_pane_lfs_content(&ctx, 1, true);
        wait_for_tab_load(&mut tab);
        let modal_out2 = render_diff_modal(&ctx, &mut tab, &palette, modal_rect);
        let fetch_pos = find_rendered_label(&modal_out2.shapes, "Fetch")
            .expect("FetchLfs modal should render Fetch button");
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(modal_rect),
                events: primary_click_events(fetch_pos),
                ..Default::default()
            },
            |ctx| {
                tab.show_modal(ctx, &palette);
            },
        );
        assert!(!tab.has_modal_open());
        assert!(tab.is_loading());
        assert!(tab.loader_fetching_lfs);
        // While a fetch is in flight, toggling LFS on another pane is ignored.
        tab.toggle_pane_lfs_content(&ctx, 0, true);
        assert!(!tab.lfs_states[0].requested_content);

        wait_for_tab_load(&mut tab);
        assert!(!tab.loader_fetching_lfs);
        assert!(!tab.lfs_states[1].showing_content);
        assert!(!tab.lfs_states[1].requested_content);
        assert!(!tab.panes[1].read_only);
        assert_eq!(tab.panes[1].buf.rope().to_string(), ptr);
        let fail_notice = tab.panes[1].notice.as_deref().unwrap_or("");
        assert!(fail_notice.contains("Failed to fetch LFS object"));
        assert!(!fail_notice.contains(".. Showing"), "avoid double periods: {fail_notice}");

        // Ctrl+R (`reload_files`) while an LFS fetch is in flight cancels the token, clears
        // `loader_fetching_lfs`, and resets `requested_content` immediately.
        let (_hold_tx0, hold_rx0) = mpsc::channel();
        let reload_cancel = Arc::new(LfsCancelToken::new());
        tab.panes[0].loading = true;
        tab.lfs_states[0].requested_content = true;
        tab.loader_rx = Some(hold_rx0);
        tab.loader_cancel = Some(Arc::clone(&reload_cancel));
        tab.loader_fetching_lfs = true;
        tab.reload_files(&ctx);
        assert!(reload_cancel.is_cancelled());
        assert!(!tab.loader_fetching_lfs);
        assert!(!tab.lfs_states[0].requested_content);
        wait_for_tab_load(&mut tab);

        // Clicking the toolbar "Cancel" button while fetching LFS cancels the fetch directly
        // even when the Find bar is open.
        let (_hold_tx_btn, hold_rx_btn) = mpsc::channel();
        let btn_cancel_flag = Arc::new(LfsCancelToken::new());
        tab.find_open = true;
        tab.panes[0].loading = true;
        tab.lfs_states[0].requested_content = true;
        tab.loader_rx = Some(hold_rx_btn);
        tab.loader_cancel = Some(Arc::clone(&btn_cancel_flag));
        tab.loader_fetching_lfs = true;
        let mut prefs = FileDiffSettings::default();
        let mut appearance = TestAppearance::default();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let tab_rect = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 500.0));
        let bar_out = ctx.run(
            egui::RawInput {
                screen_rect: Some(tab_rect),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        );
        let cancel_btn_pos = find_rendered_label(&bar_out.shapes, "Cancel")
            .expect("toolbar should show clickable Cancel button while fetching LFS");
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(tab_rect),
                events: primary_click_events(cancel_btn_pos),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        );
        assert!(btn_cancel_flag.is_cancelled());
        assert!(!tab.loader_fetching_lfs);
        assert!(tab.find_open, "toolbar Cancel button must cancel fetch without closing Find bar");
        assert_eq!(tab.status_message.as_deref(), Some("Cancelled Git LFS fetch."));
        tab.find_open = false;

        // Escape cancels an in-flight LFS fetch and signals `loader_cancel`.
        let (_hold_tx, hold_rx) = mpsc::channel();
        let cancel_flag = Arc::new(LfsCancelToken::new());
        tab.panes[0].loading = true;
        tab.lfs_states[0].requested_content = true;
        tab.loader_rx = Some(hold_rx);
        tab.loader_cancel = Some(Arc::clone(&cancel_flag));
        tab.loader_fetching_lfs = true;
        tab.stop_current_action();
        assert!(cancel_flag.is_cancelled());
        assert!(!tab.loader_fetching_lfs);
        assert!(!tab.lfs_states[0].requested_content);
        assert_eq!(tab.status_message.as_deref(), Some("Cancelled Git LFS fetch."));

        // Dropping the tab while a loader/fetch is active signals `loader_cancel`.
        let drop_cancel = Arc::new(LfsCancelToken::new());
        tab.loader_cancel = Some(Arc::clone(&drop_cancel));
        drop(tab);
        assert!(drop_cancel.is_cancelled());
    }

    #[test]
    fn lfs_fetch_modal_end_to_end_with_local_remote() {
        let has_git_lfs = std::process::Command::new("git")
            .args(["lfs", "version"])
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_git_lfs {
            return;
        }
        let work = tempfile::tempdir().unwrap();
        let remote = work.path().join("remote");
        let clone = work.path().join("clone");
        fs::create_dir_all(&remote).unwrap();
        run_git_test(&remote, &["init", "-q"]);
        run_git_test(&remote, &["config", "user.name", "Test"]);
        run_git_test(&remote, &["config", "user.email", "test@example.com"]);
        run_git_test(&remote, &["lfs", "install", "--local"]);
        run_git_test(&remote, &["lfs", "track", "*.json"]);
        let actual = "{\n  \"fetched\": true\n}\n";
        fs::write(remote.join("cfg.json"), actual).unwrap();
        run_git_test(&remote, &["add", ".gitattributes", "cfg.json"]);
        run_git_test(&remote, &["commit", "-q", "-m", "add lfs json"]);

        let clone_st = std::process::Command::new("git")
            .env("LC_ALL", "C")
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .args(["clone", "-q"])
            .arg(&remote)
            .arg(&clone)
            .status()
            .unwrap();
        assert!(clone_st.success());

        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let modal_rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0));
        let mut remote_tab = make_git_head_vs_worktree_tab(&ctx, 9931, &clone, "cfg.json");
        assert!(remote_tab.lfs_states[0].info.is_some());
        assert!(!remote_tab.lfs_states[0].showing_content);

        // Toggle pane 0 ON -> opens FetchLfs -> click Fetch -> displays actual JSON read-only.
        remote_tab.toggle_pane_lfs_content(&ctx, 0, true);
        wait_for_tab_load(&mut remote_tab);
        assert!(matches!(
            remote_tab.pending_modal,
            Some(FileDiffModal::FetchLfs { pane_idx: 0, .. })
        ));
        let m_out = render_diff_modal(&ctx, &mut remote_tab, &palette, modal_rect);
        let btn_fetch = find_rendered_label(&m_out.shapes, "Fetch")
            .expect("FetchLfs modal should render Fetch button");
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(modal_rect),
                events: primary_click_events(btn_fetch),
                ..Default::default()
            },
            |ctx| {
                remote_tab.show_modal(ctx, &palette);
            },
        );
        wait_for_tab_load(&mut remote_tab);
        assert!(remote_tab.lfs_states[0].showing_content);
        assert!(remote_tab.lfs_states[0].content_loaded);
        assert!(remote_tab.panes[0].read_only);
        assert_eq!(remote_tab.panes[0].notice, None);
        assert_eq!(remote_tab.panes[0].buf.rope().to_string(), actual);
        assert_eq!(remote_tab.panes[0].syntax.syntax_name(), "JSON");

        // Pane 1 now finds the same object in local cache immediately without a modal.
        remote_tab.toggle_pane_lfs_content(&ctx, 1, true);
        wait_for_tab_load(&mut remote_tab);
        assert!(!remote_tab.has_modal_open());
        assert!(remote_tab.lfs_states[1].showing_content);
        assert!(remote_tab.lfs_states[1].content_loaded);
        assert!(remote_tab.panes[1].read_only);
        assert_eq!(remote_tab.panes[1].buf.rope().to_string(), actual);
    }

    #[test]
    fn parse_goto_line_spec_cases() {
        assert_eq!(parse_goto_line_spec("1"), Some((0, None)));
        assert_eq!(parse_goto_line_spec(" 42 "), Some((41, None)));
        assert_eq!(parse_goto_line_spec("42:10"), Some((41, Some(9))));
        assert_eq!(parse_goto_line_spec(" 42 : 10 "), Some((41, Some(9))));
        assert_eq!(parse_goto_line_spec("999999"), Some((999998, None)));

        for invalid in [
            "", "   ", "0", "+1", "42:+5", "42:0", "0:1", "-5", "abc", "42:", ":5", "42:10:1",
        ] {
            assert_eq!(parse_goto_line_spec(invalid), None, "expected None for {invalid:?}");
        }
    }

    #[test]
    fn ctrl_g_opens_goto_line_bar_jumps_clamps_and_closes() {
        let mut prefs = FileDiffSettings::default();
        let long_tail = "x".repeat(260);
        let left = (1..=50)
            .map(|i| format!("left line {i:02} {long_tail}"))
            .collect::<Vec<_>>()
            .join("\n");
        let right = (1..=50)
            .map(|i| format!("right line {i:02} {long_tail}"))
            .collect::<Vec<_>>()
            .join("\n");
        let ctx = egui::Context::default();
        let mut tab = make_two_way_tab(&ctx, &left, &right);
        tab.focused_pane = 0;
        let palette = Palette::dark();
        let opts = EditorViewOptions::default();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };

        let send_events = |ctx: &egui::Context,
                           tab: &mut FileDiffTab,
                           prefs: &mut FileDiffSettings,
                           events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 300.0))),
                events,
                ..Default::default()
            };
            let mut appearance = TestAppearance::default();
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(ui, prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
                });
            });
        };
        let key_evt = |mods: Modifiers, key: Key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: mods,
        };

        // Shift+Ctrl+G no longer triggers Find Next/Prev or opens Find.
        send_events(
            &ctx,
            &mut tab,
            &mut prefs,
            vec![key_evt(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::G)],
        );
        assert!(!tab.find_open);
        assert!(!tab.goto_open);

        // Ctrl+G opens Go to Line bar without opening Find bar.
        send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::COMMAND, Key::G)]);
        assert!(tab.goto_open);
        assert!(!tab.find_open);
        assert!(!tab.goto_invalid);

        // Render one frame so goto_input receives focus, then submit invalid input via Enter.
        send_events(&ctx, &mut tab, &mut prefs, vec![]);
        assert!(tab.goto_input_focused);
        tab.goto_input = "0".into();
        send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::NONE, Key::Enter)]);
        assert!(tab.goto_open);
        assert!(tab.goto_invalid);
        assert_eq!(tab.panes[0].cursor.line, 0);

        // Submit valid line:col on a long line via Enter -> jumps vertically & horizontally,
        // closes bar, restores editor focus, and syncs sibling pane when lock_scroll is on.
        send_events(&ctx, &mut tab, &mut prefs, vec![]);
        tab.goto_input = "35:220".into();
        send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::NONE, Key::Enter)]);
        assert!(!tab.goto_open);
        assert!(!tab.goto_invalid);
        assert_eq!(tab.panes[0].cursor.line, 34);
        assert_eq!(tab.panes[0].cursor.col, 219);
        assert!(tab.panes[0].scroll_y > 0.0);
        assert!(tab.panes[0].scroll_x > 0.0);
        assert!(tab.panes[1].scroll_y > 0.0);
        assert!(tab.panes[1].scroll_x > 0.0);

        // Out-of-range line clamps to the last line safely.
        tab.open_goto_line_bar();
        tab.goto_input = "9999".into();
        assert!(tab.run_goto_line());
        assert_eq!(tab.panes[0].cursor.line, 49);
        assert_eq!(tab.panes[0].cursor.col, 0);

        // Re-opening Ctrl+G clears previous input.
        tab.goto_input = "12".into();
        tab.open_goto_line_bar();
        assert!(tab.goto_input.is_empty());

        // Escape in UI closes Go to Line first while keeping Find open, then closes Find.
        tab.find_open = true;
        send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::NONE, Key::Escape)]);
        assert!(!tab.goto_open);
        assert!(tab.find_open);
        send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::NONE, Key::Escape)]);
        assert!(!tab.find_open);
    }

    #[test]
    fn diff_view_alt_e_opens_external_editor_without_inserting_text() {
        let dir = tempfile::tempdir().unwrap();
        let left_path = dir.path().join("left.txt");
        let right_path = dir.path().join("right.txt");
        std::fs::write(&left_path, "hello world\n").unwrap();
        std::fs::write(&right_path, "hello world\n").unwrap();

        let ctx = egui::Context::default();
        let mut prefs = FileDiffSettings::default();
        let mut tab = FileDiffTab::new(
            &ctx,
            101,
            "alt-e".into(),
            vec![
                PaneSpec {
                    label: "left".into(),
                    path: Some(left_path.clone()),
                    save_path: Some(left_path.clone()),
                    source: PaneSource::File(left_path),
                    reload_source: None,
                },
                PaneSpec {
                    label: "right".into(),
                    path: Some(right_path.clone()),
                    save_path: Some(right_path.clone()),
                    source: PaneSource::File(right_path),
                    reload_source: None,
                },
            ],
            &prefs,
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut tab);
        let palette = Palette::for_theme(ThemeId::Dark);
        let ext_cfg = ExternalEditorConfig {
            use_default_system_editor: false,
            command: if cfg!(windows) {
                "cmd /c exit 0".into()
            } else {
                "/usr/bin/env true".into()
            },
        };
        let run_with_events = |tab: &mut FileDiffTab,
                               prefs: &mut FileDiffSettings,
                               events: Vec<egui::Event>| {
            let mut appearance = TestAppearance::default();
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut diff_appearance = appearance.borrow();
                        tab.show(
                            ui,
                            prefs,
                            &mut diff_appearance,
                            &palette,
                            0,
                            EditorViewOptions::default(),
                            &ext_cfg,
                            true,
                        );
                    });
                },
            );
        };

        // Focus pane cleanly.
        run_with_events(&mut tab, &mut prefs, vec![]);
        run_with_events(&mut tab, &mut prefs, vec![]);

        // Shift+Ctrl+O is no longer bound to OpenExternal in FileDiffTab.
        tab.status_message = None;
        run_with_events(
            &mut tab,
            &mut prefs,
            vec![egui::Event::Key {
                key: Key::O,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND.plus(Modifiers::SHIFT),
            }],
        );
        assert!(tab.status_message.is_none());

        // Alt+E (even with a companion Text("e")) opens the external editor without mutating text.
        run_with_events(
            &mut tab,
            &mut prefs,
            vec![
                egui::Event::Key {
                    key: Key::E,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::ALT,
                },
                egui::Event::Text("e".into()),
            ],
        );
        assert!(
            tab.status_message
                .as_deref()
                .is_some_and(|s| s.contains("Opened") && s.contains("external editor")),
            "expected external editor status, got {:?}",
            tab.status_message
        );
        assert_eq!(tab.panes[0].buf.rope().to_string(), "hello world\n");
        assert_eq!(tab.panes[1].buf.rope().to_string(), "hello world\n");
    }
}
