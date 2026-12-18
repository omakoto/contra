use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui::{
    self, text::LayoutJob, vec2, Align, CentralPanel, Color32, EventFilter, FontId, Id, Key,
    Label, Layout, Modifiers, RichText, ScrollArea, Sense, Stroke, TextFormat, TopBottomPanel, Ui,
    Window,
};

use crate::fonts::{tree_font_metrics, TreeFontMetrics};
use crate::git_log::{
    build_all_submodules_diff_request, build_diff_request_for_targets, build_header_rows,
    spawn_git_log_preview, spawn_git_log_stream, DiffTarget, GitLogEvent, GitLogPreviewResult,
    GitLogRow, GitLogStreamHandle, SubmoduleInfo,
};
use crate::git_vcs::GitDiffRequest;
use crate::theme::{Palette, ThemeId};

pub struct GitLogOpenDiff {
    pub request: GitDiffRequest,
}

struct SubmodulePickerState {
    selected: usize,
}

enum RowTrigger {
    Select(usize),
    Activate(usize),
}

pub struct GitLogTab {
    id: Id,
    title: String,
    repo_root: PathBuf,
    subdir: Option<PathBuf>,
    rows: Vec<GitLogRow>,
    header_count: usize,
    upstream_bases: HashSet<String>,
    submodules: Vec<SubmoduleInfo>,
    commit_count: usize,
    elapsed_ms: f32,
    selected_row: Option<usize>,
    selected_key: Option<String>,
    pending_restore_key: Option<String>,
    base_target: Option<DiffTarget>,
    error: Option<String>,
    status_message: Option<String>,
    load_handle: Option<GitLogStreamHandle>,
    preview_generation: u64,
    preview_loaded_key: Option<String>,
    preview_text: String,
    preview_job_cache: Option<((u64, ThemeId, u32), LayoutJob)>,
    preview_rx: Option<Receiver<GitLogPreviewResult>>,
    scroll_y: f32,
    pending_scroll_to: Option<f32>,
    viewport_h: f32,
    last_row_stride: Option<f32>,
    submodule_picker: Option<SubmodulePickerState>,
    repo_changed: bool,
}

fn format_tab_title(repo_root: &Path, subdir: Option<&Path>) -> String {
    let base = crate::path_display_name(repo_root);
    match subdir {
        Some(sub) if !sub.as_os_str().is_empty() && sub != Path::new(".") => {
            format!("log: {base}/{}", sub.display())
        }
        _ => format!("log: {base}"),
    }
}

impl GitLogTab {
    pub fn new(
        ctx: &egui::Context,
        id_seed: u64,
        repo_root: PathBuf,
        subdir: Option<PathBuf>,
    ) -> Self {
        let load_handle = spawn_git_log_stream(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            repo_root.clone(),
            subdir.clone(),
        );
        Self::new_with_stream(id_seed, repo_root, subdir, load_handle)
    }

