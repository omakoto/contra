use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use eframe::egui::{
    self, vec2, Align, Button, Color32, Id, Key, Layout, Modifiers, RichText, ScrollArea, Sense,
    Ui, Window,
};

use crate::external_editor::ExternalEditorConfig;
use crate::fonts::{tree_arrow_width, tree_font_metrics, TreeFontMetrics};
use crate::git_vcs::{
    any_matching_dir_entry, collect_all_git_dir_paths, collect_initial_expanded_dirs,
    collect_matching_dir_entries, delete_worktree_entries, flatten_git_tree, revert_entries,
    spawn_deferred_git_diff_scan, spawn_git_scan, FlatGitRow, GitDiffCliSpec, GitDiffMode,
    GitDiffRequest, GitEntry, GitScanHandle, GitSide, GitStatusKind, GitTreeFilter, GitTreeNode,
};
use crate::settings::GitVcsSettings;
use crate::theme::Palette;
use crate::tree_list::TreeListState;

const MAX_MODAL_PREVIEW_PATHS: usize = 8;

pub struct GitOpenAction {
    pub left: GitSide,
    pub right: GitSide,
    pub entry: GitEntry,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GitConfirmKind {
    Revert,
    Delete,
}

impl GitConfirmKind {
    fn progress_label(self) -> &'static str {
        match self {
            Self::Revert => "Reverting...",
            Self::Delete => "Deleting...",
        }
    }
}

struct GitActionOutcome {
    status_message: String,
}

struct GitConfirmDialog {
    kind: GitConfirmKind,
    target_label: String,
    is_dir: bool,
    entries: Vec<GitEntry>,
    focus_no: bool,
}

#[derive(Default)]
struct ToolbarOutcome {
    refresh: bool,
    refilter: bool,
    filter_focused: bool,
    revert_selected: bool,
    delete_selected: bool,
}

enum RowAction {
    ToggleDir(PathBuf),
    OpenDiff(usize),
    OpenExternal(usize),
    CopyPath(String),
    RevertRow(usize),
    DeleteRow(usize),
}

pub struct GitVcsTab {
    id: Id,
    title: String,
    request: GitDiffRequest,
    pending_cli: Option<GitDiffCliSpec>,
    header_summary: Option<String>,
    entries: Vec<GitEntry>,
    tree: Vec<GitTreeNode>,
    expanded: HashSet<PathBuf>,
    has_completed_initial_scan: bool,
    flat_rows: Vec<FlatGitRow>,
    list: TreeListState,
    error: Option<String>,
    status_message: Option<String>,
    elapsed_ms: f32,
    scan: Option<GitScanHandle>,
    action_rx: Option<(GitConfirmKind, Receiver<GitActionOutcome>)>,
    show_modified: bool,
    show_added: bool,
    show_deleted: bool,
    show_conflicted: bool,
    query: String,
    pending_confirm: Option<GitConfirmDialog>,
}

impl GitVcsTab {
    pub fn new(
        ctx: &egui::Context,
        id_seed: u64,
        request: GitDiffRequest,
        prefs: &GitVcsSettings,
    ) -> Self {
        let scan = spawn_git_scan(ctx.clone(), request.clone());
        Self::new_with_scan(id_seed, request, None, scan, prefs)
    }

