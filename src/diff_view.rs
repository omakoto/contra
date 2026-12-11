use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

use eframe::egui::epaint::{CubicBezierShape, Mesh, Vertex, WHITE_UV};
use eframe::egui::{
    self, vec2, Align, Button, Color32, ComboBox, CursorIcon, FontId, Id, Key, Layout, Pos2, Rect,
    RichText, Sense, Stroke, StrokeKind, TextEdit, Ui,
};
use rayon::prelude::*;

use crate::diff_engine::{
    compute_inline_diff, count_three_way_conflicts, map_line_across_chunks, visible_chunk_indices,
    ChunkKind, DiffAlgorithmChoice, DiffChunk, DiffOptions, DiffWorker, InlineDiff,
};
use crate::editor_pane::{editor_row_height, EditorPane, PaneRenderOutput, RowDecoration};
use crate::git_vcs::read_git_blob;
use crate::settings::FileDiffSettings;
use crate::text_buf::{LoadOutcome, TextBuffer};
use crate::theme::{ChunkVisual, Palette};

const LINK_MAP_WIDTH: f32 = 46.0;
const DIFFMAP_WIDTH: f32 = 12.0;
const BEZIER_SEGMENTS: usize = 14;
const EDIT_DIFF_DEBOUNCE: Duration = Duration::from_millis(120);
const MAX_INLINE_CACHE: usize = 512;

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
        spec: String,
        syntax_hint: PathBuf,
        missing_notice: String,
    },
    Empty {
        notice: Option<String>,
        read_only: bool,
    },
}

struct LoadedPane {
    index: usize,
    syntax_hint: Option<PathBuf>,
    outcome: Result<LoadOutcome, String>,
    force_read_only: bool,
}

#[derive(Clone, Copy)]
enum HunkAction {
    CopyLeftToRight { pair: usize, chunk: usize },
    CopyRightToLeft { pair: usize, chunk: usize },
    DeleteLeft { pair: usize, chunk: usize },
    DeleteRight { pair: usize, chunk: usize },
}

#[derive(Default)]
struct CachedDiffMap {
    generation: u64,
    total_lines: usize,
    buckets_len: usize,
    runs: Vec<(usize, usize, ChunkVisual)>,
}

struct DiffPresentation {
    pairs: Vec<Vec<DiffChunk>>,
    inline_cache: HashMap<(usize, usize), Option<InlineDiff>>,
    nav_items: Vec<(usize, usize)>,
    active_nav: Option<usize>,
    show_inline: bool,
    applied_generation: u64,
}