    pub fn new_with_stream(
        id_seed: u64,
        repo_root: PathBuf,
        subdir: Option<PathBuf>,
        load_handle: GitLogStreamHandle,
    ) -> Self {
        let title = format_tab_title(&repo_root, subdir.as_deref());
        Self {
            id: Id::new(("git_log_tab", id_seed)),
            title,
            repo_root,
            subdir,
            rows: Vec::new(),
            header_count: 0,
            upstream_bases: HashSet::new(),
            submodules: Vec::new(),
            commit_count: 0,
            elapsed_ms: 0.0,
            selected_row: None,
            selected_key: None,
            pending_restore_key: None,
            base_target: None,
            error: None,
            status_message: None,
            load_handle: Some(load_handle),
            preview_generation: 0,
            preview_loaded_key: None,
            preview_text: String::new(),
            preview_job_cache: None,
            preview_rx: None,
            scroll_y: 0.0,
            pending_scroll_to: None,
            viewport_h: 300.0,
            last_row_stride: None,
            submodule_picker: None,
            repo_changed: false,
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn has_modal_open(&self) -> bool {
        self.submodule_picker.is_some()
    }

    pub fn take_repo_changed(&mut self) -> bool {
        std::mem::take(&mut self.repo_changed)
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        self.load_handle = None;
        self.pending_restore_key = self.selected_key.clone();
        self.rows.clear();
        self.header_count = 0;
        self.upstream_bases.clear();
        self.submodules.clear();
        self.commit_count = 0;
        self.selected_row = None;
        self.error = None;
        self.status_message = None;
        self.preview_loaded_key = None;
        self.preview_text.clear();
        self.preview_job_cache = None;
        self.preview_rx = None;
        self.pending_scroll_to = None;
        self.load_handle = Some(spawn_git_log_stream(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.repo_root.clone(),
            self.subdir.clone(),
        ));
    }

    fn switch_repo(&mut self, ctx: &egui::Context, new_root: PathBuf) {
        self.load_handle = None;
        self.repo_root = new_root;
        self.subdir = None;
        self.title = format_tab_title(&self.repo_root, None);
        self.rows.clear();
        self.header_count = 0;
        self.upstream_bases.clear();
        self.submodules.clear();
        self.commit_count = 0;
        self.selected_row = None;
        self.selected_key = None;
        self.pending_restore_key = None;
        self.base_target = None;
        self.error = None;
        self.status_message = None;
        self.preview_loaded_key = None;
        self.preview_text.clear();
        self.preview_job_cache = None;
        self.preview_rx = None;
        self.scroll_y = 0.0;
        self.pending_scroll_to = None;
        self.submodule_picker = None;
        self.repo_changed = true;
        self.load_handle = Some(spawn_git_log_stream(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.repo_root.clone(),
            None,
        ));
    }

    fn set_selected_row(&mut self, row: Option<usize>) {
        self.selected_row = row.filter(|&i| i < self.rows.len());
        self.selected_key = self
            .selected_row
            .and_then(|i| self.rows.get(i))
            .map(GitLogRow::stable_key);
    }

    fn poll_background(&mut self) {
        let mut finished = false;
        let mut events = Vec::new();
        if let Some(handle) = &self.load_handle {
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

        for event in events {
            match event {
                GitLogEvent::UpstreamBases(bases) => {
                    self.upstream_bases = bases;
                    for row in &mut self.rows[self.header_count..] {
                        if let GitLogRow::Commit(c) = row {
                            if self.upstream_bases.contains(&c.full_hash) {
                                c.is_upstream_base = true;
                            }
                        }
                    }
                }
                GitLogEvent::Meta {
                    main_dirty,
                    parent_repo,
                    submodules,
                } => {
                    let new_headers = build_header_rows(main_dirty, parent_repo, &submodules);
                    let old_header_count = self.header_count;
                    let new_header_count = new_headers.len();
                    self.rows.splice(0..old_header_count, new_headers);
                    self.header_count = new_header_count;
                    self.submodules = submodules;

                    // Keep the viewport anchored when header rows are inserted above scrolled content.
                    let delta_rows = new_header_count as isize - old_header_count as isize;
                    if delta_rows != 0 && self.scroll_y > 0.0 {
                        if let Some(stride) = self.last_row_stride {
                            let next_y = (self.scroll_y + delta_rows as f32 * stride).max(0.0);
                            self.scroll_y = next_y;
                            self.pending_scroll_to = Some(next_y);
                        }
                    }

                    // Restore a pending post-refresh selection if it landed in the new headers;
                    // otherwise keep the currently selected commit stable across header insertion.
                    if let Some(restore_key) = self.pending_restore_key.clone() {
                        if let Some(pos) = self.rows[..new_header_count]
                            .iter()
                            .position(|r| r.stable_key() == restore_key)
                        {
                            self.pending_restore_key = None;
                            self.set_selected_row(Some(pos));
                        } else if let Some(idx) = self.selected_row {
                            if idx >= old_header_count {
                                self.set_selected_row(Some(idx - old_header_count + new_header_count));
                            }
                        } else if !self.rows.is_empty() {
                            self.set_selected_row(Some(0));
                        }
                    } else if let Some(idx) = self.selected_row {
                        if idx >= old_header_count {
                            let shifted = idx - old_header_count + new_header_count;
                            self.set_selected_row(Some(shifted));
                        } else if let Some(key) = self.selected_key.clone() {
                            let restored = self
                                .rows
                                .iter()
                                .position(|r| r.stable_key() == key)
                                .or_else(|| (!self.rows.is_empty()).then_some(0));
                            self.set_selected_row(restored);
                        }
                    } else if !self.rows.is_empty() {
                        self.set_selected_row(Some(0));
                    }
                }
                GitLogEvent::CommitsBatch(batch) => {
                    let start_idx = self.rows.len();
                    for mut commit in batch {
                        if self.upstream_bases.contains(&commit.full_hash) {
                            commit.is_upstream_base = true;
                        }
                        self.rows.push(GitLogRow::Commit(commit));
                        self.commit_count += 1;
                    }
                    if let Some(restore_key) = self.pending_restore_key.clone() {
                        if let Some(rel) = self.rows[start_idx..]
                            .iter()
                            .position(|r| r.stable_key() == restore_key)
                        {
                            self.pending_restore_key = None;
                            self.set_selected_row(Some(start_idx + rel));
                        } else if self.selected_row.is_none() && !self.rows.is_empty() {
                            self.set_selected_row(Some(0));
                        }
                    } else if self.selected_row.is_none() && !self.rows.is_empty() {
                        self.set_selected_row(Some(0));
                    }
                }
                GitLogEvent::Error(err) => {
                    self.error = Some(err);
                    self.pending_restore_key = None;
                    finished = true;
                }
                GitLogEvent::Done { elapsed_ms } => {
                    self.elapsed_ms = elapsed_ms;
                    self.pending_restore_key = None;
                    finished = true;
                    if let Some(base) = &self.base_target {
                        let still_exists = self
                            .rows
                            .iter()
                            .any(|r| r.diff_target().as_ref() == Some(base));
                        if !still_exists {
                            self.base_target = None;
                        }
                    }
                }
            }
        }

        if finished {
            self.load_handle = None;
        }

        if let Some(rx) = &self.preview_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.preview_rx = None;
                    if result.generation == self.preview_generation {
                        self.preview_text = result.text;
                        self.preview_job_cache = None;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.preview_rx = None;
                }
            }
        }
    }

    fn ensure_preview_for_selection(&mut self, ctx: &egui::Context) {
        let Some(idx) = self.selected_row else {
            self.preview_loaded_key = None;
            self.preview_text.clear();
            self.preview_job_cache = None;
            self.preview_rx = None;
            return;
        };
        let Some(row) = self.rows.get(idx) else {
            return;
        };
        let key = row.stable_key();
        if self.preview_loaded_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.preview_loaded_key = Some(key);
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview_text = "Loading preview...".into();
        self.preview_job_cache = None;
        self.preview_rx = Some(spawn_git_log_preview(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.preview_generation,
            self.repo_root.clone(),
            row.clone(),
            self.submodules.clone(),
        ));
    }

    fn toggle_base_on_selected(&mut self) {
        let Some(idx) = self.selected_row else {
            return;
        };
        let Some(row) = self.rows.get(idx) else {
            return;
        };
        let Some(target) = row.diff_target() else {
            self.status_message = Some(
                "Base selection is only available on commits and [Local changes].".into(),
            );
            return;
        };
        if self.base_target.as_ref() == Some(&target) {
            self.base_target = None;
            self.status_message = Some("Cleared base commit.".into());
        } else {
            let label = target.short_label().to_owned();
            self.base_target = Some(target);
            self.status_message = Some(format!(
                "Base set to {label}. Select another commit and press Enter for inclusive diff."
            ));
        }
    }

    fn activate_row(&mut self, ctx: &egui::Context, idx: usize) -> Option<GitLogOpenDiff> {
        let row = self.rows.get(idx)?.clone();
        match row {
            GitLogRow::SubmodulesMenu => {
                if !self.submodules.is_empty() {
                    self.submodule_picker = Some(SubmodulePickerState { selected: 0 });
                }
                None
            }
            GitLogRow::ParentRepo(parent_dir) => {
                self.switch_repo(ctx, parent_dir);
                None
            }
            GitLogRow::DirtySubmodule(sub) => {
                self.switch_repo(ctx, sub.abs_path);
                None
            }
            GitLogRow::AllSubmodules => {
                let request = build_all_submodules_diff_request(&self.repo_root);
                self.base_target = None;
                Some(GitLogOpenDiff { request })
            }
            GitLogRow::LocalChanges | GitLogRow::Commit(_) => {
                let target = row.diff_target()?;
                let base = self.base_target.take();
                match build_diff_request_for_targets(&self.repo_root, base.as_ref(), &target) {
                    Ok(request) => {
                        self.status_message = None;
                        Some(GitLogOpenDiff { request })
                    }
                    Err(err) => {
                        self.status_message = Some(err);
                        None
                    }
                }
            }
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        tree_font_size: f32,
        shortcuts_enabled: bool,
    ) -> Option<GitLogOpenDiff> {
        self.poll_background();
        self.ensure_preview_for_selection(ui.ctx());

        if shortcuts_enabled && self.submodule_picker.is_none() && crate::refresh_shortcut_pressed(ui)
        {
            self.refresh(ui.ctx());
        }

        self.show_toolbar(ui, palette);

        if let Some(err) = &self.error {
            ui.colored_label(palette.status_error, err);
            return None;
        }

        let metrics = tree_font_metrics(ui, tree_font_size);

        // Resizable bottom preview pane
        TopBottomPanel::bottom(self.id.with("preview_panel"))
            .resizable(true)
            .default_height(210.0)
            .min_height(80.0)
            .frame(egui::Frame::NONE.fill(palette.gutter_bg).inner_margin(6.0))
            .show_inside(ui, |ui| {
                self.show_preview_pane(ui, palette, &metrics);
            });

        let trigger = self.show_commit_list(ui, palette, &metrics, shortcuts_enabled);

        let mut open_diff = None;
        if let Some(trig) = trigger {
            self.pending_restore_key = None;
            match trig {
                RowTrigger::Select(idx) => self.set_selected_row(Some(idx)),
                RowTrigger::Activate(idx) => {
                    self.set_selected_row(Some(idx));
                    open_diff = self.activate_row(ui.ctx(), idx);
                }
            }
        }

        // Refresh preview immediately if selection changed this frame.
        self.ensure_preview_for_selection(ui.ctx());

        open_diff
    }

    fn show_toolbar(&mut self, ui: &mut Ui, palette: &Palette) {
        ui.horizontal(|ui| {
            let is_loading = self.load_handle.is_some();
            if ui
                .button("Refresh")
                .on_hover_text("Reload git log (Ctrl+R / F5)")
                .clicked()
            {
                self.refresh(ui.ctx());
            }
            if is_loading {
                ui.spinner();
            }
            ui.separator();
            let repo_label = match &self.subdir {
                Some(sub) if !sub.as_os_str().is_empty() && sub != Path::new(".") => {
                    format!("{} ({})", self.repo_root.display(), sub.display())
                }
                _ => self.repo_root.display().to_string(),
            };
            ui.label(RichText::new(repo_label).small().color(palette.muted));

            if let Some(base) = self.base_target.clone() {
                ui.separator();
                ui.label(
                    RichText::new(format!("Base: {}", base.short_label()))
                        .strong()
                        .color(palette.status_error),
                );
                if ui
                    .small_button("×")
                    .on_hover_text("Clear base selection (Esc)")
                    .clicked()
                {
                    self.base_target = None;
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.error.is_none() {
                    let count_text = if is_loading {
                        format!("Loading... ({} commits)", self.commit_count)
                    } else {
                        format!("{} commits ({:.1} ms)", self.commit_count, self.elapsed_ms)
                    };
                    ui.label(RichText::new(count_text).small().color(palette.muted));
                }
                if let Some(msg) = &self.status_message {
                    ui.separator();
                    ui.label(RichText::new(msg).small().color(palette.status_modified));
                }
            });
        });

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(
                    "Enter: Open diff  |  Tab: Toggle base commit  |  Esc: Clear base  |  Ctrl+R / F5: Refresh",
                )
                .small()
                .color(palette.muted),
            );
        });
        ui.separator();
    }

    fn show_commit_list(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        metrics: &TreeFontMetrics,
        shortcuts_enabled: bool,
    ) -> Option<RowTrigger> {
        let mut trigger: Option<RowTrigger> = None;
        let list_focus_id = self.id.with("log_list_focus");
        CentralPanel::default()
            .frame(egui::Frame::NONE.fill(palette.editor_bg))
            .show_inside(ui, |ui| {
                let row_height = metrics.row_height;
                let spacing_y = ui.spacing().item_spacing.y;
                let row_stride = row_height + spacing_y;
                let mut scroll_to = self.pending_scroll_to.take().or_else(|| {
                    crate::rescale_list_scroll(
                        &mut self.scroll_y,
                        &mut self.last_row_stride,
                        row_stride,
                        spacing_y,
                        self.rows.len(),
                        self.viewport_h,
                    )
                });

                let popup_open = ui.ctx().memory(|m| m.any_popup_open());
                if shortcuts_enabled && self.submodule_picker.is_none() && !popup_open {
                    // Hold focus on the log list with Tab locked so pressing Tab toggles the base
                    // commit instead of moving focus onto toolbar buttons that Enter would click.
                    ui.memory_mut(|m| {
                        if m.focused() != Some(list_focus_id) {
                            m.request_focus(list_focus_id);
                        }
                        m.set_focus_lock_filter(
                            list_focus_id,
                            EventFilter {
                                tab: true,
                                vertical_arrows: true,
                                horizontal_arrows: false,
                                escape: false,
                            },
                        );
                    });

                    let prev_sel = self.selected_row;
                    if let Some(y) = crate::handle_list_keyboard_nav(
                        ui,
                        false,
                        &mut self.selected_row,
                        self.rows.len(),
                        self.scroll_y,
                        self.viewport_h,
                        row_stride,
                    ) {
                        scroll_to = Some(y);
                    }
                    if self.selected_row != prev_sel {
                        self.pending_restore_key = None;
                    }
                    self.selected_key = self
                        .selected_row
                        .and_then(|i| self.rows.get(i))
                        .map(GitLogRow::stable_key);

                    #[derive(Clone, Copy)]
                    enum LogKey {
                        Enter,
                        Tab,
                        Escape,
                    }
                    const LOG_BINDINGS: &[(Modifiers, Key, LogKey)] = &[
                        (Modifiers::NONE, Key::Enter, LogKey::Enter),
                        (Modifiers::NONE, Key::Tab, LogKey::Tab),
                        (Modifiers::NONE, Key::Escape, LogKey::Escape),
                    ];
                    if let Some(action) =
                        ui.input_mut(|i| crate::consume_exact_binding(i, LOG_BINDINGS))
                    {
                        match action {
                            LogKey::Enter => {
                                if let Some(idx) = self.selected_row {
                                    trigger = Some(RowTrigger::Activate(idx));
                                }
                            }
                            LogKey::Tab => {
                                self.toggle_base_on_selected();
                            }
                            LogKey::Escape => {
                                if self.base_target.is_some() {
                                    self.base_target = None;
                                    self.status_message = Some("Cleared base commit.".into());
                                } else {
                                    self.status_message = None;
                                }
                            }
                        }
                    }
                }

                let mut scroll = ScrollArea::both()
                    .id_salt(self.id.with("log_scroll"))
                    .auto_shrink([false, false]);
                if let Some(y) = scroll_to {
                    scroll = scroll.vertical_scroll_offset(y);
                }
                let out = scroll.show_rows(ui, row_height, self.rows.len(), |ui, range| {
                    for idx in range {
                        let row = &self.rows[idx];
                        let is_selected = self.selected_row == Some(idx);
                        let is_base = self.base_target.is_some()
                            && row.diff_target().as_ref() == self.base_target.as_ref();
                        if let Some(row_trig) =
                            paint_log_row(ui, idx, row, is_selected, is_base, palette, metrics)
                        {
                            trigger = Some(row_trig);
                        }
                    }
                });
                self.scroll_y = out.state.offset.y;
                self.viewport_h = out.inner_rect.height().max(row_height);
            });
        trigger
    }

    fn show_preview_pane(&mut self, ui: &mut Ui, palette: &Palette, metrics: &TreeFontMetrics) {
        if let (Some(base), Some(sel_target)) = (
            &self.base_target,
            self.selected_row
                .and_then(|i| self.rows.get(i))
                .and_then(GitLogRow::diff_target),
        ) {
            if base != &sel_target {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Inclusive range diff: {}  ↔  {}  (press Enter to open)",
                            base.short_label(),
                            sel_target.short_label()
                        ))
                        .small()
                        .strong()
                        .color(palette.status_error),
                    );
                });
                ui.separator();
            }
        }

        let cache_key = (
            self.preview_generation,
            palette.id,
            metrics.mono_small.size.to_bits(),
        );
        let preview_job = match &self.preview_job_cache {
            Some((k, job)) if *k == cache_key => job.clone(),
            _ => {
                let job = ansi_to_layout_job(&self.preview_text, &metrics.mono_small, palette);
                self.preview_job_cache = Some((cache_key, job.clone()));
                job
            }
        };
        ScrollArea::both()
            .id_salt(self.id.with("preview_scroll"))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add(Label::new(preview_job).selectable(true).extend());
            });
    }

    pub fn show_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
        let Some(mut picker) = self.submodule_picker.take() else {
            return;
        };
        if self.submodules.is_empty() {
            return;
        }
        picker.selected = picker.selected.min(self.submodules.len() - 1);

        let mut chosen: Option<PathBuf> = None;
        let mut close_modal = false;
        let mut kb_moved = false;

        if ctx.input_mut(crate::escape_shortcut_pressed) {
            close_modal = true;
        } else {
            let len = self.submodules.len();
            let prev_sel = picker.selected;
            ctx.input(|i| {
                if !i.modifiers.command && !i.modifiers.alt {
                    if i.key_pressed(Key::ArrowDown) {
                        picker.selected = (picker.selected + 1).min(len - 1);
                    } else if i.key_pressed(Key::ArrowUp) {
                        picker.selected = picker.selected.saturating_sub(1);
                    } else if i.key_pressed(Key::Home) {
                        picker.selected = 0;
                    } else if i.key_pressed(Key::End) {
                        picker.selected = len - 1;
                    }
                }
            });
            kb_moved = picker.selected != prev_sel;
            const ENTER: &[(Modifiers, Key, ())] = &[(Modifiers::NONE, Key::Enter, ())];
            if ctx.input_mut(|i| crate::consume_exact_binding(i, ENTER).is_some()) {
                chosen = Some(self.submodules[picker.selected].abs_path.clone());
                close_modal = true;
            }
        }

        let mut open = !close_modal;
        if open {
            Window::new("Select Submodule")
                .id(self.id.with("submodule_picker"))
                .collapsible(false)
                .resizable(true)
                .default_width(480.0)
                .default_height(320.0)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new("Select a submodule to view its git log (Enter or click):")
                            .small()
                            .color(palette.muted),
                    );
                    ui.add_space(4.0);
                    ScrollArea::vertical()
                        .id_salt(self.id.with("submodule_picker_scroll"))
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for (idx, sub) in self.submodules.iter().enumerate() {
                                let selected = idx == picker.selected;
                                let label = if sub.dirty {
                                    format!("{}  (dirty)", sub.rel_path.display())
                                } else {
                                    sub.rel_path.display().to_string()
                                };
                                let color = if sub.dirty {
                                    palette.status_deleted
                                } else {
                                    palette.editor_text
                                };
                                let resp = ui.selectable_label(
                                    selected,
                                    RichText::new(label).color(color),
                                );
                                if selected && kb_moved {
                                    resp.scroll_to_me(None);
                                }
                                if resp.double_clicked() {
                                    chosen = Some(sub.abs_path.clone());
                                    close_modal = true;
                                } else if resp.clicked() {
                                    picker.selected = idx;
                                }
                            }
                        });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Open").clicked() {
                            chosen = Some(self.submodules[picker.selected].abs_path.clone());
                            close_modal = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close_modal = true;
                        }
                    });
                });
        }

        if let Some(sub_path) = chosen {
            self.switch_repo(ctx, sub_path);
        } else if open && !close_modal {
            self.submodule_picker = Some(picker);
        }
    }
}

