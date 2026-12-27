use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, text::LayoutJob, vec2, Button, CentralPanel, Color32, EventFilter, FontId, Id, Key,
    Label, Modifiers, RichText, ScrollArea, TextFormat, TopBottomPanel, Ui,
};

use crate::fonts::{tree_font_metrics, TreeFontMetrics};
use crate::git_log_view::{cached_preview_galley, PreviewGalleyCache};
use crate::repo_top::{
    spawn_repo_project_preview, spawn_repo_scan, RepoPreviewHandle, RepoProjectStatus,
    RepoScanEvent, RepoScanHandle,
};
use crate::settings::{MAX_GIT_LOG_PREVIEW_HEIGHT, MIN_GIT_LOG_PREVIEW_HEIGHT};
use crate::theme::Palette;

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(75);
const MAX_INLINE_ERROR_CHARS: usize = 80;

type PreviewKey = (PathBuf, usize, bool, usize, bool, bool);

/// Action emitted by [`RepoTopTab`] when the user activates a project row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoTopOpenAction {
    GitLog {
        rel_path: PathBuf,
        repo_root: PathBuf,
        background: bool,
    },
    LocalDiff {
        rel_path: PathBuf,
        repo_root: PathBuf,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RebuildScrollMode {
    KeepViewport,
    RevealSelected,
}

enum RepoRowTrigger {
    Select(usize),
    OpenGitLog { idx: usize, background: bool },
    OpenLocalDiff(usize),
    CopyRelPath(usize),
    CopyFullPath(usize),
}

#[derive(Clone, Copy)]
struct RepoRowState {
    scan_active: bool,
    is_selected: bool,
    open_context_menu: bool,
}

#[derive(Default)]
struct ToolbarOutcome {
    refresh: bool,
    cancel: bool,
    refilter: bool,
    filter_focused: bool,
    control_focused: bool,
}

pub struct RepoTopTab {
    id: Id,
    title: String,
    repo_top: PathBuf,
    projects: Vec<RepoProjectStatus>,
    visible_indices: Vec<usize>,
    scanned_count: usize,
    changed_count: usize,
    error_count: usize,
    elapsed_ms: f32,
    show_all_projects: bool,
    query: String,
    selected_row: Option<usize>,
    selected_path: Option<PathBuf>,
    user_selected: bool,
    pending_restore_path: Option<PathBuf>,
    scroll_y: f32,
    pending_scroll_to: Option<f32>,
    viewport_h: f32,
    last_row_stride: Option<f32>,
    scan: Option<RepoScanHandle>,
    cancelled: bool,
    error: Option<String>,
    status_message: Option<String>,
    status_toast: crate::status_ui::StatusToastTracker,
    preview_generation: u64,
    preview_loaded_key: Option<PreviewKey>,
    preview_debounce: Option<(PreviewKey, Instant)>,
    preview_text: String,
    preview_galley_cache: PreviewGalleyCache,
    preview_handle: Option<RepoPreviewHandle>,
    open_context_menu_id: Option<Id>,
    non_list_had_focus: bool,
    pending_keyboard_menu: crate::context_menu::PendingKeyboardMenu,
}

fn format_tab_title(repo_top: &Path) -> String {
    format!("repo: {}", crate::path_display_name(repo_top))
}

impl RepoTopTab {
    pub fn new(
        ctx: &egui::Context,
        id_seed: u64,
        repo_top: PathBuf,
        frequently_modified_dirs: Vec<String>,
    ) -> Self {
        let scan = spawn_repo_scan(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            repo_top.clone(),
            frequently_modified_dirs,
        );
        Self::new_with_scan(id_seed, repo_top, scan)
    }

    pub fn new_with_scan(id_seed: u64, repo_top: PathBuf, scan: RepoScanHandle) -> Self {
        let title = format_tab_title(&repo_top);
        Self {
            id: Id::new(("repo_top_tab", id_seed)),
            title,
            repo_top,
            projects: Vec::new(),
            visible_indices: Vec::new(),
            scanned_count: 0,
            changed_count: 0,
            error_count: 0,
            elapsed_ms: 0.0,
            show_all_projects: false,
            query: String::new(),
            selected_row: None,
            selected_path: None,
            user_selected: false,
            pending_restore_path: None,
            scroll_y: 0.0,
            pending_scroll_to: None,
            viewport_h: 300.0,
            last_row_stride: None,
            scan: Some(scan),
            cancelled: false,
            error: None,
            status_message: None,
            status_toast: crate::status_ui::StatusToastTracker::default(),
            preview_generation: 0,
            preview_loaded_key: None,
            preview_debounce: None,
            preview_text: String::new(),
            preview_galley_cache: None,
            preview_handle: None,
            open_context_menu_id: None,
            non_list_had_focus: false,
            pending_keyboard_menu: crate::context_menu::PendingKeyboardMenu::default(),
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn repo_top(&self) -> &Path {
        &self.repo_top
    }

    fn list_focus_id(&self) -> Id {
        self.id.with("repo_list_focus")
    }

    fn is_context_menu_open(&self) -> bool {
        self.open_context_menu_id.is_some()
    }

    fn clear_preview(&mut self) -> bool {
        let had_text = !self.preview_text.is_empty();
        self.preview_loaded_key = None;
        self.preview_debounce = None;
        self.preview_text.clear();
        self.preview_galley_cache = None;
        self.preview_handle = None;
        had_text
    }

    fn refresh(&mut self, ctx: &egui::Context, frequently_modified_dirs: &[String]) {
        self.scan = None;
        self.pending_restore_path = self
            .selected_path
            .clone()
            .or_else(|| self.pending_restore_path.take());
        self.projects.clear();
        self.visible_indices.clear();
        self.scanned_count = 0;
        self.changed_count = 0;
        self.error_count = 0;
        self.elapsed_ms = 0.0;
        self.selected_row = None;
        self.selected_path = None;
        self.user_selected = false;
        self.cancelled = false;
        self.error = None;
        self.status_message = None;
        self.scroll_y = 0.0;
        self.pending_scroll_to = Some(0.0);
        self.pending_keyboard_menu.clear();
        self.clear_preview();
        self.scan = Some(spawn_repo_scan(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.repo_top.clone(),
            frequently_modified_dirs.to_vec(),
        ));
    }

    fn cancel_scan(&mut self) {
        if let Some(handle) = self.scan.take() {
            handle.cancel();
            self.cancelled = true;
            self.pending_restore_path = None;
            self.set_status_message("Cancelled repo scan.");
        }
    }

    fn set_selected_row(&mut self, row: Option<usize>) {
        self.selected_row = row.filter(|&i| i < self.visible_indices.len());
        self.selected_path = self
            .selected_row
            .and_then(|i| self.visible_indices.get(i))
            .and_then(|&proj_idx| self.projects.get(proj_idx))
            .map(|p| p.rel_path.clone());
        self.pending_keyboard_menu.clear();
    }

    fn selected_project(&self) -> Option<&RepoProjectStatus> {
        let vis_idx = self.selected_row?;
        let &proj_idx = self.visible_indices.get(vis_idx)?;
        self.projects.get(proj_idx)
    }

    fn project_at_visible(&self, vis_idx: usize) -> Option<&RepoProjectStatus> {
        let &proj_idx = self.visible_indices.get(vis_idx)?;
        self.projects.get(proj_idx)
    }

    fn matches_filter(&self, project: &RepoProjectStatus, needle: &str) -> bool {
        if !self.show_all_projects && !project.is_changed() && project.error.is_none() {
            return false;
        }
        if needle.is_empty() {
            return true;
        }
        let rel = project.rel_path.to_string_lossy().to_ascii_lowercase();
        if rel.contains(needle) {
            return true;
        }
        project
            .branch
            .as_deref()
            .is_some_and(|b| b.to_ascii_lowercase().contains(needle))
    }

    fn rebuild_visible(&mut self, scroll_mode: RebuildScrollMode) {
        let prev_row = self.selected_row;
        let prev_path = self.selected_path.clone();
        let viewport_anchor = if scroll_mode == RebuildScrollMode::KeepViewport {
            self.last_row_stride
                .filter(|&s| s > 0.0 && self.scroll_y > 0.0 && !self.visible_indices.is_empty())
                .map(|stride| {
                    let top_vis = ((self.scroll_y / stride).floor() as usize)
                        .min(self.visible_indices.len() - 1);
                    let sub_offset = (self.scroll_y - top_vis as f32 * stride).max(0.0);
                    (self.visible_indices[top_vis], sub_offset, stride)
                })
        } else {
            None
        };
        let needle = self.query.trim().to_ascii_lowercase();

        self.visible_indices.clear();
        for (idx, proj) in self.projects.iter().enumerate() {
            if self.matches_filter(proj, &needle) {
                self.visible_indices.push(idx);
            }
        }

        if self.visible_indices.is_empty() {
            self.selected_row = None;
            self.selected_path = None;
            self.pending_keyboard_menu.clear();
            if scroll_mode == RebuildScrollMode::RevealSelected {
                self.scroll_y = 0.0;
                self.pending_scroll_to = Some(0.0);
            }
            return;
        }

        let mut restored = false;
        let mut restored_pending = false;
        if let Some(restore_path) = self.pending_restore_path.clone() {
            if let Some(pos) = self
                .visible_indices
                .iter()
                .position(|&idx| self.projects[idx].rel_path == restore_path)
            {
                self.pending_restore_path = None;
                self.user_selected = true;
                self.set_selected_row(Some(pos));
                restored = true;
                restored_pending = true;
            }
        }

        if !restored {
            if let Some(path) = prev_path.clone() {
                if let Some(pos) = self
                    .visible_indices
                    .iter()
                    .position(|&idx| self.projects[idx].rel_path == path)
                {
                    if Some(pos) != prev_row {
                        self.pending_keyboard_menu.clear();
                    }
                    self.selected_row = Some(pos);
                    self.selected_path = Some(path);
                    restored = true;
                }
            }
        }

        if !restored {
            let fallback = if self.user_selected {
                prev_row
                    .map(|r| r.min(self.visible_indices.len() - 1))
                    .unwrap_or(0)
            } else {
                0
            };
            self.set_selected_row(Some(fallback));
        }

        if scroll_mode == RebuildScrollMode::RevealSelected || restored_pending {
            if let (Some(sel), Some(stride)) = (self.selected_row, self.last_row_stride) {
                if let Some(y) =
                    crate::scroll_row_into_view(sel, self.scroll_y, self.viewport_h, stride)
                {
                    self.scroll_y = y;
                    self.pending_scroll_to = Some(y);
                }
            }
        } else if let Some((anchor_proj, sub_offset, stride)) = viewport_anchor {
            let new_top = self.visible_indices.partition_point(|&i| i < anchor_proj);
            let next_y = (new_top as f32 * stride + sub_offset).max(0.0);
            if (next_y - self.scroll_y).abs() >= 0.5 {
                self.scroll_y = next_y;
                self.pending_scroll_to = Some(next_y);
            }
        }
    }

    fn apply_project_update(&mut self, idx: usize, status: RepoProjectStatus) {
        let Some(slot) = self.projects.get_mut(idx) else {
            return;
        };
        // Ignore stale Phase 1 partial updates once the project has a finalized scan result.
        if slot.scanned && !status.scanned {
            return;
        }
        if slot.scanned {
            self.scanned_count = self.scanned_count.saturating_sub(1);
        }
        if slot.is_changed() {
            self.changed_count = self.changed_count.saturating_sub(1);
        }
        if slot.error.is_some() {
            self.error_count = self.error_count.saturating_sub(1);
        }
        if status.scanned {
            self.scanned_count += 1;
        }
        if status.is_changed() {
            self.changed_count += 1;
        }
        if status.error.is_some() {
            self.error_count += 1;
        }
        *slot = status;
    }

    fn poll_background(&mut self) {
        let mut finished = false;
        let mut events = Vec::new();
        if let Some(handle) = &self.scan {
            loop {
                match handle.rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
        }

        let mut need_rebuild = false;
        for event in events {
            match event {
                RepoScanEvent::ProjectsListed { paths } => {
                    self.projects = paths
                        .into_iter()
                        .map(|rel| RepoProjectStatus::placeholder(&self.repo_top, rel))
                        .collect();
                    self.scanned_count = 0;
                    self.changed_count = 0;
                    self.error_count = 0;
                    need_rebuild = true;
                }
                RepoScanEvent::Batch { updates } => {
                    for (idx, status) in updates {
                        self.apply_project_update(idx, status);
                    }
                    need_rebuild = true;
                }
                RepoScanEvent::Finished { elapsed_ms } => {
                    self.elapsed_ms = elapsed_ms;
                    finished = true;
                }
                RepoScanEvent::Error(err) => {
                    self.error = Some(err);
                    finished = true;
                }
            }
        }

        if need_rebuild {
            self.rebuild_visible(RebuildScrollMode::KeepViewport);
        }
        if finished {
            self.scan = None;
            self.pending_restore_path = None;
        }

        if let Some(handle) = &self.preview_handle {
            match handle.rx.try_recv() {
                Ok(result) => {
                    self.preview_handle = None;
                    if result.generation == self.preview_generation {
                        self.preview_text = result.text;
                        self.preview_galley_cache = None;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.preview_handle = None;
                    // Retain `preview_loaded_key` so subsequent frames do not respawn
                    // the worker in a loop; switching rows or refreshing retries.
                    self.preview_text = "Preview worker terminated unexpectedly.".into();
                    self.preview_galley_cache = None;
                }
            }
        }
    }

    /// Synchronizes the preview worker with the currently selected project,
    /// returning `true` when `self.preview_text` changed in-place.
    fn ensure_preview_for_selection(&mut self, ctx: &egui::Context) -> bool {
        let Some(project) = self.selected_project().cloned() else {
            return self.clear_preview();
        };
        if !project.scanned && self.scan.is_some() {
            let cancelled_preview = self.preview_handle.take().is_some();
            self.preview_loaded_key = None;
            self.preview_debounce = None;
            if self.preview_text != "Scanning project..." {
                self.preview_generation = self.preview_generation.wrapping_add(1);
                self.preview_text = "Scanning project...".into();
                self.preview_galley_cache = None;
                return true;
            }
            if cancelled_preview {
                self.preview_generation = self.preview_generation.wrapping_add(1);
            }
            return false;
        }
        let key: PreviewKey = (
            project.abs_path.clone(),
            project.dirty_files,
            project.head_not_remote,
            project.local_commits,
            project.used_tags_fallback,
            project.scanned,
        );
        if self.preview_loaded_key.as_ref() == Some(&key) {
            self.preview_debounce = None;
            return false;
        }
        // Load immediately on initial selection; debounce rapid navigation so only
        // the settled project spawns git preview commands.
        if self.preview_loaded_key.is_some() {
            let now = Instant::now();
            match &self.preview_debounce {
                Some((pending_key, deadline)) if *pending_key == key => {
                    if now < *deadline {
                        ctx.request_repaint_after(*deadline - now);
                        return false;
                    }
                }
                _ => {
                    self.preview_debounce = Some((key, now + PREVIEW_DEBOUNCE));
                    ctx.request_repaint_after(PREVIEW_DEBOUNCE);
                    return false;
                }
            }
        }
        self.preview_debounce = None;
        self.preview_loaded_key = Some(key);
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview_text = "Loading preview...".into();
        self.preview_galley_cache = None;
        self.preview_handle = Some(spawn_repo_project_preview(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.preview_generation,
            project.abs_path,
            project.head_not_remote,
            project.local_commits,
            project.compare_ref,
            project.used_tags_fallback,
        ));
        true
    }

    /// Draws the toolbar/header chrome and bottom preview placeholder without text
    /// while custom startup fonts are loading, while continuing to poll the scan.
    pub fn show_loading_chrome(&mut self, ui: &mut Ui, palette: &Palette, preview_height: f32) {
        self.poll_background();
        crate::reserve_list_loading_header(ui);

        // Use a dedicated non-resizable loading panel ID so egui's remembered
        // `PanelState` for `preview_panel` is untouched until the real view runs.
        let preview_h = preview_height
            .clamp(MIN_GIT_LOG_PREVIEW_HEIGHT, MAX_GIT_LOG_PREVIEW_HEIGHT)
            .min(crate::max_preview_panel_height(ui));
        TopBottomPanel::bottom(self.id.with("preview_panel_loading"))
            .resizable(false)
            .exact_height(preview_h)
            .frame(egui::Frame::NONE.fill(palette.gutter_bg).inner_margin(6.0))
            .show_inside(ui, |ui| {
                ui.allocate_space(ui.available_size());
            });

        CentralPanel::default()
            .frame(egui::Frame::NONE.fill(palette.editor_bg))
            .show_inside(ui, |_ui| {});
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        tree_font_size: f32,
        font_generation: u64,
        preview_height: &mut f32,
        frequently_modified_dirs: &[String],
        shortcuts_enabled: bool,
    ) -> Option<RepoTopOpenAction> {
        let toast_anchor_rect = ui.available_rect_before_wrap();
        self.poll_background();

        if ui.is_enabled() && shortcuts_enabled {
            crate::context_menu::lock_focus_if_open(ui.ctx(), self.open_context_menu_id);
        } else {
            self.pending_keyboard_menu.clear();
            crate::context_menu::clear_open_context_menu(ui.ctx(), &mut self.open_context_menu_id);
        }

        let popup_open =
            egui::Popup::is_any_open(ui.ctx()) || self.is_context_menu_open();
        let focus_filter =
            shortcuts_enabled && !popup_open && crate::find_shortcut_pressed(ui);
        let toolbar = self.show_toolbar(ui, palette, focus_filter);

        if toolbar.cancel {
            self.cancel_scan();
        } else if toolbar.refresh
            || (shortcuts_enabled && !popup_open && crate::refresh_shortcut_pressed(ui))
        {
            self.refresh(ui.ctx(), frequently_modified_dirs);
        } else if toolbar.refilter {
            self.rebuild_visible(RebuildScrollMode::RevealSelected);
        }

        // Sync preview after toolbar filter/toggle updates so the preview pane never
        // renders stale content for a project that was just filtered out.
        self.ensure_preview_for_selection(ui.ctx());

        if let Some(err) = &self.error {
            self.non_list_had_focus = false;
            self.pending_keyboard_menu.clear();
            crate::context_menu::clear_open_context_menu(ui.ctx(), &mut self.open_context_menu_id);
            ui.colored_label(palette.status_error, err);
            self.show_toast(ui, toast_anchor_rect, palette);
            return None;
        }

        let metrics = tree_font_metrics(ui, tree_font_size);

        // Resizable bottom preview pane sharing the persisted preview height setting.
        let clamped_default =
            preview_height.clamp(MIN_GIT_LOG_PREVIEW_HEIGHT, MAX_GIT_LOG_PREVIEW_HEIGHT);
        let panel_resp = TopBottomPanel::bottom(self.id.with("preview_panel"))
            .resizable(true)
            .default_height(clamped_default)
            .min_height(MIN_GIT_LOG_PREVIEW_HEIGHT)
            .max_height(crate::max_preview_panel_height(ui))
            .frame(egui::Frame::NONE.fill(palette.gutter_bg).inner_margin(6.0))
            .show_inside(ui, |ui| {
                self.show_preview_pane(ui, palette, &metrics, font_generation);
            });
        if !ui.ctx().input(|i| i.pointer.any_down()) {
            let actual_h = panel_resp
                .response
                .rect
                .height()
                .clamp(MIN_GIT_LOG_PREVIEW_HEIGHT, MAX_GIT_LOG_PREVIEW_HEIGHT);
            if actual_h.is_finite() && (actual_h - *preview_height).abs() >= 1.0 {
                *preview_height = actual_h;
            }
        }

        let list_focus_id = self.list_focus_id();
        let focused_now = ui.ctx().memory(|m| m.focused());
        let blurred_other_widget = self.non_list_had_focus && focused_now.is_none();
        let focus_on_list = focused_now.is_none_or(|id| id == list_focus_id);
        let keys_active = ui.is_enabled()
            && shortcuts_enabled
            && !toolbar.filter_focused
            && !toolbar.control_focused
            && focus_on_list
            && !popup_open;
        if keys_active {
            // Focus the project list when no other control holds focus, locking
            // arrows and Escape while keeping Tab unlocked so keyboard focus can
            // move across toolbar controls and other widgets.
            ui.ctx().memory_mut(|m| {
                if m.focused().is_none() {
                    m.request_focus(list_focus_id);
                }
                if m.focused() == Some(list_focus_id) {
                    m.set_focus_lock_filter(
                        list_focus_id,
                        EventFilter {
                            tab: false,
                            vertical_arrows: true,
                            horizontal_arrows: true,
                            escape: true,
                        },
                    );
                }
            });
        }
        let has_label_selection = ui
            .ctx()
            .plugin::<egui::text_selection::LabelSelectionState>()
            .lock()
            .has_selection();
        // Suppress Escape on the frame an external widget blurs on Escape or while
        // preview label text is selected so `LabelSelectionState` clears it first.
        let allow_escape = !blurred_other_widget && !has_label_selection;
        if !allow_escape && has_label_selection && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            ui.ctx().request_repaint();
        }
        let trigger = self.show_project_list(ui, palette, &metrics, keys_active, allow_escape);
        let action = self.apply_row_trigger(ui.ctx(), trigger);
        if ui.is_enabled()
            && shortcuts_enabled
            && !self.is_context_menu_open()
            && !egui::Popup::is_any_open(ui.ctx())
            && (toolbar.filter_focused || toolbar.control_focused || popup_open)
            && ui.ctx().memory(|m| m.focused()).is_none()
        {
            // Restore focus to the project list immediately on the frame a toolbar
            // control blurs or a context menu closes, and schedule a repaint so
            // `had_focus_last_frame` enables the arrow-key focus lock before input.
            ui.ctx().memory_mut(|m| m.request_focus(list_focus_id));
            ui.ctx().request_repaint();
        }
        self.non_list_had_focus = ui
            .ctx()
            .memory(|m| m.focused())
            .is_some_and(|id| id != list_focus_id);

        // If list interaction changed selection (or cleared it) after the preview
        // pane already painted this frame, schedule a repaint so the updated text
        // renders immediately.
        if self.ensure_preview_for_selection(ui.ctx()) {
            ui.ctx().request_repaint();
        }
        self.show_toast(ui, toast_anchor_rect, palette);
        action
    }

    fn set_status_message(&mut self, msg: impl Into<String>) {
        self.status_message = Some(msg.into());
        self.status_toast.bump();
    }

    fn show_toast(&mut self, ui: &Ui, anchor_rect: egui::Rect, palette: &Palette) {
        crate::status_ui::show_status_toast(
            ui,
            self.id,
            anchor_rect,
            &mut self.status_message,
            &mut self.status_toast,
            palette,
            false,
        );
    }

    fn show_toolbar(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        focus_filter: bool,
    ) -> ToolbarOutcome {
        let mut out = ToolbarOutcome::default();
        let summary_text = self.error.is_none().then(|| self.format_summary_text());
        let summary_color = if self.scan.is_some() {
            palette.status_modified
        } else {
            palette.muted
        };
        let trailing_items: Vec<_> = summary_text
            .as_deref()
            .into_iter()
            .map(|text| crate::status_ui::ToolbarStatusItem {
                text,
                color: summary_color,
            })
            .collect();
        let trailing = crate::status_ui::ToolbarTrailing::small(&trailing_items);
        let mut trailing_drawn_inline = false;

        ui.horizontal_wrapped(|ui| {
            if self.scan.is_some() {
                let cancel_resp = ui
                    .button("Cancel")
                    .on_hover_text("Cancel running repo scan (Escape)");
                out.control_focused |= cancel_resp.has_focus() || cancel_resp.lost_focus();
                if cancel_resp.clicked() {
                    out.cancel = true;
                }
                if !self.projects.is_empty() {
                    // Display a non-animated progress bar so software-GL (`llvmpipe`)
                    // sessions only repaint on throttled scan progress updates.
                    let frac = (self.scanned_count as f32 / self.projects.len() as f32)
                        .clamp(0.0, 1.0);
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(72.0)
                            .desired_height(ui.spacing().interact_size.y * 0.65),
                    );
                }
            } else {
                let refresh_resp = ui
                    .button("Refresh")
                    .on_hover_text("Rescan Android repo projects (Ctrl+R / F5)");
                out.control_focused |= refresh_resp.has_focus() || refresh_resp.lost_focus();
                if refresh_resp.clicked() {
                    out.refresh = true;
                }
            }
            ui.separator();
            let all_resp = ui
                .checkbox(&mut self.show_all_projects, "Show all projects")
                .on_hover_text(
                    "Show all Git projects from `repo list`, instead of only projects with dirty files, HEAD not at a remote ref, or scan errors",
                );
            out.control_focused |= all_resp.has_focus() || all_resp.lost_focus();
            out.refilter |= all_resp.changed();
            ui.separator();

            let filter = crate::tree_list::show_filter_text_edit(
                ui,
                self.id.with("filter_input"),
                &mut self.query,
                "Filter projects...",
                "Filter by project path or branch (case-insensitive substring, Ctrl+F)",
                focus_filter,
            );
            out.filter_focused = filter.focused;
            out.refilter |= filter.changed;

            trailing_drawn_inline = trailing.try_show_inline(ui);
        });
        if !trailing_drawn_inline {
            trailing.show_wrapped_row(ui);
        }

        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(self.repo_top.display().to_string())
                    .small()
                    .color(palette.muted),
            );
            ui.separator();
            ui.label(
                RichText::new(
                    "Enter: Open Git log  |  Shift+Enter: Open in background  |  Ctrl+F: Filter  |  Ctrl+R / F5: Refresh",
                )
                .small()
                .color(palette.muted),
            );
        });
        ui.separator();
        out
    }

    fn format_summary_text(&self) -> String {
        let total = self.projects.len();
        let err_suffix = match self.error_count {
            0 => String::new(),
            1 => ", 1 error".into(),
            n => format!(", {n} errors"),
        };
        if self.scan.is_some() {
            if total == 0 {
                "Listing projects...".into()
            } else {
                format!(
                    "Scanning ({}/{total}) - {} changed{err_suffix}",
                    self.scanned_count, self.changed_count
                )
            }
        } else if self.cancelled {
            format!(
                "Cancelled ({}/{total} scanned, {} changed{err_suffix})",
                self.scanned_count, self.changed_count
            )
        } else if self.show_all_projects || !self.query.trim().is_empty() {
            format!(
                "{} shown / {} changed ({total} projects{err_suffix}, {:.1} ms)",
                self.visible_indices.len(),
                self.changed_count,
                self.elapsed_ms
            )
        } else {
            format!(
                "{} changed / {total} projects ({:.1} ms){err_suffix}",
                self.changed_count, self.elapsed_ms
            )
        }
    }

    fn handle_list_shortcuts(
        &mut self,
        ui: &Ui,
        row_stride: f32,
        allow_escape: bool,
    ) -> (Option<f32>, Option<RepoRowTrigger>) {
        let prev_sel = self.selected_row;
        let scroll_to = crate::handle_list_keyboard_nav(
            ui,
            false,
            &mut self.selected_row,
            self.visible_indices.len(),
            self.scroll_y,
            self.viewport_h,
            row_stride,
        );
        if self.selected_row != prev_sel {
            self.pending_restore_path = None;
            self.user_selected = true;
            self.set_selected_row(self.selected_row);
        }

        #[derive(Clone, Copy)]
        enum RepoKey {
            Enter,
            ShiftEnter,
            Escape,
            OpenContextMenu,
        }
        const BINDINGS_WITH_ESC: &[(Modifiers, Key, RepoKey)] = &[
            (Modifiers::NONE, Key::Enter, RepoKey::Enter),
            (Modifiers::SHIFT, Key::Enter, RepoKey::ShiftEnter),
            (Modifiers::NONE, Key::Escape, RepoKey::Escape),
            (Modifiers::NONE, Key::F10, RepoKey::OpenContextMenu),
        ];
        const BINDINGS_NO_ESC: &[(Modifiers, Key, RepoKey)] = &[
            (Modifiers::NONE, Key::Enter, RepoKey::Enter),
            (Modifiers::SHIFT, Key::Enter, RepoKey::ShiftEnter),
            (Modifiers::NONE, Key::F10, RepoKey::OpenContextMenu),
        ];
        let bindings = if allow_escape {
            BINDINGS_WITH_ESC
        } else {
            BINDINGS_NO_ESC
        };
        let mut trigger = None;
        if let Some(action) = ui.input_mut(|i| crate::consume_exact_binding(i, bindings)) {
            match action {
                RepoKey::Enter => {
                    if let Some(idx) = self.selected_row {
                        trigger = Some(RepoRowTrigger::OpenGitLog {
                            idx,
                            background: false,
                        });
                    }
                }
                RepoKey::ShiftEnter => {
                    if let Some(idx) = self.selected_row {
                        trigger = Some(RepoRowTrigger::OpenGitLog {
                            idx,
                            background: true,
                        });
                    }
                }
                RepoKey::Escape => {
                    if self.scan.is_some() {
                        self.cancel_scan();
                    } else if self.status_message.is_some() {
                        self.status_message = None;
                    } else if !self.query.is_empty() {
                        self.query.clear();
                        self.rebuild_visible(RebuildScrollMode::RevealSelected);
                    }
                }
                RepoKey::OpenContextMenu => {
                    if let Some(idx) = self.selected_row {
                        if idx < self.visible_indices.len() {
                            self.pending_keyboard_menu.request(idx);
                        }
                    }
                }
            }
        }
        (scroll_to, trigger)
    }

    fn show_project_list(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        metrics: &TreeFontMetrics,
        keys_active: bool,
        allow_escape: bool,
    ) -> Option<RepoRowTrigger> {
        let mut trigger: Option<RepoRowTrigger> = None;
        let list_focus_id = self.list_focus_id();
        CentralPanel::default()
            .frame(crate::list_above_splitter_frame(ui, palette.editor_bg))
            .show_inside(ui, |ui| {
                let row_height = metrics.row_height;
                let spacing_y = ui.spacing().item_spacing.y;
                let row_stride = row_height + spacing_y;
                let rescaled = crate::rescale_list_scroll(
                    &mut self.scroll_y,
                    &mut self.last_row_stride,
                    row_stride,
                    spacing_y,
                    self.visible_indices.len(),
                    self.viewport_h,
                );

                let mut nav_scroll = None;
                if keys_active {
                    let (scroll_from_nav, key_trigger) =
                        self.handle_list_shortcuts(ui, row_stride, allow_escape);
                    nav_scroll = scroll_from_nav;
                    if let Some(t) = key_trigger {
                        trigger = Some(t);
                    }
                }

                if self.visible_indices.is_empty() {
                    self.pending_keyboard_menu.clear();
                    crate::context_menu::clear_open_context_menu(
                        ui.ctx(),
                        &mut self.open_context_menu_id,
                    );
                    let empty_msg = self.empty_state_message();
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        ui.label(RichText::new(empty_msg).color(palette.muted));
                    });
                    register_list_focus(ui, ui.max_rect(), list_focus_id);
                    return;
                }

                let pending_scroll = self.pending_scroll_to.take();
                let mut scroll_to = nav_scroll.or(rescaled).or(pending_scroll);

                self.pending_keyboard_menu
                    .retain_if(|idx| idx < self.visible_indices.len());
                if let Some(idx) = self.pending_keyboard_menu.row_idx() {
                    if let Some(y) =
                        crate::scroll_row_into_view(idx, self.scroll_y, self.viewport_h, row_stride)
                    {
                        scroll_to = Some(y);
                    }
                }

                let mut scroll = ScrollArea::both()
                    .id_salt(self.id.with("repo_scroll"))
                    .auto_shrink([false, false])
                    // egui's default minimum would make the list overflow a short pane and
                    // cover the splitter below it.
                    .min_scrolled_height(0.0);
                if let Some(y) = scroll_to {
                    scroll = scroll.vertical_scroll_offset(y);
                }

                let mut menu_tracker = crate::context_menu::RowMenuFrameTracker::default();
                let mut pending_kb_menu = self.pending_keyboard_menu;
                let scan_active = self.scan.is_some();
                let out =
                    scroll.show_rows(ui, row_height, self.visible_indices.len(), |ui, range| {
                        for vis_idx in range {
                            let proj = &self.projects[self.visible_indices[vis_idx]];
                            let is_selected = self.selected_row == Some(vis_idx);
                            let open_menu = pending_kb_menu.take_if_matches(vis_idx);
                            let (row_trig, menu_outcome) = paint_repo_row(
                                ui,
                                vis_idx,
                                proj,
                                RepoRowState {
                                    scan_active,
                                    is_selected,
                                    open_context_menu: open_menu,
                                },
                                palette,
                                metrics,
                            );
                            menu_tracker.record(menu_outcome);
                            if let Some(trig) = row_trig {
                                trigger = Some(trig);
                            }
                        }
                    });
                register_list_focus(ui, out.inner_rect, list_focus_id);
                pending_kb_menu.finish_frame(ui.ctx());
                self.pending_keyboard_menu = pending_kb_menu;
                menu_tracker.finish(ui.ctx(), &mut self.open_context_menu_id);
                self.scroll_y = out.state.offset.y;
                self.viewport_h = out.inner_rect.height().max(row_height);
            });
        trigger
    }

    fn empty_state_message(&self) -> String {
        if self.scan.is_some() {
            if self.projects.is_empty() {
                "Listing Android repo projects...".into()
            } else {
                format!(
                    "Scanning projects ({}/{})... Changed projects appear here as they are found.",
                    self.scanned_count,
                    self.projects.len()
                )
            }
        } else if self.cancelled {
            format!(
                "Scan cancelled ({} / {} scanned). Press Ctrl+R / F5 to rescan.",
                self.scanned_count,
                self.projects.len()
            )
        } else if !self.query.trim().is_empty() {
            "No projects match the current filter.".into()
        } else if !self.show_all_projects && !self.projects.is_empty() {
            format!(
                "All {} projects are clean and at a remote ref. Check \"Show all projects\" to list them.",
                self.projects.len()
            )
        } else {
            "No Git projects reported by `repo list -p`.".into()
        }
    }

    fn apply_row_trigger(
        &mut self,
        ctx: &egui::Context,
        trigger: Option<RepoRowTrigger>,
    ) -> Option<RepoTopOpenAction> {
        let trig = trigger?;
        self.pending_restore_path = None;
        self.user_selected = true;
        // Clicking a project row hands keyboard navigation back to the list if a
        // toolbar input or checkbox previously held focus, without cancelling a
        // context menu's focus lock opened by secondary-click in the same frame.
        if !self.is_context_menu_open() {
            let list_focus_id = self.list_focus_id();
            let requested = ctx.memory_mut(|m| {
                if m.focused() != Some(list_focus_id) {
                    m.request_focus(list_focus_id);
                    true
                } else {
                    false
                }
            });
            if requested {
                // Schedule a follow-up pass so `register_list_focus` sees
                // `had_focus_last_frame` and installs the arrow-key focus lock.
                ctx.request_repaint();
            }
        }
        match trig {
            RepoRowTrigger::Select(idx) => {
                self.set_selected_row(Some(idx));
                None
            }
            RepoRowTrigger::OpenGitLog { idx, background } => {
                self.set_selected_row(Some(idx));
                let project = self.project_at_visible(idx)?;
                if !project.abs_path.is_dir() {
                    self.set_status_message(format!(
                        "Project directory does not exist: {}",
                        project.abs_path.display()
                    ));
                    return None;
                }
                Some(RepoTopOpenAction::GitLog {
                    rel_path: project.rel_path.clone(),
                    repo_root: project.abs_path.clone(),
                    background,
                })
            }
            RepoRowTrigger::OpenLocalDiff(idx) => {
                self.set_selected_row(Some(idx));
                let project = self.project_at_visible(idx)?;
                if project.dirty_files == 0 || !project.abs_path.is_dir() {
                    return None;
                }
                Some(RepoTopOpenAction::LocalDiff {
                    rel_path: project.rel_path.clone(),
                    repo_root: project.abs_path.clone(),
                })
            }
            RepoRowTrigger::CopyRelPath(idx) => {
                self.set_selected_row(Some(idx));
                if let Some(project) = self.project_at_visible(idx) {
                    let rel = project.rel_path.display().to_string();
                    ctx.copy_text(rel.clone());
                    self.set_status_message(format!("Copied project path: {rel}"));
                }
                None
            }
            RepoRowTrigger::CopyFullPath(idx) => {
                self.set_selected_row(Some(idx));
                if let Some(project) = self.project_at_visible(idx) {
                    let full =
                        crate::tree_list::full_path_for_copy(&self.repo_top, &project.rel_path);
                    ctx.copy_text(full.clone());
                    self.set_status_message(format!("Copied full path: {full}"));
                }
                None
            }
        }
    }

    fn show_preview_pane(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        metrics: &TreeFontMetrics,
        font_generation: u64,
    ) {
        if let Some(project) = self.selected_project() {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(project.rel_path.display().to_string())
                        .small()
                        .strong()
                        .color(palette.editor_text),
                );
                if let Some(branch) = &project.branch {
                    ui.label(
                        RichText::new(format!("[{branch}]"))
                            .small()
                            .color(palette.status_added),
                    );
                }
                if let Some(err) = &project.error {
                    ui.separator();
                    ui.label(RichText::new(err).small().color(palette.status_error));
                }
            });
            ui.separator();
        }

        let preview_galley = cached_preview_galley(
            ui,
            &mut self.preview_galley_cache,
            self.preview_generation,
            font_generation,
            &self.preview_text,
            &metrics.mono_small,
            palette,
        );
        ScrollArea::both()
            .id_salt(self.id.with("preview_scroll"))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add(Label::new(preview_galley).selectable(true).extend());
            });
    }
}