    pub fn new_with_scan(
        id_seed: u64,
        request: GitDiffRequest,
        pending_cli: Option<GitDiffCliSpec>,
        scan: GitScanHandle,
        prefs: &GitVcsSettings,
    ) -> Self {
        let title = if pending_cli.is_some() {
            format!("git: {}", crate::path_display_name(&request.repo_root))
        } else {
            request.tab_title()
        };
        Self {
            id: Id::new(("git_vcs_tab", id_seed)),
            title,
            request,
            pending_cli,
            header_summary: None,
            entries: Vec::new(),
            tree: Vec::new(),
            expanded: HashSet::new(),
            has_completed_initial_scan: false,
            flat_rows: Vec::new(),
            list: TreeListState::new(),
            error: None,
            status_message: None,
            elapsed_ms: 0.0,
            scan: Some(scan),
            action_rx: None,
            show_modified: prefs.show_modified,
            show_added: prefs.show_added,
            show_deleted: prefs.show_deleted,
            show_conflicted: prefs.show_conflicted,
            query: String::new(),
            pending_confirm: None,
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn repo_root(&self) -> &std::path::Path {
        &self.request.repo_root
    }

    pub fn has_pending_cli(&self) -> bool {
        self.pending_cli.is_some()
    }

    pub fn has_modal_open(&self) -> bool {
        self.pending_confirm.is_some()
    }

    pub fn is_mutating(&self) -> bool {
        self.action_rx.is_some()
    }

    pub fn notify_close_blocked_by_mutation(&mut self) {
        self.status_message = Some(
            "Wait for the running Git working-tree action to finish before closing.".into(),
        );
    }

    fn is_worktree_right(&self) -> bool {
        self.request.right.is_worktree()
    }

    fn filter(&self) -> GitTreeFilter<'_> {
        GitTreeFilter {
            show_modified: self.show_modified,
            show_added: self.show_added,
            show_deleted: self.show_deleted,
            show_conflicted: self.show_conflicted,
            query: &self.query,
        }
    }

    fn cancel_in_flight_scan(&mut self) {
        if let Some(prev) = self.scan.take() {
            prev.cancel();
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        if self.action_rx.is_some() {
            return;
        }
        self.cancel_in_flight_scan();
        self.status_message = None;
        self.scan = Some(if let Some(spec) = &self.pending_cli {
            spawn_deferred_git_diff_scan(crate::RepaintNotifier::from_ctx(ctx.clone()), spec.clone())
        } else {
            spawn_git_scan(ctx.clone(), self.request.clone())
        });
    }

    fn set_selected_row(&mut self, row: Option<usize>) {
        let rows = &self.flat_rows;
        self.list
            .set_selected_row(row, rows.len(), |i| (rows[i].tree_path.clone(), rows[i].is_dir));
    }

    fn open_entry_external(
        &mut self,
        entry_idx: usize,
        external_editor: &ExternalEditorConfig,
    ) {
        let Some(entry) = self.entries.get(entry_idx) else {
            return;
        };
        let path = entry.abs_worktree_path();
        if !path.exists() {
            self.status_message = Some(format!(
                "{} does not exist in the working tree.",
                entry.tree_path.display()
            ));
            return;
        }
        match external_editor.open_file(&path, 1) {
            Ok(()) => {
                self.status_message = Some(format!(
                    "Opened {} in external editor.",
                    entry.tree_path.display()
                ));
            }
            Err(err) => {
                self.status_message = Some(err);
            }
        }
    }

    fn open_selected_external(&mut self, external_editor: &ExternalEditorConfig) {
        let Some(entry_idx) = self
            .list
            .selected_row
            .and_then(|i| self.flat_rows.get(i))
            .and_then(|r| r.entry_idx)
        else {
            return;
        };
        self.open_entry_external(entry_idx, external_editor);
    }

    fn step_change(&mut self, delta: i32, row_stride: f32) -> Option<f32> {
        let rows = &self.flat_rows;
        self.list.step_matching(
            delta,
            rows.len(),
            row_stride,
            |i| !rows[i].is_dir,
            |i| (rows[i].tree_path.clone(), rows[i].is_dir),
        )
    }

    fn rebuild_flat(&mut self) {
        let filter = self.filter();
        self.flat_rows = flatten_git_tree(&self.tree, &self.entries, &self.expanded, &filter);
        let rows = &self.flat_rows;
        self.list.restore_selection(rows.len(), |i, (path, is_dir)| {
            rows[i].tree_path == *path && rows[i].is_dir == *is_dir
        });
    }

    fn entry_indices_for_row(&self, row_idx: usize) -> Vec<usize> {
        let Some(row) = self.flat_rows.get(row_idx) else {
            return Vec::new();
        };
        if let Some(entry_idx) = row.entry_idx {
            vec![entry_idx]
        } else {
            let filter = self.filter();
            collect_matching_dir_entries(&self.tree, &self.entries, &row.tree_path, &filter)
        }
    }

    fn row_has_entry<F>(&self, row_idx: usize, predicate: F) -> bool
    where
        F: Fn(&GitEntry) -> bool,
    {
        if !self.is_worktree_right() {
            return false;
        }
        let Some(row) = self.flat_rows.get(row_idx) else {
            return false;
        };
        if let Some(entry_idx) = row.entry_idx {
            return self.entries.get(entry_idx).is_some_and(predicate);
        }
        let filter = self.filter();
        any_matching_dir_entry(&self.tree, &self.entries, &row.tree_path, &filter, &predicate)
    }

    fn row_can_revert(&self, row_idx: usize) -> bool {
        self.action_rx.is_none()
            && self.row_has_entry(row_idx, |e| e.can_revert(&self.request.left))
    }

    fn row_can_delete(&self, row_idx: usize) -> bool {
        self.action_rx.is_none() && self.row_has_entry(row_idx, GitEntry::can_delete)
    }

    fn request_revert_row(&mut self, row_idx: usize) {
        if self.action_rx.is_some() {
            return;
        }
        if !self.is_worktree_right() {
            self.status_message =
                Some("Revert is only available when comparing against the working tree.".into());
            return;
        }
        let Some(row) = self.flat_rows.get(row_idx).cloned() else {
            return;
        };
        let entries: Vec<GitEntry> = self
            .entry_indices_for_row(row_idx)
            .into_iter()
            .filter_map(|idx| self.entries.get(idx))
            .filter(|e| e.can_revert(&self.request.left))
            .cloned()
            .collect();
        if entries.is_empty() {
            self.status_message =
                Some("Selected entry has no revertible left-side version.".into());
            return;
        }
        self.pending_confirm = Some(GitConfirmDialog {
            kind: GitConfirmKind::Revert,
            target_label: row.tree_path.display().to_string(),
            is_dir: row.is_dir,
            entries,
            focus_no: true,
        });
    }

    fn request_delete_row(&mut self, row_idx: usize) {
        if self.action_rx.is_some() {
            return;
        }
        if !self.is_worktree_right() {
            self.status_message =
                Some("Delete is only available when comparing against the working tree.".into());
            return;
        }
        let Some(row) = self.flat_rows.get(row_idx).cloned() else {
            return;
        };
        let entries: Vec<GitEntry> = self
            .entry_indices_for_row(row_idx)
            .into_iter()
            .filter_map(|idx| self.entries.get(idx))
            .filter(|e| e.can_delete())
            .cloned()
            .collect();
        if entries.is_empty() {
            self.status_message =
                Some("Selected entry does not exist in the working tree.".into());
            return;
        }
        self.pending_confirm = Some(GitConfirmDialog {
            kind: GitConfirmKind::Delete,
            target_label: row.tree_path.display().to_string(),
            is_dir: row.is_dir,
            entries,
            focus_no: true,
        });
    }

    fn spawn_git_action(
        &mut self,
        ctx: &egui::Context,
        kind: GitConfirmKind,
        entries: Vec<GitEntry>,
    ) {
        if self.action_rx.is_some() {
            return;
        }
        let left = self.request.left.clone();
        let ctx_clone = ctx.clone();
        let thread_name = match kind {
            GitConfirmKind::Revert => "contra-git-revert",
            GitConfirmKind::Delete => "contra-git-delete",
        };
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                let refs: Vec<&GitEntry> = entries.iter().collect();
                let status_message = match kind {
                    GitConfirmKind::Revert => match revert_entries(&left, &refs) {
                        Ok(count) => format!("Reverted {count} file(s) to {}.", left.label()),
                        Err(err) => err,
                    },
                    GitConfirmKind::Delete => match delete_worktree_entries(&refs) {
                        Ok(count) => format!("Deleted {count} file(s) from the working tree."),
                        Err(err) => err,
                    },
                };
                let _ = tx.send(GitActionOutcome { status_message });
                ctx_clone.request_repaint();
            }) {
            Ok(_) => {
                // Cancel any stale scan in flight; a fresh rescan starts as soon as the action finishes.
                self.cancel_in_flight_scan();
                self.action_rx = Some((kind, rx));
            }
            Err(err) => {
                self.status_message = Some(format!("Failed to start Git action thread: {err}"));
            }
        }
    }