fn ansi_color_for_code(code: u8, palette: &Palette) -> Option<Color32> {
    let magenta = if palette.dark {
        Color32::from_rgb(198, 138, 232)
    } else {
        Color32::from_rgb(142, 68, 173)
    };
    let cyan = if palette.dark {
        Color32::from_rgb(102, 204, 214)
    } else {
        Color32::from_rgb(0, 128, 148)
    };
    match code {
        30 | 90 => Some(palette.muted),
        31 | 91 => Some(palette.status_deleted),
        32 | 92 => Some(palette.status_added),
        33 | 93 => Some(palette.status_error),
        34 | 94 => Some(palette.status_modified),
        35 | 95 => Some(magenta),
        36 | 96 => Some(cyan),
        37 | 97 => Some(palette.editor_text),
        _ => None,
    }
}

fn ansi_256_color(idx: u8, palette: &Palette) -> Color32 {
    const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    match idx {
        0..=7 => ansi_color_for_code(30 + idx, palette).unwrap_or(palette.editor_text),
        8..=15 => ansi_color_for_code(90 + (idx - 8), palette).unwrap_or(palette.editor_text),
        16..=231 => {
            let n = (idx - 16) as usize;
            let r = CUBE_LEVELS[n / 36];
            let g = CUBE_LEVELS[(n % 36) / 6];
            let b = CUBE_LEVELS[n % 6];
            Color32::from_rgb(r, g, b)
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            Color32::from_rgb(v, v, v)
        }
    }
}