fn append_span(job: &mut LayoutJob, text: &str, font: &FontId, color: Color32) {
    job.append(
        text,
        0.0,
        TextFormat {
            font_id: font.clone(),
            color,
            ..Default::default()
        },
    );
}

fn truncate_single_line(text: &str, max_chars: usize) -> String {
    let first_line = text.lines().next().unwrap_or(text).trim();
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn build_project_row_layout_job(
    project: &RepoProjectStatus,
    scan_active: bool,
    palette: &Palette,
    metrics: &TreeFontMetrics,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let path_color = if project.is_changed() {
        palette.editor_text
    } else if project.error.is_some() {
        palette.status_error
    } else {
        palette.muted
    };
    append_span(
        &mut job,
        &project.rel_path.display().to_string(),
        &metrics.primary,
        path_color,
    );
    if let Some(branch) = &project.branch {
        append_span(
            &mut job,
            &format!("  [{branch}]"),
            &metrics.secondary,
            palette.status_added,
        );
    }
    if project.dirty_files > 0 {
        append_span(
            &mut job,
            &format!("  ({} dirty)", project.dirty_files),
            &metrics.secondary,
            palette.status_deleted,
        );
    }
    if project.local_commits > 0 {
        append_span(
            &mut job,
            &format!("  (+{} local)", project.local_commits),
            &metrics.secondary,
            palette.status_modified,
        );
    } else if project.head_not_remote {
        append_span(
            &mut job,
            "  (HEAD != remote)",
            &metrics.secondary,
            palette.status_error,
        );
    }
    if let Some(err) = &project.error {
        let short = truncate_single_line(err, MAX_INLINE_ERROR_CHARS);
        append_span(
            &mut job,
            &format!("  [error: {short}]"),
            &metrics.secondary,
            palette.status_deleted,
        );
    } else if !project.scanned {
        let label = if scan_active {
            "  (scanning...)"
        } else if project.is_changed() {
            "  (status not checked)"
        } else {
            "  (not scanned)"
        };
        append_span(&mut job, label, &metrics.secondary, palette.muted);
    } else if !project.is_changed() {
        append_span(&mut job, "  (clean)", &metrics.secondary, palette.muted);
    }
    job
}

fn register_list_focus(ui: &mut Ui, rect: egui::Rect, list_focus_id: Id) {
    // Register `list_focus_id` in egui's `used_ids` every frame so it acts as a
    // Tab focus stop and preserves its arrow-key and Escape `EventFilter`.
    let list_resp = ui.interact(rect, list_focus_id, egui::Sense::focusable_noninteractive());
    // Repaint when focus enters, leaves, or receives Tab so `set_focus_lock_filter`
    // and wrap-around Tab transitions settle immediately on the next pass.
    if list_resp.gained_focus()
        || list_resp.lost_focus()
        || (list_resp.has_focus() && ui.input(|i| i.key_pressed(Key::Tab)))
    {
        ui.ctx().request_repaint();
    }
}

fn paint_repo_row(
    ui: &mut Ui,
    vis_idx: usize,
    project: &RepoProjectStatus,
    state: RepoRowState,
    palette: &Palette,
    metrics: &TreeFontMetrics,
) -> (Option<RepoRowTrigger>, crate::context_menu::ContextMenuOutcome) {
    let job = build_project_row_layout_job(project, state.scan_active, palette, metrics);
    let galley = ui.painter().layout_job(job);
    let desired_w = (galley.size().x + 16.0).max(ui.available_width());
    let row_id = ui.id().with(("repo_project", &project.rel_path));
    let (rect, resp) =
        crate::tree_list::allocate_row_with_id(ui, vec2(desired_w, metrics.row_height), row_id);

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if state.is_selected {
            painter.rect_filled(rect, 2.0, palette.selection_bg);
        } else if resp.hovered() {
            painter.rect_filled(rect, 2.0, palette.active_line_tint);
        }
        let text_pos = egui::pos2(
            rect.min.x + 8.0,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, galley, palette.editor_text);
    }

    let mut trigger = if resp.double_clicked_by(egui::PointerButton::Primary) {
        let mods = crate::tree_list::pointer_click_modifiers(ui, egui::PointerButton::Primary);
        if !mods.ctrl && !mods.command && !mods.alt {
            Some(RepoRowTrigger::OpenGitLog {
                idx: vis_idx,
                background: mods.shift,
            })
        } else {
            None
        }
    } else if resp.clicked_by(egui::PointerButton::Primary) || resp.secondary_clicked() {
        Some(RepoRowTrigger::Select(vis_idx))
    } else {
        None
    };

    let open_at = state
        .open_context_menu
        .then(|| crate::context_menu::row_menu_anchor(ui, rect, 24.0));
    let menu_outcome = crate::context_menu::show_context_menu(ui, &resp, open_at, |menu| {
        let can_open_local_diff = project.dirty_files > 0 && project.abs_path.is_dir();
        if menu.add_button(
            true,
            Button::new("Open Git Log").shortcut_text("Enter"),
            None,
            None,
        ) {
            trigger = Some(RepoRowTrigger::OpenGitLog {
                idx: vis_idx,
                background: false,
            });
        }
        if menu.add_button(
            true,
            Button::new("Open Git Log in Background").shortcut_text("Shift+Enter"),
            None,
            None,
        ) {
            trigger = Some(RepoRowTrigger::OpenGitLog {
                idx: vis_idx,
                background: true,
            });
        }
        let local_diff_disabled_reason = if project.scanned {
            "No uncommitted local changes in this project"
        } else if state.scan_active {
            "Still checking working tree status..."
        } else {
            "Working tree status was not checked (refresh to scan)"
        };
        if menu.add_button(
            can_open_local_diff,
            Button::new("Open Local Changes Diff"),
            None,
            Some(local_diff_disabled_reason),
        ) {
            trigger = Some(RepoRowTrigger::OpenLocalDiff(vis_idx));
        }
        menu.separator();
        if menu.button("Copy Project Path") {
            trigger = Some(RepoRowTrigger::CopyRelPath(vis_idx));
        }
        if menu.button("Copy Full Path") {
            trigger = Some(RepoRowTrigger::CopyFullPath(vis_idx));
        }
    });

    (trigger, menu_outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn make_project(
        repo_top: &Path,
        rel: &str,
        branch: Option<&str>,
        dirty_files: usize,
        head_not_remote: bool,
        local_commits: usize,
    ) -> RepoProjectStatus {
        let rel_path = PathBuf::from(rel);
        let abs_path = repo_top.join(&rel_path);
        RepoProjectStatus {
            rel_path,
            abs_path,
            branch: branch.map(str::to_owned),
            dirty_files,
            head_not_remote,
            local_commits,
            compare_ref: None,
            used_tags_fallback: false,
            error: None,
            scanned: true,
        }
    }

    fn test_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        ctx
    }

    fn run_frame(
        ctx: &egui::Context,
        tab: &mut RepoTopTab,
        input: egui::RawInput,
    ) -> Option<RepoTopOpenAction> {
        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let mut preview_h = 200.0;
        let mut action = None;
        let _ = ctx.run(input, |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                action = tab.show(ui, &palette, 13.0, 0, &mut preview_h, &[], true);
            });
        });
        action
    }

    #[test]
    fn filters_changed_by_default_toggles_show_all_and_preserves_alphabetical_order() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        for p in ["art", "build/make", "cts", "frameworks/base"] {
            std::fs::create_dir_all(top.join(p)).unwrap();
        }
        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![
                PathBuf::from("art"),
                PathBuf::from("build/make"),
                PathBuf::from("cts"),
                PathBuf::from("frameworks/base"),
            ],
        })
        .unwrap();
        tx.send(RepoScanEvent::Batch {
            updates: vec![
                (0, make_project(top, "art", None, 0, false, 0)),
                (1, make_project(top, "build/make", Some("topic"), 0, true, 2)),
                (2, make_project(top, "cts", None, 0, false, 0)),
                (3, make_project(top, "frameworks/base", Some("main"), 3, false, 0)),
            ],
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 42.0 }).unwrap();

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(1, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());

        // Default mode shows only changed projects in alphabetical order.
        let visible_paths = |tab: &RepoTopTab| -> Vec<PathBuf> {
            tab.visible_indices
                .iter()
                .map(|&i| tab.projects[i].rel_path.clone())
                .collect()
        };
        assert!(!tab.show_all_projects);
        assert_eq!(
            visible_paths(&tab),
            vec![PathBuf::from("build/make"), PathBuf::from("frameworks/base")]
        );
        assert_eq!(tab.selected_row, Some(0));
        assert_eq!(tab.selected_path, Some(PathBuf::from("build/make")));

        // Checking "Show all projects" displays every project alphabetically while preserving selection.
        tab.show_all_projects = true;
        tab.rebuild_visible(RebuildScrollMode::RevealSelected);
        assert_eq!(
            visible_paths(&tab),
            vec![
                PathBuf::from("art"),
                PathBuf::from("build/make"),
                PathBuf::from("cts"),
                PathBuf::from("frameworks/base"),
            ]
        );
        assert_eq!(tab.selected_row, Some(1));
        assert_eq!(tab.selected_path, Some(PathBuf::from("build/make")));

        // Substring query filters by project path or branch name.
        tab.query = "topic".into();
        tab.rebuild_visible(RebuildScrollMode::RevealSelected);
        assert_eq!(visible_paths(&tab), vec![PathBuf::from("build/make")]);
        tab.query = "frame".into();
        tab.rebuild_visible(RebuildScrollMode::RevealSelected);
        assert_eq!(visible_paths(&tab), vec![PathBuf::from("frameworks/base")]);
    }

    #[test]
    fn keyboard_navigation_enter_and_shift_enter_open_git_log() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("build/soong")).unwrap();
        std::fs::create_dir_all(top.join("frameworks/base")).unwrap();

        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("build/soong"), PathBuf::from("frameworks/base")],
        })
        .unwrap();
        tx.send(RepoScanEvent::Batch {
            updates: vec![
                (0, make_project(top, "build/soong", None, 1, false, 0)),
                (1, make_project(top, "frameworks/base", None, 0, true, 1)),
            ],
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 10.0 }).unwrap();

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(2, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        // Let the scheduled repaint settle `list_focus_id`'s focus lock filter before
        // sending `ArrowDown`.
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        assert_eq!(tab.selected_row, Some(0));

        // ArrowDown moves selection to `frameworks/base`.
        let down = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::ArrowDown,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        assert_eq!(run_frame(&ctx, &mut tab, down), None);
        assert_eq!(tab.selected_row, Some(1));
        assert_eq!(tab.selected_path, Some(PathBuf::from("frameworks/base")));

        // Enter opens GitLog in foreground.
        let enter = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        assert_eq!(
            run_frame(&ctx, &mut tab, enter),
            Some(RepoTopOpenAction::GitLog {
                rel_path: PathBuf::from("frameworks/base"),
                repo_root: top.join("frameworks/base"),
                background: false,
            })
        );

        // Shift+Enter opens GitLog in background.
        let shift_enter = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::SHIFT,
            }],
            ..Default::default()
        };
        assert_eq!(
            run_frame(&ctx, &mut tab, shift_enter),
            Some(RepoTopOpenAction::GitLog {
                rel_path: PathBuf::from("frameworks/base"),
                repo_root: top.join("frameworks/base"),
                background: true,
            })
        );
    }

    #[test]
    fn incremental_batch_inserts_earlier_project_without_losing_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("art")).unwrap();
        std::fs::create_dir_all(top.join("cts")).unwrap();

        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("art"), PathBuf::from("cts")],
        })
        .unwrap();
        // `cts` completes first and gets selected.
        tx.send(RepoScanEvent::Batch {
            updates: vec![(1, make_project(top, "cts", None, 2, false, 0))],
        })
        .unwrap();

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(3, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        // Let the scheduled repaint settle `list_focus_id`'s focus lock filter before
        // sending `ArrowDown`.
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        assert_eq!(tab.selected_row, Some(0));
        assert_eq!(tab.selected_path, Some(PathBuf::from("cts")));

        // `art` completes later and is inserted ahead of `cts`; selection stays on `cts`.
        tx.send(RepoScanEvent::Batch {
            updates: vec![(0, make_project(top, "art", None, 0, true, 1))],
        })
        .unwrap();
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        assert_eq!(tab.visible_indices, vec![0, 1]);
        assert_eq!(tab.selected_row, Some(1));
        assert_eq!(tab.selected_path, Some(PathBuf::from("cts")));
    }

    #[test]
    fn f10_opens_context_menu_and_triggers_open_local_diff() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("frameworks/base")).unwrap();

        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("frameworks/base")],
        })
        .unwrap();
        tx.send(RepoScanEvent::Batch {
            updates: vec![(0, make_project(top, "frameworks/base", None, 2, false, 0))],
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 5.0 }).unwrap();

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(4, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());

        // Press F10 to open context menu on selected project.
        let f10 = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::F10,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = run_frame(&ctx, &mut tab, f10);
        assert!(tab.is_context_menu_open());

        // Navigate down twice to "Open Local Changes Diff" and press Enter.
        for key in [Key::ArrowDown, Key::ArrowDown] {
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            };
            let _ = run_frame(&ctx, &mut tab, input);
        }
        let activate = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        assert_eq!(
            run_frame(&ctx, &mut tab, activate),
            Some(RepoTopOpenAction::LocalDiff {
                rel_path: PathBuf::from("frameworks/base"),
                repo_root: top.join("frameworks/base"),
            })
        );
    }

    #[test]
    fn errored_projects_are_visible_by_default_and_not_reported_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("clean_proj"), PathBuf::from("missing_proj")],
        })
        .unwrap();
        tx.send(RepoScanEvent::Batch {
            updates: vec![
                (0, make_project(top, "clean_proj", None, 0, false, 0)),
                (
                    1,
                    RepoProjectStatus {
                        rel_path: PathBuf::from("missing_proj"),
                        abs_path: top.join("missing_proj"),
                        branch: None,
                        dirty_files: 0,
                        head_not_remote: false,
                        local_commits: 0,
                        compare_ref: None,
                        used_tags_fallback: false,
                        error: Some("Directory missing".into()),
                        scanned: true,
                    },
                ),
            ],
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 3.0 }).unwrap();

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(5, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());

        assert_eq!(tab.error_count, 1);
        assert_eq!(tab.visible_indices, vec![1]);
        assert_eq!(tab.selected_path, Some(PathBuf::from("missing_proj")));
    }

    #[test]
    fn streaming_batch_anchors_scroll_offset_when_inserting_above_viewport() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        let paths: Vec<PathBuf> = (0..6).map(|i| PathBuf::from(format!("proj_{i}"))).collect();
        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed { paths }).unwrap();
        // Initially projects 3, 4, 5 are visible; scroll offset starts at visible row 1 (`proj_4`).
        tx.send(RepoScanEvent::Batch {
            updates: vec![
                (3, make_project(top, "proj_3", None, 1, false, 0)),
                (4, make_project(top, "proj_4", None, 1, false, 0)),
                (5, make_project(top, "proj_5", None, 1, false, 0)),
            ],
        })
        .unwrap();

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(6, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        let stride = tab.last_row_stride.expect("row stride must be recorded");
        tab.scroll_y = stride + 3.0; // anchored on visible row 1 (`proj_4`) + 3px sub-offset

        // Streaming batch discovers two changed projects (`proj_0`, `proj_1`) ahead of `proj_4`.
        tx.send(RepoScanEvent::Batch {
            updates: vec![
                (0, make_project(top, "proj_0", None, 1, false, 0)),
                (1, make_project(top, "proj_1", None, 1, false, 0)),
            ],
        })
        .unwrap();
        tab.poll_background();

        assert_eq!(tab.visible_indices, vec![0, 1, 3, 4, 5]);
        // `proj_4` moved from visible index 1 -> 3, so scroll shifts by +2 * stride.
        let expected_y = 3.0 * stride + 3.0;
        assert!((tab.scroll_y - expected_y).abs() < 0.01);
        assert_eq!(tab.pending_scroll_to, Some(expected_y));
    }

    #[test]
    fn empty_filter_clears_preview_and_escape_follows_priority_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("cts")).unwrap();

        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("cts")],
        })
        .unwrap();
        tx.send(RepoScanEvent::Batch {
            updates: vec![(0, make_project(top, "cts", None, 1, false, 0))],
        })
        .unwrap();
        // Keep `tx` alive so scan stays active for Escape step 1.

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(7, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        assert!(!tab.preview_text.is_empty());

        // Filtering to an unmatched query clears preview immediately on the next frame.
        tab.query = "nonexistent_xyz".into();
        tab.rebuild_visible(RebuildScrollMode::RevealSelected);
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        assert!(tab.visible_indices.is_empty());
        assert!(tab.preview_text.is_empty());

        let esc = || egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };

        // 1st Escape cancels running scan (sets status_message, keeps query intact).
        assert!(tab.scan.is_some());
        assert_eq!(tab.format_summary_text(), "Scanning (1/1) - 1 changed");
        let _ = run_frame(&ctx, &mut tab, esc());
        assert!(tab.scan.is_none());
        assert!(tab.cancelled);
        assert!(tab.status_message.is_some());
        assert_eq!(tab.query, "nonexistent_xyz");

        // 2nd Escape clears status_message while keeping query intact.
        let _ = run_frame(&ctx, &mut tab, esc());
        assert!(tab.status_message.is_none());
        assert_eq!(tab.query, "nonexistent_xyz");

        // 3rd Escape clears query and restores visible project.
        let _ = run_frame(&ctx, &mut tab, esc());
        assert!(tab.query.is_empty());
        assert_eq!(tab.visible_indices, vec![0]);
        drop(tx);
    }

    #[test]
    fn double_refresh_preserves_pending_restore_path_and_right_click_keeps_menu_focus() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("art")).unwrap();
        std::fs::create_dir_all(top.join("cts")).unwrap();

        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("art"), PathBuf::from("cts")],
        })
        .unwrap();
        tx.send(RepoScanEvent::Batch {
            updates: vec![
                (0, make_project(top, "art", None, 1, false, 0)),
                (1, make_project(top, "cts", None, 1, false, 0)),
            ],
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 4.0 }).unwrap();

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(8, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());

        // Select `cts` then verify rapid double-refresh preserves `pending_restore_path`.
        tab.set_selected_row(Some(1));
        assert_eq!(tab.selected_path, Some(PathBuf::from("cts")));
        tab.refresh(&ctx, &[]);
        assert_eq!(tab.pending_restore_path, Some(PathBuf::from("cts")));
        tab.refresh(&ctx, &[]);
        assert_eq!(
            tab.pending_restore_path,
            Some(PathBuf::from("cts")),
            "second refresh before rows reload must preserve pending_restore_path"
        );
        // Cancel spawned real-repo scan immediately and inject deterministic data again.
        tab.scan = None;
        let (tx2, rx2) = mpsc::channel();
        tx2.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("art"), PathBuf::from("cts")],
        })
        .unwrap();
        tx2.send(RepoScanEvent::Batch {
            updates: vec![
                (0, make_project(top, "art", None, 1, false, 0)),
                (1, make_project(top, "cts", None, 1, false, 0)),
            ],
        })
        .unwrap();
        tx2.send(RepoScanEvent::Finished { elapsed_ms: 4.0 }).unwrap();
        tab.scan = Some(RepoScanHandle::from_rx(rx2));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        assert_eq!(tab.selected_path, Some(PathBuf::from("cts")));

        // Verify right-click opening a context menu does not surrender its focus lock.
        let fake_menu_id = Id::new("test_row_menu");
        ctx.memory_mut(|m| m.request_focus(fake_menu_id));
        tab.open_context_menu_id = Some(fake_menu_id);
        let _ = tab.apply_row_trigger(&ctx, Some(RepoRowTrigger::Select(0)));
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(fake_menu_id),
            "secondary-click Select must preserve the newly opened context menu's focus lock"
        );
    }

    #[test]
    fn preview_splitter_is_draggable_when_project_list_scrolls_horizontally() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        let paths: Vec<String> = (0..60)
            .map(|i| format!("project{i:02}/{}", "wide/".repeat(30)))
            .collect();
        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: paths.iter().map(PathBuf::from).collect(),
        })
        .unwrap();
        tx.send(RepoScanEvent::Batch {
            updates: paths
                .iter()
                .enumerate()
                .map(|(i, p)| (i, make_project(top, p, Some("topic"), 1, false, 0)))
                .collect(),
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 1.0 }).unwrap();

        let ctx = test_ctx();
        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let mut tab = RepoTopTab::new_with_scan(1, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let panel_id = tab.id.with("preview_panel");
        let mut preview_h = 200.0;
        crate::tree_list::test_support::assert_splitter_and_scroll_bar_draggable(
            &ctx,
            panel_id,
            // The preview pane shows the path of the selected (first) project as well.
            "project01",
            |input| {
                ctx.run(input, |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        tab.show(ui, &palette, 13.0, 0, &mut preview_h, &[], true);
                    });
                })
            },
        );

        // The list keeps its minimum height, less the margin reserved for grabbing the splitter,
        // both after dragging the splitter to the top and when the window gets shorter.
        let min_viewport_h = 32.0 - ctx.style().interaction.resize_grab_radius_side;
        assert!((tab.viewport_h - min_viewport_h).abs() <= 1.0, "{}", tab.viewport_h);
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 170.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, &palette, 13.0, 0, &mut preview_h, &[], true);
                });
            });
        }
        assert!((tab.viewport_h - min_viewport_h).abs() <= 1.0, "{}", tab.viewport_h);
    }

    #[test]
    fn partial_head_not_remote_update_shows_row_early_then_fills_dirty_count() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        let (tx, rx) = mpsc::channel();
        let mut tab = RepoTopTab::new_with_scan(9, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let ctx = test_ctx();
        let palette = Palette::dark();

        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("frameworks/base")],
        })
        .unwrap();

        // Phase 1: diverged HEAD reported before `git status` finishes.
        let mut partial = make_project(top, "frameworks/base", Some("topic"), 0, true, 1);
        partial.scanned = false;
        let stale_partial = partial.clone();
        tx.send(RepoScanEvent::Batch {
            updates: vec![(0, partial)],
        })
        .unwrap();
        let mut preview_h = 180.0;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &palette, 13.0, 0, &mut preview_h, &[], true);
                let metrics = tree_font_metrics(ui, 13.0);
                let text = build_project_row_layout_job(&tab.projects[0], true, &palette, &metrics).text;
                assert!(text.contains("[topic]"), "{text}");
                assert!(text.contains("(+1 local)"), "{text}");
                assert!(text.contains("(scanning...)"), "{text}");
            });
        });
        assert_eq!(tab.visible_indices, vec![0]);
        assert_eq!(tab.scanned_count, 0);
        assert_eq!(tab.changed_count, 1);
        assert_eq!(tab.preview_text, "Scanning project...");
        let gen_after_first = tab.preview_generation;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &palette, 13.0, 0, &mut preview_h, &[], true);
            });
        });
        assert_eq!(tab.preview_generation, gen_after_first);

        // Inactive scan shows `(status not checked)` for partial changed rows and
        // `(not scanned)` for unchanged placeholders.
        let placeholder = RepoProjectStatus::placeholder(top, PathBuf::from("art"));
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                let metrics = tree_font_metrics(ui, 13.0);
                let cancelled_text =
                    build_project_row_layout_job(&tab.projects[0], false, &palette, &metrics).text;
                assert!(cancelled_text.contains("(status not checked)"), "{cancelled_text}");
                assert!(!cancelled_text.contains("(scanning...)"), "{cancelled_text}");
                let placeholder_text =
                    build_project_row_layout_job(&placeholder, false, &palette, &metrics).text;
                assert!(placeholder_text.contains("(not scanned)"), "{placeholder_text}");
            });
        });

        // Phase 2: final update populates `dirty_files` without double-counting `changed_count`.
        let final_proj = make_project(top, "frameworks/base", Some("topic"), 2, true, 1);
        tx.send(RepoScanEvent::Batch {
            updates: vec![(0, final_proj)],
        })
        .unwrap();
        // A stale `scanned == false` update arriving after `scanned == true` is ignored.
        tx.send(RepoScanEvent::Batch {
            updates: vec![(0, stale_partial)],
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 42.0 }).unwrap();
        tab.poll_background();
        assert_eq!(tab.visible_indices, vec![0]);
        assert_eq!(tab.scanned_count, 1);
        assert_eq!(tab.changed_count, 1);
        assert_eq!(tab.projects[0].dirty_files, 2);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                let metrics = tree_font_metrics(ui, 13.0);
                let text = build_project_row_layout_job(&tab.projects[0], false, &palette, &metrics).text;
                assert!(text.contains("(2 dirty)"), "{text}");
                assert!(text.contains("(+1 local)"), "{text}");
                assert!(!text.contains("(scanning...)"), "{text}");
            });
        });
    }

    #[test]
    fn disconnected_preview_worker_shows_error_without_respawn_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("art")).unwrap();
        std::fs::create_dir_all(top.join("cts")).unwrap();

        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("art"), PathBuf::from("cts")],
        })
        .unwrap();
        tx.send(RepoScanEvent::Batch {
            updates: vec![
                (0, make_project(top, "art", None, 1, false, 0)),
                (1, make_project(top, "cts", None, 1, false, 0)),
            ],
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 2.0 }).unwrap();

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(10, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        let loaded_key = tab.preview_loaded_key.clone();
        assert!(loaded_key.is_some());

        let (ptx, prx) = mpsc::channel();
        tab.preview_handle = Some(RepoPreviewHandle::from_rx(prx));
        drop(ptx);

        tab.poll_background();
        assert!(tab.preview_handle.is_none());
        assert_eq!(tab.preview_text, "Preview worker terminated unexpectedly.");
        assert!(tab.preview_galley_cache.is_none());
        assert_eq!(tab.preview_loaded_key, loaded_key);

        // Staying on the same row must not respawn a preview worker in a loop.
        assert!(!tab.ensure_preview_for_selection(&ctx));
        assert!(tab.preview_handle.is_none());

        // Switching to another row and expiring its debounce schedules a fresh worker.
        tab.set_selected_row(Some(1));
        assert!(!tab.ensure_preview_for_selection(&ctx));
        let (pending_key, _) = tab.preview_debounce.clone().expect("debounce armed");
        let expired = Instant::now()
            .checked_sub(PREVIEW_DEBOUNCE + Duration::from_millis(10))
            .unwrap_or_else(Instant::now);
        tab.preview_debounce = Some((pending_key, expired));
        assert!(tab.ensure_preview_for_selection(&ctx));
        assert!(tab.preview_handle.is_some());
        assert_eq!(tab.preview_text, "Loading preview...");
        tab.preview_handle = None;
    }

    #[test]
    fn list_focus_locks_navigation_keys_allows_tab_and_ignores_keys_when_unfocused() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("art")).unwrap();
        std::fs::create_dir_all(top.join("cts")).unwrap();

        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("art"), PathBuf::from("cts")],
        })
        .unwrap();
        tx.send(RepoScanEvent::Batch {
            updates: vec![
                (0, make_project(top, "art", None, 1, false, 0)),
                (1, make_project(top, "cts", None, 1, false, 0)),
            ],
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 2.0 }).unwrap();

        let key_evt = |key: Key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let key_input = |key: Key| egui::RawInput {
            events: vec![key_evt(key)],
            ..Default::default()
        };

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(11, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        let list_focus_id = tab.list_focus_id();
        assert_eq!(ctx.memory(|m| m.focused()), Some(list_focus_id));

        // Arrows and Escape keep focus locked on the project list.
        let _ = run_frame(&ctx, &mut tab, key_input(Key::ArrowDown));
        assert_eq!(tab.selected_row, Some(1));
        assert_eq!(ctx.memory(|m| m.focused()), Some(list_focus_id));
        let _ = run_frame(&ctx, &mut tab, key_input(Key::ArrowRight));
        assert_eq!(ctx.memory(|m| m.focused()), Some(list_focus_id));
        let _ = run_frame(&ctx, &mut tab, key_input(Key::Escape));
        assert_eq!(ctx.memory(|m| m.focused()), Some(list_focus_id));

        // Tab stays unlocked and moves focus off the project list on the follow-up pass.
        let _ = run_frame(&ctx, &mut tab, key_input(Key::Tab));
        let _ = run_frame(&ctx, &mut tab, egui::RawInput::default());
        let focused = ctx.memory(|m| m.focused());
        assert!(
            focused.is_some() && focused != Some(list_focus_id),
            "expected Tab to leave list_focus_id, got {focused:?}"
        );

        // When an external widget holds focus, navigation and Enter do not target the list.
        let mut run_with_external = |events: Vec<egui::Event>| -> Option<RepoTopOpenAction> {
            let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
            let mut preview_h = 200.0;
            let mut action = None;
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                TopBottomPanel::top("ext_top").show(ctx, |ui| {
                    let resp = ui.button("External");
                    ctx.memory_mut(|m| m.request_focus(resp.id));
                });
                CentralPanel::default().show(ctx, |ui| {
                    action = tab.show(ui, &palette, 13.0, 0, &mut preview_h, &[], true);
                });
            });
            action
        };
        let _ = run_with_external(vec![]);
        assert_eq!(run_with_external(vec![key_evt(Key::ArrowUp)]), None);
        assert_eq!(run_with_external(vec![key_evt(Key::Enter)]), None);
        assert_eq!(tab.selected_row, Some(1));
    }

    #[test]
    fn repo_toolbar_summary_wraps_and_toast_never_overlaps_controls() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path();
        let (tx, rx) = mpsc::channel();
        tx.send(RepoScanEvent::ProjectsListed {
            paths: vec![PathBuf::from("frameworks/base"), PathBuf::from("art")],
        })
        .unwrap();
        tx.send(RepoScanEvent::Finished { elapsed_ms: 4.5 })
            .unwrap();
        drop(tx);

        let ctx = test_ctx();
        let mut tab = RepoTopTab::new_with_scan(12, top.to_path_buf(), RepoScanHandle::from_rx(rx));
        tab.poll_background();
        tab.set_status_message("Copied project path: frameworks/base");
        let palette = Palette::for_theme(crate::theme::ThemeId::Light);

        let mut saw_inline = false;
        let mut saw_wrapped = false;
        for width_i in (320..=1100).step_by(30) {
            let width = width_i as f32;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(width, 500.0),
                )),
                time: Some(1.0),
                ..Default::default()
            };
            let out = crate::status_ui::run_with_toast_pass(
                &ctx,
                input,
                || true,
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let anchor = ui.available_rect_before_wrap();
                        let _ = tab.show_toolbar(ui, &palette, false);
                        tab.show_toast(ui, anchor, &palette);
                    });
                },
            );
            let texts = crate::status_ui::collect_rendered_text_rects(&out.shapes);
            crate::status_ui::assert_no_text_overlap_or_overflow(&texts, width, "repo_toolbar");
            assert!(
                texts
                    .iter()
                    .any(|(t, _)| t.contains("Copied project path: frameworks/base")),
                "width={width}: expected toast text"
            );
            let show_all_rect = texts
                .iter()
                .find(|(t, _)| t == "Show all projects")
                .map(|(_, r)| *r)
                .unwrap();
            let summary_rect = texts
                .iter()
                .find(|(t, _)| t.contains("4.5 ms"))
                .map(|(_, r)| *r)
                .unwrap();
            if (summary_rect.center().y - show_all_rect.center().y).abs() < 4.0 {
                saw_inline = true;
            } else {
                saw_wrapped = true;
            }
        }
        assert!(
            saw_inline && saw_wrapped,
            "expected both inline and wrapped layouts: inline={saw_inline}, wrapped={saw_wrapped}"
        );
    }
}