    pub fn show_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
        let Some(mut dialog) = self.pending_confirm.take() else {
            return;
        };
        let esc_pressed = ctx.input_mut(crate::escape_shortcut_pressed);
        let (modal_id, title, prompt) = match dialog.kind {
            GitConfirmKind::Revert => (
                self.id.with("confirm_revert"),
                "Confirm Revert",
                build_revert_prompt(
                    &dialog.target_label,
                    dialog.is_dir,
                    &dialog.entries,
                    &self.request.left,
                ),
            ),
            GitConfirmKind::Delete => (
                self.id.with("confirm_delete"),
                "Confirm Delete",
                build_delete_prompt(&dialog.target_label, dialog.is_dir, &dialog.entries),
            ),
        };

        let (confirmed, closed) = show_yes_no_confirm_modal(
            ctx,
            modal_id,
            title,
            &prompt,
            dialog.is_dir,
            &dialog.entries,
            palette,
            &mut dialog.focus_no,
        );

        if confirmed {
            self.spawn_git_action(ctx, dialog.kind, dialog.entries);
            ctx.request_repaint();
            return;
        }
        if closed || esc_pressed {
            ctx.request_repaint();
        } else {
            self.pending_confirm = Some(dialog);
        }
    }

    pub fn poll_action(&mut self, ctx: &egui::Context) {
        if let Some((_, rx)) = &self.action_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.action_rx = None;
                    self.status_message = Some(outcome.status_message);
                    // Always rescan so partial batch mutations stay in sync with disk.
                    self.cancel_in_flight_scan();
                    self.scan = Some(spawn_git_scan(ctx.clone(), self.request.clone()));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.action_rx = None;
                    self.status_message =
                        Some("Git action thread terminated unexpectedly.".into());
                    self.cancel_in_flight_scan();
                    self.scan = Some(spawn_git_scan(ctx.clone(), self.request.clone()));
                }
            }
        }
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        self.poll_action(ctx);

        let Some(handle) = &self.scan else {
            return;
        };
        match handle.rx.try_recv() {
            Ok(result) => {
                self.scan = None;
                if result.cancelled {
                    return;
                }
                if let Some(resolved) = result.resolved_request {
                    self.request = resolved;
                    self.title = self.request.tab_title();
                    self.pending_cli = None;
                }
                self.elapsed_ms = result.elapsed_ms;
                self.header_summary = result.header_summary;
                match result.entries {
                    Ok(entries) => {
                        self.error = None;
                        self.entries = entries;
                        self.tree = result.tree;
                        if !self.has_completed_initial_scan {
                            self.has_completed_initial_scan = true;
                            self.expanded.clear();
                            collect_initial_expanded_dirs(&self.tree, &mut self.expanded);
                        } else {
                            let mut existing = HashSet::new();
                            collect_all_git_dir_paths(&self.tree, &mut existing);
                            self.expanded.retain(|p| existing.contains(p));
                        }
                        self.rebuild_flat();
                    }
                    Err(err) => {
                        self.error = Some(err);
                        self.entries.clear();
                        self.tree.clear();
                        self.flat_rows.clear();
                    }
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.scan = None;
                self.error = Some("Git scan thread terminated unexpectedly.".into());
            }
        }
    }

    fn show_toolbar(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        focus_filter: bool,
    ) -> ToolbarOutcome {
        let mut out = ToolbarOutcome::default();
        let can_revert = self
            .list
            .selected_row
            .is_some_and(|idx| self.row_can_revert(idx));
        let can_delete = self
            .list
            .selected_row
            .is_some_and(|idx| self.row_can_delete(idx));
        let left_label = self.request.left.label().to_owned();
        let right_is_worktree = self.is_worktree_right();

        ui.horizontal_wrapped(|ui| {
            if let Some((kind, _)) = &self.action_rx {
                ui.spinner();
                ui.label(RichText::new(kind.progress_label()).color(palette.muted));
            } else if self.scan.is_some() {
                ui.spinner();
                ui.label(RichText::new("Running git...").color(palette.muted));
            } else if ui
                .button("Refresh")
                .on_hover_text("Re-run git diff/status to refresh changed files (Ctrl+R / F5)")
                .clicked()
            {
                out.refresh = true;
            }
            ui.separator();
            let revert_disabled_tip = if !right_is_worktree {
                "Revert is only available when comparing against the working tree".to_owned()
            } else if self.action_rx.is_some() {
                "A Git action is already in progress".to_owned()
            } else {
                format!("Select a file or folder present in {left_label} to revert")
            };
            if ui
                .add_enabled(can_revert, Button::new("Revert"))
                .on_hover_text(format!(
                    "Revert selected file or folder to {left_label} (Alt+Right)"
                ))
                .on_disabled_hover_text(revert_disabled_tip)
                .clicked()
            {
                out.revert_selected = true;
            }
            let delete_disabled_tip = if !right_is_worktree {
                "Delete is only available when comparing against the working tree"
            } else if self.action_rx.is_some() {
                "A Git action is already in progress"
            } else {
                "Select a file or folder present in the working tree to delete"
            };
            if ui
                .add_enabled(can_delete, Button::new("Delete"))
                .on_hover_text("Delete selected working-tree file(s) (Delete)")
                .on_disabled_hover_text(delete_disabled_tip)
                .clicked()
            {
                out.delete_selected = true;
            }
            ui.separator();
            out.refilter |= ui
                .checkbox(&mut self.show_modified, "Modified")
                .on_hover_text("Show modified, renamed, copied, and type-changed files")
                .changed();
            out.refilter |= ui
                .checkbox(&mut self.show_added, "Added / Untracked")
                .on_hover_text("Show added and untracked files")
                .changed();
            out.refilter |= ui
                .checkbox(&mut self.show_deleted, "Deleted")
                .on_hover_text("Show deleted files")
                .changed();
            out.refilter |= ui
                .checkbox(&mut self.show_conflicted, "Conflicted")
                .on_hover_text("Show files with unresolved merge conflicts")
                .changed();
            ui.separator();
            if ui
                .button("Expand all")
                .on_hover_text("Expand all folders in the tree")
                .clicked()
            {
                collect_all_git_dir_paths(&self.tree, &mut self.expanded);
                out.refilter = true;
            }
            if ui
                .button("Collapse all")
                .on_hover_text("Collapse all folders in the tree")
                .clicked()
            {
                self.expanded.clear();
                out.refilter = true;
            }
            let filter_input = crate::tree_list::show_filter_text_edit(
                ui,
                self.id.with("filter_input"),
                &mut self.query,
                "Filter path...",
                "Filter displayed files by path (case-insensitive substring, Ctrl+F)",
                focus_filter,
            );
            out.filter_focused = filter_input.focused;
            out.refilter |= filter_input.changed;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.action_rx.is_none() && self.scan.is_none() && self.error.is_none() {
                    let visible_files = self.flat_rows.iter().filter(|r| !r.is_dir).count();
                    ui.label(
                        RichText::new(format!(
                            "{visible_files} / {} changed ({:.1} ms)",
                            self.entries.len(),
                            self.elapsed_ms
                        ))
                        .color(palette.muted),
                    );
                }
                if let Some(msg) = &self.status_message {
                    ui.separator();
                    ui.label(RichText::new(msg).color(palette.status_modified));
                }
            });
        });
        out
    }

    fn show_header(&self, ui: &mut Ui, palette: &Palette) {
        ui.horizontal_wrapped(|ui| {
            if self.pending_cli.is_some() {
                if self.scan.is_some() {
                    ui.label(
                        RichText::new("Resolving git diff...")
                            .small()
                            .strong()
                            .color(palette.muted),
                    );
                    ui.separator();
                }
            } else {
                ui.label(
                    RichText::new(format!(
                        "L: {}  <>  R: {}",
                        self.request.left.label(),
                        self.request.right.label()
                    ))
                    .small()
                    .strong()
                    .color(palette.muted),
                );
                ui.separator();
            }
            ui.label(
                RichText::new(self.request.repo_root.display().to_string())
                    .small()
                    .color(palette.muted),
            );
            if let Some(summary) = &self.header_summary {
                ui.separator();
                ui.label(RichText::new(summary).small().color(palette.muted));
            }
        });
    }

    fn prefs(&self) -> GitVcsSettings {
        GitVcsSettings {
            show_modified: self.show_modified,
            show_added: self.show_added,
            show_deleted: self.show_deleted,
            show_conflicted: self.show_conflicted,
        }
    }

    fn handle_shortcuts(
        &mut self,
        ui: &Ui,
        row_stride: f32,
        external_editor: &ExternalEditorConfig,
    ) -> Option<f32> {
        #[derive(Clone, Copy)]
        enum VcsShortcut {
            StepChange(i32),
            OpenExternal,
            Revert,
            Delete,
        }
        const NONE: Modifiers = Modifiers::NONE;
        const ALT: Modifiers = Modifiers::ALT;
        const CMD: Modifiers = Modifiers::COMMAND;
        const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
        const VCS_BINDINGS: &[(Modifiers, Key, VcsShortcut)] = &[
            (ALT, Key::ArrowUp, VcsShortcut::StepChange(-1)),
            (ALT, Key::ArrowDown, VcsShortcut::StepChange(1)),
            (CMD, Key::E, VcsShortcut::StepChange(-1)),
            (CMD, Key::D, VcsShortcut::StepChange(1)),
            (CMD_SHIFT, Key::O, VcsShortcut::OpenExternal),
            (ALT, Key::ArrowRight, VcsShortcut::Revert),
            (NONE, Key::Delete, VcsShortcut::Delete),
            (ALT, Key::Delete, VcsShortcut::Delete),
        ];
        let action = ui.input_mut(|i| crate::consume_exact_binding(i, VCS_BINDINGS))?;
        match action {
            VcsShortcut::StepChange(delta) => return self.step_change(delta, row_stride),
            VcsShortcut::OpenExternal => self.open_selected_external(external_editor),
            VcsShortcut::Revert => {
                if let Some(idx) = self.list.selected_row {
                    self.request_revert_row(idx);
                }
            }
            VcsShortcut::Delete => {
                if let Some(idx) = self.list.selected_row {
                    self.request_delete_row(idx);
                }
            }
        }
        None
    }

    fn open_action_for_entry(&self, entry_idx: usize) -> Option<GitOpenAction> {
        self.entries.get(entry_idx).map(|entry| GitOpenAction {
            left: self.request.left.clone(),
            right: self.request.right.clone(),
            entry: entry.clone(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tree_row(
        &self,
        ui: &mut Ui,
        row_pos: usize,
        palette: &Palette,
        tree_font: &TreeFontMetrics,
        arrow_w: f32,
        row_h: f32,
        clicked_row: &mut Option<usize>,
        row_action: &mut Option<RowAction>,
    ) {
        let row = &self.flat_rows[row_pos];
        let entry = row.entry_idx.and_then(|idx| self.entries.get(idx));
        let selected = self.list.selected_row == Some(row_pos);
        let width = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(vec2(width, row_h), Sense::click());
        if selected {
            ui.painter().rect_filled(rect, 0.0, palette.selection_bg);
        } else if resp.hovered() {
            ui.painter().rect_filled(rect, 0.0, palette.active_line_tint);
        }

        let color = kind_color(&row.kind, palette);
        let indent = row.depth as f32 * arrow_w + 8.0;
        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(Layout::right_to_left(Align::Center)),
        );
        row_ui.add_space(8.0);
        if let Some(e) = entry {
            row_ui.label(
                RichText::new(e.status_label())
                    .font(tree_font.secondary.clone())
                    .color(color),
            );
            row_ui.add_space(8.0);
        }
        row_ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.add_space(indent);
            if row.is_dir {
                let arrow = if row.expanded { "v" } else { ">" };
                if ui
                    .add_sized(
                        [arrow_w, row_h],
                        Button::new(RichText::new(arrow).font(tree_font.primary.clone()))
                            .frame(false),
                    )
                    .clicked()
                {
                    *row_action = Some(RowAction::ToggleDir(row.tree_path.clone()));
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{}/", row.name))
                            .font(tree_font.primary.clone())
                            .strong()
                            .color(color),
                    )
                    .truncate(),
                );
            } else if let Some(e) = entry {
                ui.allocate_space(vec2(arrow_w, row_h));
                ui.label(
                    RichText::new(&e.status_code)
                        .font(tree_font.mono.clone())
                        .strong()
                        .color(color),
                );
                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(e.tree_leaf_label(&row.name))
                            .font(tree_font.primary.clone())
                            .color(color),
                    )
                    .truncate(),
                );
            }
        });

        if resp.clicked() || resp.secondary_clicked() {
            *clicked_row = Some(row_pos);
        }
        if resp.double_clicked() {
            if row.is_dir {
                *row_action = Some(RowAction::ToggleDir(row.tree_path.clone()));
            } else if let Some(entry_idx) = row.entry_idx {
                *row_action = Some(RowAction::OpenDiff(entry_idx));
            }
        }

        // Compute revert/delete eligibility and disk existence lazily only while the
        // context menu is actually open so normal repaint frames stay allocation-free.
        resp.context_menu(|ui| {
            self.show_row_context_menu(ui, row_pos, row_action);
        });
    }

    fn show_row_context_menu(
        &self,
        ui: &mut Ui,
        row_pos: usize,
        row_action: &mut Option<RowAction>,
    ) {
        let Some(row) = self.flat_rows.get(row_pos) else {
            return;
        };
        let entry = row.entry_idx.and_then(|idx| self.entries.get(idx));
        let left_label = self.request.left.label();
        let right_is_worktree = self.is_worktree_right();

        if row.is_dir {
            let label = if row.expanded { "Collapse" } else { "Expand" };
            if ui.button(label).clicked() {
                *row_action = Some(RowAction::ToggleDir(row.tree_path.clone()));
                ui.close_menu();
            }
        } else if let Some(entry_idx) = row.entry_idx {
            if ui.button("Open Diff").clicked() {
                *row_action = Some(RowAction::OpenDiff(entry_idx));
                ui.close_menu();
            }
            let worktree_exists = entry.is_some_and(|e| e.abs_worktree_path().exists());
            if ui
                .add_enabled(worktree_exists, Button::new("Open in External Editor"))
                .clicked()
            {
                *row_action = Some(RowAction::OpenExternal(entry_idx));
                ui.close_menu();
            }
        }
        if ui.button("Copy Path").clicked() {
            *row_action = Some(RowAction::CopyPath(row.tree_path.display().to_string()));
            ui.close_menu();
        }
        ui.separator();

        let revert_label = if row.is_dir {
            format!("Revert Folder to {left_label}...")
        } else {
            format!("Revert to {left_label}...")
        };
        if worktree_context_button(ui, self.row_can_revert(row_pos), right_is_worktree, &revert_label)
        {
            *row_action = Some(RowAction::RevertRow(row_pos));
            ui.close_menu();
        }

        let delete_label = if row.is_dir {
            "Delete Changed Files in Folder..."
        } else {
            "Delete from Working Tree..."
        };
        if worktree_context_button(ui, self.row_can_delete(row_pos), right_is_worktree, delete_label)
        {
            *row_action = Some(RowAction::DeleteRow(row_pos));
            ui.close_menu();
        }
    }

    fn apply_row_action(
        &mut self,
        ctx: &egui::Context,
        action: Option<RowAction>,
        external_editor: &ExternalEditorConfig,
    ) -> Option<GitOpenAction> {
        match action {
            Some(RowAction::ToggleDir(path)) => {
                if !self.expanded.remove(&path) {
                    self.expanded.insert(path);
                }
                self.rebuild_flat();
                None
            }
            Some(RowAction::OpenDiff(entry_idx)) => self.open_action_for_entry(entry_idx),
            Some(RowAction::OpenExternal(entry_idx)) => {
                self.open_entry_external(entry_idx, external_editor);
                None
            }
            Some(RowAction::CopyPath(path)) => {
                ctx.copy_text(path.clone());
                self.status_message = Some(format!("Copied path: {path}"));
                None
            }
            Some(RowAction::RevertRow(row_pos)) => {
                self.request_revert_row(row_pos);
                None
            }
            Some(RowAction::DeleteRow(row_pos)) => {
                self.request_delete_row(row_pos);
                None
            }
            None => None,
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        prefs: &mut GitVcsSettings,
        palette: &Palette,
        tree_font_size: f32,
        external_editor: &ExternalEditorConfig,
        shortcuts_enabled: bool,
    ) -> Option<GitOpenAction> {
        self.poll_scan(ui.ctx());
        let prefs_before = self.prefs();
        let focus_filter =
            shortcuts_enabled && !self.has_modal_open() && crate::find_shortcut_pressed(ui);
        let toolbar = self.show_toolbar(ui, palette, focus_filter);
        prefs.merge_diff(prefs_before, self.prefs());

        self.show_header(ui, palette);
        ui.separator();

        let keys_active = ui.is_enabled()
            && shortcuts_enabled
            && !toolbar.filter_focused
            && !self.has_modal_open();
        if keys_active && ui.input_mut(crate::escape_shortcut_pressed) {
            if let Some(handle) = self.scan.take() {
                handle.cancel();
                self.status_message = Some("Cancelled git scan.".into());
            } else {
                self.status_message = None;
            }
        }

        if toolbar.refresh || (shortcuts_enabled && crate::refresh_shortcut_pressed(ui)) {
            self.refresh(ui.ctx());
        } else if toolbar.refilter {
            self.rebuild_flat();
        }
        if toolbar.revert_selected {
            if let Some(idx) = self.list.selected_row {
                self.request_revert_row(idx);
            }
        } else if toolbar.delete_selected {
            if let Some(idx) = self.list.selected_row {
                self.request_delete_row(idx);
            }
        }

        if let Some(err) = &self.error {
            ui.colored_label(palette.status_error, err);
            return None;
        }
        if self.action_rx.is_none() && self.scan.is_none() && self.entries.is_empty() {
            let empty_msg = match self.request.mode {
                GitDiffMode::Status => "Working tree is clean.",
                GitDiffMode::Diff { .. } | GitDiffMode::AllSubmodules { .. } => {
                    "No differences found."
                }
            };
            ui.label(RichText::new(empty_msg).color(palette.muted));
            return None;
        }

        let tree_font = tree_font_metrics(ui, tree_font_size);
        let arrow_w = tree_arrow_width(ui, &tree_font.primary);
        let row_h = tree_font.row_height;
        let item_spacing_y = ui.spacing().item_spacing.y;
        let row_stride = row_h + item_spacing_y;
        let rescaled_scroll_y =
            self.list
                .rescale_scroll(row_stride, item_spacing_y, self.flat_rows.len());

        let change_scroll_y = if keys_active {
            self.handle_shortcuts(ui, row_stride, external_editor)
        } else {
            None
        };

        let pending_scroll_y = change_scroll_y
            .or_else(|| {
                let rows = &self.flat_rows;
                self.list.handle_keyboard_nav(
                    ui,
                    !keys_active,
                    rows.len(),
                    row_stride,
                    |i| (rows[i].tree_path.clone(), rows[i].is_dir),
                )
            })
            .or(rescaled_scroll_y);

        let mut row_action: Option<RowAction> = None;
        let no_mods = ui.input(|i| !i.modifiers.command && !i.modifiers.alt);
        if keys_active && no_mods {
            if let Some(row) = self.list.selected_row.and_then(|i| self.flat_rows.get(i)) {
                if row.is_dir
                    && ((ui.input(|i| i.key_pressed(Key::ArrowRight)) && !row.expanded)
                        || (ui.input(|i| i.key_pressed(Key::ArrowLeft)) && row.expanded))
                {
                    row_action = Some(RowAction::ToggleDir(row.tree_path.clone()));
                }
            }
        }

        let mut clicked_row: Option<usize> = None;
        let mut scroll_area = ScrollArea::vertical()
            .id_salt(self.id.with("rows"))
            .auto_shrink([false, false]);
        if let Some(target_y) = pending_scroll_y {
            scroll_area = scroll_area.vertical_scroll_offset(target_y);
        }
        let scroll_out = scroll_area.show_rows(ui, row_h, self.flat_rows.len(), |ui, range| {
            for row_pos in range {
                self.render_tree_row(
                    ui,
                    row_pos,
                    palette,
                    &tree_font,
                    arrow_w,
                    row_h,
                    &mut clicked_row,
                    &mut row_action,
                );
            }
        });
        self.list
            .sync_viewport(scroll_out.state.offset.y, scroll_out.inner_rect.height(), row_stride);

        if let Some(pos) = clicked_row {
            self.set_selected_row(Some(pos));
        }

        if row_action.is_none() && keys_active && no_mods && ui.input(|i| i.key_pressed(Key::Enter))
        {
            if let Some(row) = self.list.selected_row.and_then(|i| self.flat_rows.get(i)) {
                if row.is_dir {
                    row_action = Some(RowAction::ToggleDir(row.tree_path.clone()));
                } else if let Some(entry_idx) = row.entry_idx {
                    row_action = Some(RowAction::OpenDiff(entry_idx));
                }
            }
        }

        self.apply_row_action(ui.ctx(), row_action, external_editor)
    }
}