fn parse_sgr_token(tok: &str) -> Option<u16> {
    if tok.is_empty() {
        Some(0)
    } else {
        tok.parse::<u16>().ok()
    }
}

fn apply_sgr_params(params: &str, fg: &mut Color32, dim: &mut bool, palette: &Palette) {
    if params.is_empty() {
        *fg = palette.editor_text;
        *dim = false;
        return;
    }
    let mut iter = params.split(';');
    while let Some(tok) = iter.next() {
        let Some(code) = parse_sgr_token(tok) else {
            continue;
        };
        match code {
            0 => {
                *fg = palette.editor_text;
                *dim = false;
            }
            2 => *dim = true,
            22 => *dim = false,
            39 => *fg = palette.editor_text,
            38 => match iter.next().and_then(parse_sgr_token) {
                Some(5) => {
                    if let Some(n) = iter.next().and_then(parse_sgr_token) {
                        *fg = ansi_256_color(n.min(255) as u8, palette);
                    }
                }
                Some(2) => {
                    if let (Some(r), Some(g), Some(b)) = (
                        iter.next().and_then(parse_sgr_token),
                        iter.next().and_then(parse_sgr_token),
                        iter.next().and_then(parse_sgr_token),
                    ) {
                        *fg = Color32::from_rgb(
                            r.min(255) as u8,
                            g.min(255) as u8,
                            b.min(255) as u8,
                        );
                    }
                }
                _ => {}
            },
            // Consume extended background (48) and underline (58) color args without mutating fg.
            48 | 58 => match iter.next().and_then(parse_sgr_token) {
                Some(5) => {
                    let _ = iter.next();
                }
                Some(2) => {
                    let _ = iter.next();
                    let _ = iter.next();
                    let _ = iter.next();
                }
                _ => {}
            },
            c if (30..=37).contains(&c) || (90..=97).contains(&c) => {
                if let Some(color) = ansi_color_for_code(c as u8, palette) {
                    *fg = color;
                }
            }
            _ => {}
        }
    }
}