impl DiffPresentation {
    fn decorate_row(&self, pane_idx: usize, row: usize, stale: bool, palette: &Palette) -> RowDecoration {
        let mut deco = RowDecoration::default();
        let active_pair_chunk = self.active_nav.and_then(|n| self.nav_items.get(n).copied());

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
                let active = active_pair_chunk == Some((pair_idx, check));
                if range.is_empty() && range.start == row {
                    deco.top_marker = Some(palette.map_color(visual));
                } else if range.contains(&row) {
                    if deco.bg.is_none() || chunk.conflict || active {
                        deco.bg = Some(palette.line_bg(visual, active));
                    }
                    if self.show_inline && !stale && chunk.kind == ChunkKind::Replace {
                        if let Some(Some(inline)) = self.inline_cache.get(&(pair_idx, check)) {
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
    loader_rx: Option<Receiver<Vec<LoadedPane>>>,
    diff_worker: DiffWorker,
    options: DiffOptions,
    lock_scroll: bool,
    view: DiffPresentation,
    next_generation: u64,
    min_generation: u64,
    diff_revisions: Vec<u64>,
    diff_options_applied: DiffOptions,
    diff_elapsed_ms: f32,
    diff_pending: bool,
    diffmap_cache: [CachedDiffMap; 2],
    focused_pane: usize,
    needs_focus: bool,
    last_scroll_y: Vec<f32>,
    last_scroll_x: Vec<f32>,
    last_row_height: f32,
    last_viewport_h: f32,
    find_open: bool,
    find_focus_pending: bool,
    find_query: String,
    find_case_sensitive: bool,
    find_not_found: bool,
    status_message: Option<String>,
    pending_jump_first: bool,
}

impl FileDiffTab {
    pub fn new(
        ctx: &egui::Context,
        id_seed: u64,
        title: String,
        specs: Vec<PaneSpec>,
        prefs: &FileDiffSettings,
    ) -> Self {
        let dark_mode = ctx.style().visuals.dark_mode;
        let pane_count = specs.len();
        let mut panes = Vec::with_capacity(pane_count);
        let mut sources = Vec::with_capacity(pane_count);
        let mut file_jobs = Vec::new();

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
                dark_mode,
            );
            match spec.source {
                src @ (PaneSource::File(_) | PaneSource::GitBlob { .. }) => {
                    pane.loading = true;
                    sources.push(Some(src.clone()));
                    file_jobs.push((index, src));
                }
                PaneSource::Empty { notice, read_only } => {
                    pane.read_only = read_only;
                    pane.notice = notice;
                    sources.push(spec.reload_source);
                }
            }
            panes.push(pane);
        }

        let loader_rx = if file_jobs.is_empty() {
            None
        } else {
            Some(spawn_file_loader(ctx.clone(), file_jobs))
        };

        let options = DiffOptions {
            algorithm: prefs.algorithm,
            ignore_whitespace: prefs.ignore_whitespace,
        };
        let focused_pane = if pane_count == 3 {
            1
        } else {
            panes.iter().position(|p| !p.read_only).unwrap_or(0)
        };
        let mut tab = Self {
            id: Id::new(("file_diff_tab", id_seed)),
            title,
            panes,
            sources,
            loader_rx,
            diff_worker: DiffWorker::new(ctx.clone()),
            options,
            lock_scroll: prefs.lock_scroll,
            view: DiffPresentation {
                pairs: vec![Vec::new(); pane_count.saturating_sub(1)],
                inline_cache: HashMap::new(),
                nav_items: Vec::new(),
                active_nav: None,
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
            focused_pane,
            needs_focus: true,
            last_scroll_y: vec![0.0; pane_count],
            last_scroll_x: vec![0.0; pane_count],
            last_row_height: 17.0,
            last_viewport_h: 400.0,
            find_open: false,
            find_focus_pending: false,
            find_query: String::new(),
            find_case_sensitive: prefs.find_case_sensitive,
            find_not_found: false,
            status_message: None,
            pending_jump_first: false,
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

    pub fn has_unsaved_changes(&self) -> bool {
        self.panes.iter().any(|p| p.buf.is_dirty())
    }

    pub fn request_focus(&mut self) {
        self.needs_focus = true;
    }

    fn is_loading(&self) -> bool {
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
            .request(generation, ropes, revisions, self.options, debounce);
    }

    fn reload_files(&mut self, ctx: &egui::Context) {
        let jobs: Vec<(usize, PaneSource)> = self
            .sources
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.clone().map(|src| (i, src)))
            .collect();
        if jobs.is_empty() {
            return;
        }
        self.min_generation = self.next_generation;
        self.next_generation += 1;
        for chunks in &mut self.view.pairs {
            chunks.clear();
        }
        self.view.inline_cache.clear();
        self.view.nav_items.clear();
        self.view.active_nav = None;
        self.view.applied_generation = 0;
        for (i, _) in &jobs {
            self.panes[*i].loading = true;
        }
        self.loader_rx = Some(spawn_file_loader(ctx.clone(), jobs));
        self.status_message = Some("Reloading files...".into());
    }

    fn poll_background(&mut self) {
        if let Some(rx) = &self.loader_rx {
            match rx.try_recv() {
                Ok(loaded) => {
                    self.loader_rx = None;
                    for item in loaded {
                        let pane = &mut self.panes[item.index];
                        pane.loading = false;
                        match item.outcome {
                            Ok(outcome) => {
                                pane.read_only = item.force_read_only || outcome.read_only;
                                pane.notice = outcome.notice;
                                pane.set_buffer(outcome.buffer, item.syntax_hint.as_ref());
                            }
                            Err(err) => {
                                pane.read_only = true;
                                pane.notice = Some(err);
                                pane.set_buffer(TextBuffer::new(), item.syntax_hint.as_ref());
                            }
                        }
                    }
                    self.status_message = None;
                    self.pending_jump_first = true;
                    self.schedule_diff(Duration::ZERO);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.loader_rx = None;
                    for pane in &mut self.panes {
                        pane.loading = false;
                    }
                    self.status_message = Some("Background file loader terminated unexpectedly.".into());
                }
            }
        }

        if let Some(result) = self.diff_worker.poll_latest() {
            if result.generation < self.min_generation {
                return;
            }
            let expected_revs = self.current_revisions();
            self.view.applied_generation = result.generation;
            self.diff_revisions = result.revisions;
            self.diff_options_applied = result.options;
            self.view.pairs = result.pairs;
            self.diff_elapsed_ms = result.elapsed_ms;
            self.view.inline_cache.clear();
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
    }

    fn conflict_count(&self) -> usize {
        if self.panes.len() != 3 || self.view.pairs.len() < 2 {
            return 0;
        }
        count_three_way_conflicts(&self.view.pairs[0], &self.view.pairs[1])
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
        self.panes[pane_idx].move_cursor_to_line(line);
        self.panes[pane_idx].scroll_line_into_view(line, self.last_row_height, self.last_viewport_h);
    }

    fn close_find_bar(&mut self) {
        self.find_open = false;
        self.find_not_found = false;
        self.needs_focus = true;
        for pane in &mut self.panes {
            pane.search_match = None;
        }
    }

    fn jump_to_nav(&mut self, nav_idx: usize) {
        let Some(&(pair_idx, chunk_idx)) = self.view.nav_items.get(nav_idx) else {
            return;
        };
        let Some((left_line, right_line)) = self
            .view
            .pairs
            .get(pair_idx)
            .and_then(|p| p.get(chunk_idx))
            .map(|c| (c.left.start, c.right.start))
        else {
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
        if !self.panes[idx].can_save() {
            self.status_message = Some("Focused pane is read-only or has no file path.".into());
            return;
        }
        match self.panes[idx].save() {
            Ok(()) => {
                self.status_message = Some(format!("Saved {}", self.panes[idx].label));
            }
            Err(err) => {
                self.status_message = Some(err);
            }
        }
    }

    /// Attempts to save every dirty writable pane and returns `true` only when
    /// no unsaved changes remain.
    pub fn save_all(&mut self) -> bool {
        let mut saved = 0usize;
        let mut errors = Vec::new();
        for pane in &mut self.panes {
            if pane.buf.is_dirty() {
                if !pane.can_save() {
                    errors.push(format!("{} cannot be saved", pane.label));
                    continue;
                }
                match pane.save() {
                    Ok(()) => saved += 1,
                    Err(err) => errors.push(err),
                }
            }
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

    fn apply_action(&mut self, action: HunkAction) {
        if self.diff_stale() {
            return;
        }
        let changed = match action {
            HunkAction::CopyLeftToRight { pair, chunk } => {
                let c = self.view.pairs[pair][chunk].clone();
                let raw = self.panes[pair].buf.line_range_raw(c.left);
                self.panes[pair + 1].apply_hunk(c.right, &raw)
            }
            HunkAction::CopyRightToLeft { pair, chunk } => {
                let c = self.view.pairs[pair][chunk].clone();
                let raw = self.panes[pair + 1].buf.line_range_raw(c.right);
                self.panes[pair].apply_hunk(c.left, &raw)
            }
            HunkAction::DeleteLeft { pair, chunk } => {
                let c = self.view.pairs[pair][chunk].clone();
                self.panes[pair].apply_hunk(c.left, "")
            }
            HunkAction::DeleteRight { pair, chunk } => {
                let c = self.view.pairs[pair][chunk].clone();
                self.panes[pair + 1].apply_hunk(c.right, "")
            }
        };
        if changed {
            self.schedule_diff(Duration::ZERO);
        }
    }

    fn ensure_inline_for_visible(&mut self, visible_ranges: &[Range<usize>]) {
        if !self.view.show_inline || self.diff_stale() {
            return;
        }
        for (pair_idx, chunks) in self.view.pairs.iter().enumerate() {
            let left_vis = visible_chunk_indices(chunks, visible_ranges[pair_idx].clone(), true);
            let right_vis = visible_chunk_indices(chunks, visible_ranges[pair_idx + 1].clone(), false);
            for_each_visible_chunk(left_vis, right_vis, |chunk_idx| {
                let chunk = &chunks[chunk_idx];
                if chunk.kind != ChunkKind::Replace {
                    return;
                }
                let key = (pair_idx, chunk_idx);
                if self.view.inline_cache.contains_key(&key) {
                    return;
                }
                if self.view.inline_cache.len() >= MAX_INLINE_CACHE {
                    self.view.inline_cache.clear();
                }
                let inline = compute_inline_diff(
                    self.panes[pair_idx].buf.rope(),
                    chunk.left.clone(),
                    self.panes[pair_idx + 1].buf.rope(),
                    chunk.right.clone(),
                );
                self.view.inline_cache.insert(key, inline);
            });
        }
    }

    fn prefs(&self) -> FileDiffSettings {
        FileDiffSettings {
            algorithm: self.options.algorithm,
            ignore_whitespace: self.options.ignore_whitespace,
            show_inline: self.view.show_inline,
            lock_scroll: self.lock_scroll,
            find_case_sensitive: self.find_case_sensitive,
        }
    }

    pub fn show(&mut self, ui: &mut Ui, prefs: &mut FileDiffSettings) {
        let pane_count = self.panes.len();
        if pane_count < 2 {
            return;
        }
        self.poll_background();
        let palette = Palette::for_visuals(ui.visuals());
        let prefs_before = self.prefs();

        self.show_toolbar(ui, &palette);
        if self.find_open {
            self.show_find_bar(ui, &palette);
        }
        prefs.merge_diff(prefs_before, self.prefs());
        ui.separator();

        let font_id = FontId::monospace(13.0);
        let est_row_h = editor_row_height(ui, &font_id);
        self.last_row_height = est_row_h;

        let visible_ranges: Vec<Range<usize>> = self
            .panes
            .iter()
            .map(|p| {
                let start = (p.scroll_y / est_row_h).floor().max(0.0) as usize;
                let count = ((self.last_viewport_h / est_row_h).ceil() as usize) + 4;
                start..(start + count).min(p.buf.diff_line_count() + 1)
            })
            .collect();
        self.ensure_inline_for_visible(&visible_ranges);

        let full = ui.available_rect_before_wrap();
        let (left_map_rect, right_map_rect, pane_rects, link_rects) =
            compute_diff_layout(full, pane_count);
        // Reserve the entire layout block so enclosing panels track bounds accurately.
        ui.allocate_rect(full, Sense::hover());

        let stale = self.diff_stale();
        let mut outputs: Vec<PaneRenderOutput> = Vec::with_capacity(pane_count);
        let mut any_edited = false;
        let mut save_focused = false;
        let mut save_all = false;
        let mut nav_delta = 0i32;

        let focus_target = (self.needs_focus && ui.is_enabled() && !self.find_open).then_some(
            self.focused_pane.min(pane_count.saturating_sub(1)),
        );
        if focus_target.is_some() {
            self.needs_focus = false;
        }
        for (pane_idx, &area) in pane_rects.iter().enumerate() {
            let editor_rect = show_pane_header(
                ui,
                &self.panes[pane_idx],
                pane_idx == self.focused_pane,
                area,
                &palette,
            );
            let pane_id = self.id.with(("pane", pane_idx));
            let view = &self.view;
            let pane = &mut self.panes[pane_idx];
            let out = pane.show(
                ui,
                pane_id,
                &font_id,
                &palette,
                editor_rect,
                focus_target == Some(pane_idx),
                |row| view.decorate_row(pane_idx, row, stale, &palette),
            );
            if out.focused {
                self.focused_pane = pane_idx;
            }
            any_edited |= out.edited;
            save_focused |= out.save_requested;
            save_all |= out.save_all_requested;
            if out.find_requested {
                self.find_open = true;
                self.find_focus_pending = true;
            }
            if out.nav_chunk != 0 {
                nav_delta = out.nav_chunk;
            }
            self.last_viewport_h = out.viewport_rect.height().max(est_row_h);
            self.last_row_height = out.row_height;
            outputs.push(out);
        }

        let mut pending_action = None;
        let mut clicked_nav = None;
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
                &palette,
                stale,
                &mut pending_action,
                &mut clicked_nav,
            );
        }

        let left_strip = Rect::from_min_max(
            Pos2::new(left_map_rect.left(), outputs[0].viewport_rect.top()),
            Pos2::new(left_map_rect.right(), outputs[0].viewport_rect.bottom()),
        );
        self.paint_diffmap(ui, 0, 0, 0, true, left_strip, &outputs[0], &palette);

        let last_pane = pane_count - 1;
        let last_pair = self.view.pairs.len() - 1;
        let right_strip = Rect::from_min_max(
            Pos2::new(right_map_rect.left(), outputs[last_pane].viewport_rect.top()),
            Pos2::new(right_map_rect.right(), outputs[last_pane].viewport_rect.bottom()),
        );
        self.paint_diffmap(ui, 1, last_pane, last_pair, false, right_strip, &outputs[last_pane], &palette);

        self.sync_scrolls(ui.ctx(), &outputs);

        if let Some(nav_idx) = clicked_nav {
            self.view.active_nav = Some(nav_idx);
        }
        if let Some(action) = pending_action {
            self.apply_action(action);
        } else if any_edited {
            self.schedule_diff(EDIT_DIFF_DEBOUNCE);
        }
        if save_all {
            self.save_all();
        } else if save_focused {
            self.save_focused();
        }
        if nav_delta != 0 {
            self.step_nav(nav_delta);
            ui.ctx().request_repaint();
        }
    }

    fn show_toolbar(&mut self, ui: &mut Ui, palette: &Palette) {
        let mut options_changed = false;
        let mut reload = false;
        let mut undo = false;
        let mut redo = false;
        let mut save_one = false;
        let mut save_all = false;
        let mut step = 0i32;

        let focused = self.focused_pane.min(self.panes.len().saturating_sub(1));
        let can_undo = !self.panes[focused].read_only && self.panes[focused].buf.can_undo();
        let can_redo = !self.panes[focused].read_only && self.panes[focused].buf.can_redo();
        let can_save = self.panes[focused].can_save() && self.panes[focused].buf.is_dirty();
        let any_dirty = self.has_unsaved_changes();
        let has_files = self.sources.iter().any(Option::is_some);

        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!self.view.nav_items.is_empty(), Button::new("Prev (Alt+Up)"))
                .clicked()
            {
                step = -1;
            }
            if ui
                .add_enabled(!self.view.nav_items.is_empty(), Button::new("Next (Alt+Down)"))
                .clicked()
            {
                step = 1;
            }
            ui.separator();
            if ui.add_enabled(can_undo, Button::new("Undo")).clicked() {
                undo = true;
            }
            if ui.add_enabled(can_redo, Button::new("Redo")).clicked() {
                redo = true;
            }
            if ui.add_enabled(can_save, Button::new("Save")).clicked() {
                save_one = true;
            }
            if ui.add_enabled(any_dirty, Button::new("Save All")).clicked() {
                save_all = true;
            }
            if has_files && ui.button("Reload").clicked() {
                reload = true;
            }
            if ui.selectable_label(self.find_open, "Find").clicked() {
                if self.find_open {
                    self.close_find_bar();
                } else {
                    self.find_open = true;
                    self.find_focus_pending = true;
                }
            }
            ui.separator();

            ComboBox::from_id_salt(self.id.with("algo"))
                .selected_text(self.options.algorithm.label())
                .width(92.0)
                .show_ui(ui, |ui| {
                    for choice in [DiffAlgorithmChoice::Histogram, DiffAlgorithmChoice::Myers] {
                        if ui
                            .selectable_value(&mut self.options.algorithm, choice, choice.label())
                            .changed()
                        {
                            options_changed = true;
                        }
                    }
                });
            if ui
                .checkbox(&mut self.options.ignore_whitespace, "Ignore whitespace")
                .changed()
            {
                options_changed = true;
            }
            ui.checkbox(&mut self.view.show_inline, "Inline diff");
            ui.checkbox(&mut self.lock_scroll, "Lock scroll");

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.is_loading() {
                    ui.label(RichText::new("Loading...").color(palette.muted));
                    ui.spinner();
                } else if self.diff_pending {
                    ui.label(RichText::new("Diffing...").color(palette.muted));
                    ui.spinner();
                } else {
                    let count = self.view.nav_items.len();
                    let summary = if count == 0 {
                        format!("Identical ({:.1} ms)", self.diff_elapsed_ms)
                    } else {
                        let pos = self
                            .view
                            .active_nav
                            .map_or_else(String::new, |i| format!("{}/", i + 1));
                        format!("{pos}{count} diffs ({:.1} ms)", self.diff_elapsed_ms)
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

        if step != 0 {
            self.step_nav(step);
            self.needs_focus = true;
        }
        if undo {
            if self.panes[focused].undo() {
                self.schedule_diff(Duration::ZERO);
            }
            self.needs_focus = true;
        }
        if redo {
            if self.panes[focused].redo() {
                self.schedule_diff(Duration::ZERO);
            }
            self.needs_focus = true;
        }
        if save_one {
            self.save_focused();
            self.needs_focus = true;
        }
        if save_all {
            self.save_all();
            self.needs_focus = true;
        }
        if reload {
            self.reload_files(ui.ctx());
            self.needs_focus = true;
        }
        if options_changed {
            self.schedule_diff(Duration::ZERO);
        }
    }

    fn show_find_bar(&mut self, ui: &mut Ui, palette: &Palette) {
        let mut run_search = None;
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label(format!("Find in {}:", self.panes[self.focused_pane].label));
            let resp = ui.add(
                TextEdit::singleline(&mut self.find_query)
                    .id(self.id.with("find_input"))
                    .desired_width(220.0)
                    .hint_text("Search text..."),
            );
            if self.find_focus_pending {
                resp.request_focus();
                self.find_focus_pending = false;
            }
            if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                run_search = Some(ui.input(|i| i.modifiers.shift));
                resp.request_focus();
            }
            if ui.button("Next").clicked() {
                run_search = Some(false);
            }
            if ui.button("Prev").clicked() {
                run_search = Some(true);
            }
            ui.checkbox(&mut self.find_case_sensitive, "Match case");
            if self.find_not_found {
                ui.label(RichText::new("No match").color(palette.status_error));
            }
            if ui.button("×").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                close = true;
            }
        });
        if let Some(backwards) = run_search {
            let found =
                self.panes[self.focused_pane].find(&self.find_query, self.find_case_sensitive, backwards);
            self.find_not_found = !self.find_query.is_empty() && !found;
        }
        if close {
            self.close_find_bar();
        }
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
    ) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, palette.link_map_bg);
        painter.line_segment(
            [rect.left_top(), rect.left_bottom()],
            Stroke::new(1.0, palette.gutter_border),
        );
        painter.line_segment(
            [rect.right_top(), rect.right_bottom()],
            Stroke::new(1.0, palette.gutter_border),
        );

        let chunks = &self.view.pairs[pair_idx];
        let left_scroll = left_out.used_scroll_y;
        let right_scroll = right_out.used_scroll_y;
        let row_h = left_out.row_height;
        let left_vis = visible_line_window(left_scroll, left_out.viewport_rect.height(), row_h);
        let right_vis = visible_line_window(right_scroll, right_out.viewport_rect.height(), row_h);
        let l_idx = visible_chunk_indices(chunks, left_vis, true);
        let r_idx = visible_chunk_indices(chunks, right_vis, false);

        let active_pc = self.view.active_nav.and_then(|n| self.view.nav_items.get(n).copied());
        let left_ro = self.panes[pair_idx].read_only;
        let right_ro = self.panes[pair_idx + 1].read_only;
        let x0 = rect.left();
        let x1 = rect.right();

        for_each_visible_chunk(l_idx, r_idx, |chunk_idx| {
            let chunk = &chunks[chunk_idx];
            let (ly0, ly1) = chunk_y_span(&chunk.left, left_out.viewport_rect.top(), left_scroll, row_h);
            let (ry0, ry1) = chunk_y_span(&chunk.right, right_out.viewport_rect.top(), right_scroll, row_h);
            let visual = chunk_visual(chunk, true);
            let active = active_pc == Some((pair_idx, chunk_idx));
            draw_bezier_ribbon(
                &painter,
                x0,
                x1,
                (ly0, ly1),
                (ry0, ry1),
                palette.link_fill(visual, active),
                Stroke::new(if active { 1.6 } else { 1.0 }, palette.link_stroke(visual, active)),
            );

            let band_rect = Rect::from_min_max(
                Pos2::new(x0, ly0.min(ry0).max(rect.top())),
                Pos2::new(x1, ly1.max(ry1).min(rect.bottom())),
            );
            if band_rect.height() >= 2.0
                && ui
                    .interact(band_rect, self.id.with(("band", pair_idx, chunk_idx)), Sense::click())
                    .clicked()
            {
                *clicked_nav = self
                    .view
                    .nav_items
                    .iter()
                    .position(|&item| item == (pair_idx, chunk_idx));
            }

            if !stale {
                if !chunk.left.is_empty() {
                    if let Some(action) = paint_side_hunk_buttons(
                        ui,
                        self.id,
                        rect,
                        pair_idx,
                        chunk_idx,
                        true,
                        (ly0, ly1),
                        chunk.right.is_empty(),
                        left_ro,
                        right_ro,
                        palette,
                    ) {
                        *pending_action = Some(action);
                    }
                }
                if !chunk.right.is_empty() {
                    if let Some(action) = paint_side_hunk_buttons(
                        ui,
                        self.id,
                        rect,
                        pair_idx,
                        chunk_idx,
                        false,
                        (ry0, ry1),
                        chunk.left.is_empty(),
                        right_ro,
                        left_ro,
                        palette,
                    ) {
                        *pending_action = Some(action);
                    }
                }
            }
        });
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
        let total_lines_usize = self.panes[pane_idx].buf.editor_line_count().max(1);
        let total_lines = total_lines_usize as f32;

        let cache = &mut self.diffmap_cache[cache_slot];
        if cache.generation != self.view.applied_generation
            || cache.total_lines != total_lines_usize
            || cache.buckets_len != buckets_len
        {
            cache.generation = self.view.applied_generation;
            cache.total_lines = total_lines_usize;
            cache.buckets_len = buckets_len;
            cache.runs = rasterize_diffmap(&self.view.pairs[pair_idx], left_side, total_lines, height, buckets_len);
        }

        for &(row, end, kind) in &cache.runs {
            let r = Rect::from_min_max(
                Pos2::new(rect.left() + 1.0, rect.top() + row as f32),
                Pos2::new(rect.right() - 1.0, rect.top() + end as f32),
            );
            painter.rect_filled(r, 0.0, palette.map_color(kind));
        }

        let total_px = (total_lines * out.row_height).max(out.viewport_rect.height());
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
            let bias = outputs[src].viewport_rect.height() * 0.35;
            let mut anchor_line = (self.panes[src].scroll_y + bias) / row_h;
            for (i, out) in outputs.iter().enumerate().skip(src + 1) {
                anchor_line = map_line_across_chunks(&self.view.pairs[i - 1], anchor_line, true);
                let target = (anchor_line * out.row_height - out.viewport_rect.height() * 0.35)
                    .clamp(0.0, out.max_scroll_y);
                if (self.panes[i].scroll_y - target).abs() > 0.5 {
                    self.panes[i].set_scroll_y(target);
                    adjusted = true;
                }
            }
            anchor_line = (self.panes[src].scroll_y + bias) / row_h;
            for (i, out) in outputs.iter().enumerate().take(src).rev() {
                anchor_line = map_line_across_chunks(&self.view.pairs[i], anchor_line, false);
                let target = (anchor_line * out.row_height - out.viewport_rect.height() * 0.35)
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

fn compute_diff_layout(full: Rect, pane_count: usize) -> (Rect, Rect, Vec<Rect>, Vec<Rect>) {
    let link_count = pane_count - 1;
    let pane_w = ((full.width() - DIFFMAP_WIDTH * 2.0 - LINK_MAP_WIDTH * link_count as f32)
        / pane_count as f32)
        .max(120.0);
    let left_map = Rect::from_min_size(full.min, vec2(DIFFMAP_WIDTH, full.height()));
    let right_map = Rect::from_min_size(
        Pos2::new(full.max.x - DIFFMAP_WIDTH, full.min.y),
        vec2(DIFFMAP_WIDTH, full.height()),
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

fn show_pane_header(
    ui: &mut Ui,
    pane: &EditorPane,
    focused: bool,
    area: Rect,
    palette: &Palette,
) -> Rect {
    let header_h = 24.0;
    let header_rect = Rect::from_min_size(area.min, vec2(area.width(), header_h));
    ui.painter().rect_filled(header_rect, 0.0, palette.gutter_bg);
    ui.painter().rect_stroke(
        header_rect,
        0.0,
        Stroke::new(1.0, palette.gutter_border),
        StrokeKind::Inside,
    );
    let mut header_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(header_rect.shrink2(vec2(6.0, 0.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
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
    let label_resp = header_ui.add(egui::Label::new(rich).truncate());
    if let Some(path) = &pane.path {
        label_resp.on_hover_text(path.display().to_string());
    }
    if pane.read_only {
        header_ui.label(RichText::new("[RO]").small().color(palette.muted));
    }
    header_ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.label(
            RichText::new(format!(
                "Ln {}, Col {}  |  {}",
                pane.cursor.line + 1,
                pane.cursor.col + 1,
                pane.syntax.syntax_name()
            ))
            .small()
            .color(palette.muted),
        );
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
        banner_ui.add(
            egui::Label::new(RichText::new(notice).small().color(palette.status_error)).truncate(),
        );
        top = banner_rect.max.y;
    }
    Rect::from_min_max(Pos2::new(area.min.x, top), area.max)
}

#[allow(clippy::too_many_arguments)]
fn paint_side_hunk_buttons(
    ui: &mut Ui,
    tab_id: Id,
    map_rect: Rect,
    pair_idx: usize,
    chunk_idx: usize,
    is_left: bool,
    edge_y: (f32, f32),
    other_empty: bool,
    self_ro: bool,
    other_ro: bool,
    palette: &Palette,
) -> Option<HunkAction> {
    let btn_size = vec2(15.0, 15.0);
    let primary_x = if is_left {
        map_rect.left() + 2.0
    } else {
        map_rect.right() - btn_size.x - 2.0
    };
    let top_y = edge_y.0 + 1.0;

    if !other_ro {
        let rect = Rect::from_min_size(Pos2::new(primary_x, top_y), btn_size);
        let (tag, glyph, tip, action) = if is_left {
            ("push_r", "→", "Copy chunk to right", HunkAction::CopyLeftToRight { pair: pair_idx, chunk: chunk_idx })
        } else {
            ("push_l", "←", "Copy chunk to left", HunkAction::CopyRightToLeft { pair: pair_idx, chunk: chunk_idx })
        };
        if mini_action_button(ui, map_rect, tab_id.with((tag, pair_idx, chunk_idx)), rect, glyph, tip, palette) {
            return Some(action);
        }
    }
    if other_empty && !self_ro {
        // Place the delete button inline next to the copy arrow for single-line hunks so every deletion stays reachable.
        let (dx, dy) = if other_ro {
            (primary_x, top_y)
        } else if edge_y.1 - edge_y.0 >= 32.0 {
            (primary_x, top_y + 17.0)
        } else if is_left {
            (primary_x + btn_size.x + 2.0, top_y)
        } else {
            (primary_x - btn_size.x - 2.0, top_y)
        };
        let rect = Rect::from_min_size(Pos2::new(dx, dy), btn_size);
        let (tag, tip, action) = if is_left {
            ("del_l", "Delete left chunk", HunkAction::DeleteLeft { pair: pair_idx, chunk: chunk_idx })
        } else {
            ("del_r", "Delete right chunk", HunkAction::DeleteRight { pair: pair_idx, chunk: chunk_idx })
        };
        if mini_action_button(ui, map_rect, tab_id.with((tag, pair_idx, chunk_idx)), rect, "×", tip, palette) {
            return Some(action);
        }
    }
    None
}

fn for_each_visible_chunk(
    left_vis: Range<usize>,
    right_vis: Range<usize>,
    mut f: impl FnMut(usize),
) {
    if left_vis.end < right_vis.start || right_vis.end < left_vis.start {
        for idx in left_vis {
            f(idx);
        }
        for idx in right_vis {
            f(idx);
        }
    } else {
        for idx in left_vis.start.min(right_vis.start)..left_vis.end.max(right_vis.end) {
            f(idx);
        }
    }
}

fn rasterize_diffmap(
    chunks: &[DiffChunk],
    left_side: bool,
    total_lines: f32,
    height: f32,
    buckets_len: usize,
) -> Vec<(usize, usize, ChunkVisual)> {
    let mut buckets: Vec<Option<ChunkVisual>> = vec![None; buckets_len];
    for chunk in chunks {
        let range = chunk.side(left_side);
        let visual = chunk_visual(chunk, left_side);
        let y0 = ((range.start as f32 / total_lines) * height).floor() as usize;
        let y1 = (((range.end.max(range.start + 1)) as f32 / total_lines) * height).ceil() as usize;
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

fn spawn_file_loader(ctx: egui::Context, jobs: Vec<(usize, PaneSource)>) -> Receiver<Vec<LoadedPane>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("meldrs-loader".into())
        .spawn(move || {
            let results = jobs
                .into_par_iter()
                .map(|(index, source)| match source {
                    PaneSource::File(path) => {
                        let outcome = if path.exists() {
                            TextBuffer::load_from_path(&path)
                                .map_err(|err| format!("Failed to read {}: {err}", path.display()))
                        } else {
                            Ok(LoadOutcome {
                                buffer: TextBuffer::new(),
                                notice: Some(format!("File does not exist yet: {}", path.display())),
                                read_only: false,
                            })
                        };
                        LoadedPane {
                            index,
                            syntax_hint: Some(path),
                            outcome,
                            force_read_only: false,
                        }
                    }
                    PaneSource::GitBlob {
                        repo_root,
                        spec,
                        syntax_hint,
                        missing_notice,
                    } => {
                        let outcome = match read_git_blob(&repo_root, &spec) {
                            Ok(Some(bytes)) => Ok(TextBuffer::from_bytes(&bytes)),
                            Ok(None) => Ok(LoadOutcome {
                                buffer: TextBuffer::new(),
                                notice: Some(missing_notice),
                                read_only: true,
                            }),
                            Err(err) => Err(err),
                        };
                        LoadedPane {
                            index,
                            syntax_hint: Some(syntax_hint),
                            outcome,
                            force_read_only: true,
                        }
                    }
                    PaneSource::Empty { .. } => unreachable!("empty pane sources are not queued for async loading"),
                })
                .collect();
            let _ = tx.send(results);
            ctx.request_repaint();
        })
        .expect("failed to spawn file loader thread");
    rx
}

fn chunk_visual(chunk: &DiffChunk, left_side: bool) -> ChunkVisual {
    if chunk.conflict {
        return ChunkVisual::Conflict;
    }
    match (chunk.kind, left_side) {
        (ChunkKind::Insert, false) | (ChunkKind::Delete, true) => ChunkVisual::Insert,
        (ChunkKind::Insert, true) | (ChunkKind::Delete, false) => ChunkVisual::Delete,
        (ChunkKind::Replace, _) => ChunkVisual::Replace,
    }
}

fn visible_line_window(scroll_y: f32, viewport_h: f32, row_h: f32) -> Range<usize> {
    let start = (scroll_y / row_h).floor().max(0.0) as usize;
    let count = ((viewport_h / row_h).ceil() as usize) + 2;
    start.saturating_sub(1)..(start + count)
}

fn chunk_y_span(range: &Range<usize>, origin_y: f32, scroll_y: f32, row_h: f32) -> (f32, f32) {
    let y0 = origin_y + (range.start as f64 * row_h as f64 - scroll_y as f64) as f32;
    let y1 = if range.is_empty() {
        y0 + 2.0
    } else {
        origin_y + (range.end as f64 * row_h as f64 - scroll_y as f64) as f32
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
    glyph: &str,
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
    painter.rect_stroke(rect, 2.0, Stroke::new(1.0, palette.gutter_border), StrokeKind::Inside);
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        glyph,
        FontId::proportional(11.0),
        fg,
    );
    resp.clicked()
}