impl Drop for GitVcsTab {
    fn drop(&mut self) {
        self.cancel_in_flight_scan();
    }
}

fn build_revert_prompt(
    target_label: &str,
    is_dir: bool,
    entries: &[GitEntry],
    left: &GitSide,
) -> String {
    let scope = match left {
        GitSide::Tree { .. } => "working tree and index",
        GitSide::Index => "working tree",
        GitSide::Worktree => "working tree",
    };
    if is_dir {
        format!(
            "Revert {} file(s) under {}/ to {}? Local changes ({scope}) will be discarded.",
            entries.len(),
            target_label,
            left.label()
        )
    } else if let Some(entry) = entries.first() {
        if matches!(entry.kind, GitStatusKind::Renamed) {
            if let Some(orig) = &entry.orig_path {
                return format!(
                    "Revert rename {} to {}? This will restore {} and remove {} ({scope}).",
                    entry.tree_path.display(),
                    left.label(),
                    orig.display(),
                    entry.rel_path.display(),
                );
            }
        }
        format!(
            "Revert {} to {}? Local changes ({scope}) will be discarded.",
            entry.tree_path.display(),
            left.label()
        )
    } else {
        format!("Revert {target_label} to {}?", left.label())
    }
}

fn build_delete_prompt(target_label: &str, is_dir: bool, entries: &[GitEntry]) -> String {
    if is_dir {
        format!(
            "Permanently delete {} changed file(s) under {}/ from the working tree? Unmodified files in this directory will not be touched.",
            entries.len(),
            target_label
        )
    } else {
        format!("Permanently delete {target_label} from the working tree?")
    }
}