/// Converts text containing ANSI SGR escape sequences into a theme-aware `LayoutJob`.
fn ansi_to_layout_job(input: &str, font: &FontId, palette: &Palette) -> LayoutJob {
    let mut job = LayoutJob::default();
    let mut fg = palette.editor_text;
    let mut dim = false;
    let bytes = input.as_bytes();
    let mut pos = 0;
    let mut chunk_start = 0;

    while pos < bytes.len() {
        if bytes[pos] == 0x1b && pos + 1 < bytes.len() && bytes[pos + 1] == b'[' {
            if pos > chunk_start {
                let color = if dim { palette.muted } else { fg };
                append_span(&mut job, &input[chunk_start..pos], font, color);
            }
            let seq_start = pos + 2;
            let mut end = seq_start;
            while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                end += 1;
            }
            if end < bytes.len() {
                if bytes[end] == b'm' {
                    apply_sgr_params(&input[seq_start..end], &mut fg, &mut dim, palette);
                }
                pos = end + 1;
            } else {
                pos = bytes.len();
            }
            chunk_start = pos;
        } else {
            pos += 1;
        }
    }
    if chunk_start < bytes.len() {
        let color = if dim { palette.muted } else { fg };
        append_span(&mut job, &input[chunk_start..], font, color);
    }
    job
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

fn build_row_layout_job(
    row: &GitLogRow,
    is_base: bool,
    palette: &Palette,
    metrics: &TreeFontMetrics,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    if is_base {
        append_span(&mut job, "[BASE] ", &metrics.mono, palette.status_error);
    }
    match row {
        GitLogRow::AllSubmodules => {
            append_span(&mut job, "[All submodules]", &metrics.primary, palette.status_modified);
            append_span(&mut job, " (dirty)", &metrics.primary, palette.status_deleted);
        }
        GitLogRow::LocalChanges => {
            append_span(&mut job, "[Local changes]", &metrics.primary, palette.status_error);
        }
        GitLogRow::ParentRepo(parent) => {
            append_span(&mut job, "[Parent]", &metrics.primary, palette.status_modified);
            append_span(
                &mut job,
                &format!("  {}", parent.display()),
                &metrics.secondary,
                palette.muted,
            );
        }
        GitLogRow::DirtySubmodule(sub) => {
            append_span(&mut job, "[Submodule] ", &metrics.primary, palette.status_modified);
            append_span(
                &mut job,
                &sub.rel_path.display().to_string(),
                &metrics.primary,
                palette.editor_text,
            );
            append_span(&mut job, " (dirty)", &metrics.primary, palette.status_deleted);
        }
        GitLogRow::SubmodulesMenu => {
            append_span(&mut job, "[Submodules]", &metrics.primary, palette.status_modified);
        }
        GitLogRow::Commit(commit) => {
            append_span(&mut job, &commit.short_hash, &metrics.mono, palette.status_error);
            append_span(&mut job, " ", &metrics.mono, palette.editor_text);
            append_span(
                &mut job,
                &format!("[{}]", commit.date),
                &metrics.mono,
                palette.status_modified,
            );
            append_span(&mut job, " ", &metrics.mono, palette.editor_text);
            append_span(
                &mut job,
                &format!("<{}>", commit.author_email),
                &metrics.primary,
                palette.muted,
            );
            if !commit.branches.is_empty() || commit.is_upstream_base {
                append_span(&mut job, " [", &metrics.primary, palette.status_added);
                let mut first = true;
                for branch in &commit.branches {
                    if !first {
                        append_span(&mut job, ", ", &metrics.primary, palette.status_added);
                    }
                    first = false;
                    append_span(&mut job, branch, &metrics.primary, palette.status_added);
                }
                if commit.is_upstream_base {
                    if !first {
                        append_span(&mut job, ", ", &metrics.primary, palette.status_added);
                    }
                    append_span(&mut job, "upstream-base", &metrics.primary, palette.status_error);
                }
                append_span(&mut job, "]", &metrics.primary, palette.status_added);
            }
            append_span(&mut job, " ", &metrics.primary, palette.editor_text);
            append_span(&mut job, &commit.subject, &metrics.primary, palette.editor_text);
        }
    }
    job
}