fn worktree_context_button(
    ui: &mut Ui,
    enabled: bool,
    right_is_worktree: bool,
    label: &str,
) -> bool {
    let btn = ui.add_enabled(enabled, Button::new(label));
    let btn = if !right_is_worktree {
        btn.on_disabled_hover_text("Only available when comparing against the working tree")
    } else {
        btn
    };
    btn.clicked()
}

#[allow(clippy::too_many_arguments)]
fn show_yes_no_confirm_modal(
    ctx: &egui::Context,
    id: Id,
    title: &str,
    prompt: &str,
    is_dir: bool,
    entries: &[GitEntry],
    palette: &Palette,
    focus_no: &mut bool,
) -> (bool, bool) {
    let mut confirmed = false;
    let mut closed = false;
    let mut open = true;
    Window::new(title)
        .id(id)
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(prompt);
            if is_dir || entries.len() > 1 {
                ui.add_space(4.0);
                for entry in entries.iter().take(MAX_MODAL_PREVIEW_PATHS) {
                    ui.label(
                        RichText::new(format!("  {}", entry.display_path()))
                            .small()
                            .color(palette.muted),
                    );
                }
                if entries.len() > MAX_MODAL_PREVIEW_PATHS {
                    ui.label(
                        RichText::new(format!(
                            "  ...and {} more",
                            entries.len() - MAX_MODAL_PREVIEW_PATHS
                        ))
                        .small()
                        .color(palette.muted),
                    );
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let no_resp = ui.button("No");
                if *focus_no {
                    no_resp.request_focus();
                    *focus_no = false;
                }
                if no_resp.clicked() {
                    closed = true;
                }
                if ui.button("Yes").clicked() {
                    confirmed = true;
                    closed = true;
                }
            });
        });
    (confirmed, closed || !open)
}