fn paint_log_row(
    ui: &mut Ui,
    idx: usize,
    row: &GitLogRow,
    is_selected: bool,
    is_base: bool,
    palette: &Palette,
    metrics: &TreeFontMetrics,
) -> Option<RowTrigger> {
    let job = build_row_layout_job(row, is_base, palette, metrics);
    let galley = ui.painter().layout_job(job);
    let desired_w = (galley.size().x + 16.0).max(ui.available_width());
    let (rect, resp) = ui.allocate_exact_size(vec2(desired_w, metrics.row_height), Sense::click());

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if is_selected {
            painter.rect_filled(rect, 2.0, palette.selection_bg);
        } else if is_base {
            painter.rect_filled(rect, 2.0, palette.search_match_bg);
        } else if resp.hovered() {
            painter.rect_filled(rect, 2.0, palette.active_line_tint);
        }
        if is_base && is_selected {
            painter.rect_stroke(
                rect.shrink(0.5),
                2.0,
                Stroke::new(1.0_f32, palette.status_error),
                egui::StrokeKind::Inside,
            );
        }
        let text_pos = egui::pos2(
            rect.min.x + 8.0,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, galley, palette.editor_text);
    }

    if resp.double_clicked() {
        Some(RowTrigger::Activate(idx))
    } else if resp.clicked() {
        Some(RowTrigger::Select(idx))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_to_layout_job_parses_git_status_and_stat_colors() {
        let palette = Palette::dark();
        let font = FontId::monospace(12.0);
        let input = "\x1b[32mM\x1b[m\x1b[31mM\x1b[m src/main.rs\n\x1b[1;33mcommit abc\x1b[0m \x1b[38;2;10;20;30mrgb\x1b[m \x1b[32;48;2;31;32;33;48;5;0mbg-safe\x1b[m 日本語";
        let job = ansi_to_layout_job(input, &font, &palette);
        assert_eq!(job.text, "MM src/main.rs\ncommit abc rgb bg-safe 日本語");
        assert_eq!(job.sections[0].format.color, palette.status_added);
        assert_eq!(job.sections[1].format.color, palette.status_deleted);
        assert_eq!(job.sections[2].format.color, palette.editor_text);
        assert_eq!(job.sections[3].format.color, palette.status_error);
        assert_eq!(job.sections[5].format.color, Color32::from_rgb(10, 20, 30));
        assert_eq!(job.sections[7].format.color, palette.status_added);
    }
}