fn kind_color(kind: &GitStatusKind, palette: &Palette) -> Color32 {
    match kind {
        GitStatusKind::Modified
        | GitStatusKind::Renamed
        | GitStatusKind::Copied
        | GitStatusKind::Other => palette.status_modified,
        GitStatusKind::Added | GitStatusKind::Untracked => palette.status_added,
        GitStatusKind::Deleted => palette.status_deleted,
        GitStatusKind::Conflicted => palette.status_conflict,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn make_entry(root: &std::path::Path, path: &str, kind: GitStatusKind) -> GitEntry {
        let (code, left_present, right_present) = match kind {
            GitStatusKind::Modified => ("M", true, true),
            GitStatusKind::Untracked => ("??", false, true),
            GitStatusKind::Deleted => ("D", true, false),
            _ => ("M", true, true),
        };
        GitEntry {
            repo_root: root.to_path_buf(),
            tree_path: path.into(),
            rel_path: path.into(),
            orig_path: None,
            status_code: code.into(),
            similarity: None,
            kind,
            left_present,
            right_present,
            right_is_symlink: false,
        }
    }

    #[test]
    fn step_change_skips_dirs_and_escape_cancels_scan_or_clears_status() {
        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 1, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();
        tab.entries = vec![
            make_entry(dir.path(), "src/a.rs", GitStatusKind::Modified),
            make_entry(dir.path(), "b.rs", GitStatusKind::Untracked),
        ];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        collect_initial_expanded_dirs(&tab.tree, &mut tab.expanded);
        tab.rebuild_flat();
        // Flat rows: [0: src/, 1: src/a.rs, 2: b.rs]
        assert_eq!(tab.flat_rows.len(), 3);
        assert!(tab.flat_rows[0].is_dir);

        tab.step_change(1, 20.0);
        assert_eq!(tab.list.selected_row, Some(1));
        tab.step_change(1, 20.0);
        assert_eq!(tab.list.selected_row, Some(2));
        tab.step_change(1, 20.0);
        assert_eq!(tab.list.selected_row, Some(1));
        tab.step_change(-1, 20.0);
        assert_eq!(tab.list.selected_row, Some(2));

        let (_tx, rx) = mpsc::channel();
        let cancel_token = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
        tab.scan = Some(GitScanHandle {
            rx,
            cancel: std::sync::Arc::clone(&cancel_token),
        });
        let mut prefs = GitVcsSettings::default();
        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let esc_input = || egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(esc_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });
        assert!(tab.scan.is_none());
        assert!(cancel_token.is_cancelled());
        assert!(tab.status_message.is_some());

        let _ = ctx.run(esc_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });
        assert!(tab.status_message.is_none());
    }

    #[test]
    fn confirm_revert_modal_focuses_no_by_default_and_enter_dismisses_without_reverting() {
        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 2, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();
        tab.entries = vec![make_entry(dir.path(), "a.rs", GitStatusKind::Modified)];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.rebuild_flat();
        tab.request_revert_row(0);
        assert!(tab.has_modal_open());

        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        // First frame opens modal and requests focus on "No".
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette);
        });
        assert!(tab.has_modal_open());

        // Pressing Enter activates the focused "No" button, closing without executing revert.
        let enter_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(enter_input, |ctx| {
            tab.show_modal(ctx, &palette);
        });
        assert!(!tab.has_modal_open());
        assert!(tab.status_message.is_none());
    }

    #[test]
    fn ctrl_f_focuses_and_selects_filter_input_unless_disabled() {
        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 3, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();
        tab.entries = vec![
            make_entry(dir.path(), "alpha.rs", GitStatusKind::Modified),
            make_entry(dir.path(), "beta.rs", GitStatusKind::Modified),
        ];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.rebuild_flat();

        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut prefs = GitVcsSettings::default();
        let filter_id = tab.id.with("filter_input");

        let ctrl_f_input = || egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
            ..Default::default()
        };

        // Ignored when shortcuts are disabled.
        let _ = ctx.run(ctrl_f_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, false);
            });
        });
        assert!(!ctx.memory(|m| m.has_focus(filter_id)));

        // Focuses the filter box when shortcuts are enabled.
        let _ = ctx.run(ctrl_f_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });
        assert!(ctx.memory(|m| m.has_focus(filter_id)));

        // Typing filters the tree immediately.
        let type_text = |s: &str| egui::RawInput {
            events: vec![egui::Event::Text(s.to_owned())],
            ..Default::default()
        };
        let _ = ctx.run(type_text("alpha"), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });
        assert_eq!(tab.query, "alpha");
        assert_eq!(tab.flat_rows.len(), 1);
        assert_eq!(tab.flat_rows[0].name, "alpha.rs");

        // Pressing Ctrl+F again selects existing text so typing replaces it.
        let _ = ctx.run(ctrl_f_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });
        let _ = ctx.run(type_text("beta"), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });
        assert_eq!(tab.query, "beta");
        assert_eq!(tab.flat_rows.len(), 1);
        assert_eq!(tab.flat_rows[0].name, "beta.rs");
    }
}
