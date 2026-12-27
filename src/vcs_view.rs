use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use eframe::egui::{
    self, vec2, Align, Button, Color32, Id, Key, Layout, Modifiers, RichText, ScrollArea, Ui,
    Window,
};

use crate::external_editor::ExternalEditorConfig;
use crate::fonts::{tree_arrow_width, tree_font_metrics, TreeFontMetrics};
use crate::git_vcs::{
    any_matching_dir_entry, collect_all_git_dir_paths, collect_initial_expanded_dirs,
    collect_matching_dir_entries, delete_worktree_entries, flatten_git_tree, revert_entries,
    row_is_untracked, spawn_deferred_git_diff_scan, spawn_git_line_deltas, spawn_git_scan,
    FlatGitRow, GitDeltaPoll, GitDiffCliSpec, GitDiffMode, GitDiffRequest, GitEntry,
    GitLineDeltaHandle, GitScanHandle, GitSide, GitStatusKind, GitTreeFilter, GitTreeNode,
};
use crate::settings::GitVcsSettings;
use crate::theme::Palette;
use crate::tree_list::{
    existing_dir_for_row, format_dir_count_label, format_file_count_label,
    open_directories_with_system_default, pointer_click_modifiers, render_file_name_with_delta,
    show_modal_path_preview, unique_existing_dirs_for_rows, FileLineDelta, TreeListState,
    TreeOpenBatch, TreeRowClick,
};

pub struct GitOpenAction {
    pub left: GitSide,
    pub right: GitSide,
    pub entry: GitEntry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    OpenBackground(Vec<usize>),
    OpenExternal(Vec<usize>),
    OpenMarkdown(PathBuf),
    OpenDirectories(Vec<PathBuf>),
    CopyText { label: String, text: String },
    RevertRows(Vec<usize>),
    DeleteRows(Vec<usize>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectionCacheKey {
    flat_gen: u64,
    selection_gen: u64,
    selected_row: Option<usize>,
    selected_len: usize,
    has_hidden_selected: bool,
}

struct MultiMenuSnapshot {
    selected_count: usize,
    entry_count: usize,
    openable_files: usize,
    unique_existing_dirs: Vec<PathBuf>,
    revertible_count: usize,
    deletable_count: usize,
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
    visible_file_count: usize,
    flat_gen: u64,
    action_gen: u64,
    cached_action_flags: Option<(SelectionCacheKey, u64, bool, bool)>,
    cached_multi_menu: Option<(Id, SelectionCacheKey, MultiMenuSnapshot)>,
    list: TreeListState,
    error: Option<String>,
    status_message: Option<String>,
    status_toast: crate::status_ui::StatusToastTracker,
    elapsed_ms: f32,
    scan: Option<GitScanHandle>,
    delta_scan: Option<GitLineDeltaHandle>,
    line_deltas_complete: bool,
    /// Keyed by `(tree_path, is_untracked)` so `?? foo` never overwrites `D  foo`.
    line_deltas: HashMap<(PathBuf, bool), FileLineDelta>,
    action_rx: Option<(GitConfirmKind, Receiver<GitActionOutcome>)>,
    show_modified: bool,
    show_added: bool,
    show_deleted: bool,
    show_conflicted: bool,
    query: String,
    pending_confirm: Option<GitConfirmDialog>,
    pending_open_markdown: Option<PathBuf>,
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
            visible_file_count: 0,
            flat_gen: 0,
            action_gen: 0,
            cached_action_flags: None,
            cached_multi_menu: None,
            list: TreeListState::new(),
            error: None,
            status_message: None,
            status_toast: crate::status_ui::StatusToastTracker::default(),
            elapsed_ms: 0.0,
            scan: Some(scan),
            delta_scan: None,
            line_deltas_complete: false,
            line_deltas: HashMap::new(),
            action_rx: None,
            show_modified: prefs.show_modified,
            show_added: prefs.show_added,
            show_deleted: prefs.show_deleted,
            show_conflicted: prefs.show_conflicted,
            query: String::new(),
            pending_confirm: None,
            pending_open_markdown: None,
        }
    }

    pub fn take_open_markdown(&mut self) -> Option<PathBuf> {
        self.pending_open_markdown.take()
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn with_custom_title(mut self, title: String) -> Self {
        self.title = title;
        self
    }

    pub fn repo_root(&self) -> &std::path::Path {
        &self.request.repo_root
    }

    pub fn request(&self) -> &GitDiffRequest {
        &self.request
    }

    pub fn pending_cli(&self) -> Option<&GitDiffCliSpec> {
        self.pending_cli.as_ref()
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
        self.set_status_message(
            "Wait for the running Git working-tree action to finish before closing.",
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

    fn cancel_delta_scan(&mut self) {
        if let Some(prev) = self.delta_scan.take() {
            prev.cancel();
        }
    }

    fn cancel_in_flight_scan(&mut self) {
        if let Some(prev) = self.scan.take() {
            prev.cancel();
        }
        self.cancel_delta_scan();
    }

    fn maybe_restart_delta_scan(&mut self, ctx: &egui::Context) {
        if !self.entries.is_empty() && !self.line_deltas_complete && self.delta_scan.is_none() {
            self.delta_scan = Some(spawn_git_line_deltas(
                ctx.clone(),
                self.request.clone(),
                self.entries.clone(),
            ));
        }
    }

    fn poll_line_deltas(&mut self) {
        let mut status = GitDeltaPoll::Pending;
        if let Some(handle) = &mut self.delta_scan {
            let line_deltas = &mut self.line_deltas;
            status = handle.poll(|path, is_untracked, delta| {
                line_deltas.insert((path, is_untracked), delta);
            });
        }
        match status {
            GitDeltaPoll::Pending => {}
            GitDeltaPoll::Completed => {
                self.delta_scan = None;
                self.line_deltas_complete = true;
            }
            GitDeltaPoll::Disconnected => {
                self.delta_scan = None;
            }
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        self.list.pending_keyboard_menu.clear();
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

    #[cfg(test)]
    fn set_selected_row(&mut self, row: Option<usize>) {
        let rows = &self.flat_rows;
        self.list
            .set_selected_row_tagged(row, rows.len(), |i| row_selection_key(&rows[i]));
    }

    fn selected_file_row_indices(&self) -> Vec<usize> {
        self.list
            .selected_files()
            .iter()
            .copied()
            .filter(|&i| i < self.flat_rows.len())
            .collect()
    }

    fn selected_action_rows(&self) -> Vec<usize> {
        let files = self.selected_file_row_indices();
        if !files.is_empty() {
            return files;
        }
        if self.list.has_hidden_selected_files() {
            return Vec::new();
        }
        self.list
            .selected_row
            .filter(|&idx| self.flat_rows.get(idx).is_some_and(|r| r.is_dir))
            .into_iter()
            .collect()
    }

    fn entry_indices_for_rows(&self, rows: &[usize]) -> Vec<usize> {
        if rows.len() == 1 {
            return self.entry_indices_for_row(rows[0]);
        }
        rows.iter()
            .filter_map(|&idx| self.flat_rows.get(idx)?.entry_idx)
            .collect()
    }

    fn open_entries_external(
        &mut self,
        entry_indices: &[usize],
        external_editor: &ExternalEditorConfig,
    ) {
        if entry_indices.is_empty() {
            return;
        }
        if entry_indices.len() == 1 {
            let Some(entry) = self.entries.get(entry_indices[0]) else {
                return;
            };
            let path = entry.abs_worktree_path();
            if !is_openable_regular_file(&path) {
                self.set_status_message(format!(
                    "{} is not an existing regular file in the working tree.",
                    entry.tree_path.display()
                ));
                return;
            }
            match external_editor.open_file(&path, 1) {
                Ok(()) => {
                    self.set_status_message(format!(
                        "Opened {} in external editor.",
                        entry.tree_path.display()
                    ));
                }
                Err(err) => {
                    self.set_status_message(err);
                }
            }
            return;
        }

        let limit = crate::tree_list::MAX_BATCH_EXTERNAL_LAUNCHES;
        let mut targets = Vec::new();
        let mut missing = 0usize;
        for &entry_idx in entry_indices {
            let Some(entry) = self.entries.get(entry_idx) else {
                continue;
            };
            let path = entry.abs_worktree_path();
            if is_openable_regular_file(&path) {
                targets.push(path);
                if targets.len() > limit {
                    break;
                }
            } else {
                missing += 1;
            }
        }
        if targets.len() > limit {
            self.set_status_message(format!(
                "Refusing to open more than {limit} files in external editor at once; narrow your selection."
            ));
            return;
        }
        let mut opened = 0usize;
        let mut errors = Vec::new();
        for path in targets {
            match external_editor.open_file(&path, 1) {
                Ok(()) => opened += 1,
                Err(err) => errors.push(err),
            }
        }
        if !errors.is_empty() {
            self.set_status_message(if opened > 0 {
                format!(
                    "Opened {opened} file(s); errors: {}",
                    errors.join("; ")
                )
            } else {
                errors.join("; ")
            });
        } else if opened == 0 {
            self.set_status_message("None of the selected files exist in the working tree.");
        } else if missing > 0 {
            self.set_status_message(format!(
                "Opened {opened} file(s) in external editor (skipped {missing} missing from working tree)."
            ));
        } else {
            self.set_status_message(format!("Opened {opened} file(s) in external editor."));
        }
    }

    fn open_selected_external(&mut self, external_editor: &ExternalEditorConfig) {
        let rows = self.selected_file_row_indices();
        let entry_indices = self.entry_indices_for_rows(&rows);
        self.open_entries_external(&entry_indices, external_editor);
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

    fn open_entries_background(
        &mut self,
        entry_indices: &[usize],
    ) -> Option<TreeOpenBatch<GitOpenAction>> {
        let items: Vec<GitOpenAction> = entry_indices
            .iter()
            .filter_map(|&idx| self.open_action_for_entry(idx))
            .collect();
        if items.is_empty() {
            return None;
        }
        self.set_status_message(if items.len() == 1 {
            format!("Opened {} in background.", items[0].entry.tree_path.display())
        } else {
            format!("Opened {} tabs in background.", items.len())
        });
        Some(TreeOpenBatch {
            items,
            background: true,
        })
    }

    fn step_change(&mut self, delta: i32, row_stride: f32) -> Option<f32> {
        let rows = &self.flat_rows;
        self.list.step_matching_tagged(
            delta,
            rows.len(),
            row_stride,
            |i| !rows[i].is_dir,
            |i| row_selection_key(&rows[i]),
        )
    }

    fn rebuild_flat(&mut self) {
        let filter = self.filter();
        self.flat_rows = flatten_git_tree(&self.tree, &self.entries, &self.expanded, &filter);
        self.visible_file_count = self.flat_rows.iter().filter(|r| !r.is_dir).count();
        let rows = &self.flat_rows;
        // Tag untracked rows so a staged deletion (`D  foo`) and an untracked file
        // (`?? foo`) sharing `tree_path` retain independent focus and selection.
        self.list
            .restore_selection_tagged(rows.len(), |i| row_selection_info(&rows[i]));
        self.flat_gen = self.flat_gen.wrapping_add(1);
        self.cached_action_flags = None;
        self.cached_multi_menu = None;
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

    fn selection_cache_key(&self) -> SelectionCacheKey {
        SelectionCacheKey {
            flat_gen: self.flat_gen,
            selection_gen: self.list.selection_gen(),
            selected_row: self.list.selected_row,
            selected_len: self.list.selected_files().len(),
            has_hidden_selected: self.list.has_hidden_selected_files(),
        }
    }

    fn selected_action_flags_uncached(&self) -> (bool, bool) {
        if self.action_rx.is_some() || !self.is_worktree_right() {
            return (false, false);
        }
        let mut can_revert = false;
        let mut can_delete = false;
        let mut any_selected_file = false;
        for &idx in self.list.selected_files() {
            if idx >= self.flat_rows.len() {
                continue;
            }
            any_selected_file = true;
            if !can_revert && self.row_can_revert(idx) {
                can_revert = true;
            }
            if !can_delete && self.row_can_delete(idx) {
                can_delete = true;
            }
            if can_revert && can_delete {
                return (true, true);
            }
        }
        if any_selected_file || self.list.has_hidden_selected_files() {
            return (can_revert, can_delete);
        }
        if let Some(idx) = self
            .list
            .selected_row
            .filter(|&idx| self.flat_rows.get(idx).is_some_and(|r| r.is_dir))
        {
            return (self.row_can_revert(idx), self.row_can_delete(idx));
        }
        (false, false)
    }

    fn selected_action_flags(&mut self) -> (bool, bool) {
        if self.action_rx.is_some() || !self.is_worktree_right() {
            return (false, false);
        }
        let key = self.selection_cache_key();
        let action_gen = self.action_gen;
        if let Some((cached_key, cached_action_gen, can_revert, can_delete)) =
            self.cached_action_flags
        {
            if cached_key == key && cached_action_gen == action_gen {
                return (can_revert, can_delete);
            }
        }
        let (can_revert, can_delete) = self.selected_action_flags_uncached();
        self.cached_action_flags = Some((key, action_gen, can_revert, can_delete));
        (can_revert, can_delete)
    }

    fn request_revert_rows(&mut self, rows: &[usize]) {
        if self.action_rx.is_some() || rows.is_empty() {
            return;
        }
        if !self.is_worktree_right() {
            self.set_status_message(
                "Revert is only available when comparing against the working tree.",
            );
            return;
        }
        let entries: Vec<GitEntry> = self
            .entry_indices_for_rows(rows)
            .into_iter()
            .filter_map(|idx| self.entries.get(idx))
            .filter(|e| e.can_revert(&self.request.left))
            .cloned()
            .collect();
        if entries.is_empty() {
            self.set_status_message(if rows.len() > 1 {
                "Selected files have no revertible left-side versions."
            } else {
                "Selected entry has no revertible left-side version."
            });
            return;
        }
        let (target_label, is_dir) = if rows.len() == 1 {
            let Some(row) = self.flat_rows.get(rows[0]) else {
                return;
            };
            (row.tree_path.display().to_string(), row.is_dir)
        } else {
            (format!("{} selected files", entries.len()), false)
        };
        self.pending_confirm = Some(GitConfirmDialog {
            kind: GitConfirmKind::Revert,
            target_label,
            is_dir,
            entries,
            focus_no: true,
        });
    }

    fn request_delete_rows(&mut self, rows: &[usize]) {
        if self.action_rx.is_some() || rows.is_empty() {
            return;
        }
        if !self.is_worktree_right() {
            self.set_status_message(
                "Delete is only available when comparing against the working tree.",
            );
            return;
        }
        let entries: Vec<GitEntry> = self
            .entry_indices_for_rows(rows)
            .into_iter()
            .filter_map(|idx| self.entries.get(idx))
            .filter(|e| e.can_delete())
            .cloned()
            .collect();
        if entries.is_empty() {
            self.set_status_message(if rows.len() > 1 {
                "Selected files do not exist in the working tree."
            } else {
                "Selected entry does not exist in the working tree."
            });
            return;
        }
        let (target_label, is_dir) = if rows.len() == 1 {
            let Some(row) = self.flat_rows.get(rows[0]) else {
                return;
            };
            (row.tree_path.display().to_string(), row.is_dir)
        } else {
            (format!("{} selected files", entries.len()), false)
        };
        self.pending_confirm = Some(GitConfirmDialog {
            kind: GitConfirmKind::Delete,
            target_label,
            is_dir,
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
                self.action_gen = self.action_gen.wrapping_add(1);
            }
            Err(err) => {
                self.set_status_message(format!("Failed to start Git action thread: {err}"));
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
                    self.action_gen = self.action_gen.wrapping_add(1);
                    self.set_status_message(outcome.status_message);
                    // Always rescan so partial batch mutations stay in sync with disk.
                    self.cancel_in_flight_scan();
                    self.scan = Some(spawn_git_scan(ctx.clone(), self.request.clone()));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.action_rx = None;
                    self.action_gen = self.action_gen.wrapping_add(1);
                    self.set_status_message("Git action thread terminated unexpectedly.");
                    self.cancel_in_flight_scan();
                    self.scan = Some(spawn_git_scan(ctx.clone(), self.request.clone()));
                }
            }
        }
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        self.poll_action(ctx);
        self.poll_line_deltas();

        let Some(handle) = &self.scan else {
            return;
        };
        match handle.rx.try_recv() {
            Ok(result) => {
                self.scan = None;
                if result.cancelled {
                    self.maybe_restart_delta_scan(ctx);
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
                        self.cancel_delta_scan();
                        self.line_deltas.clear();
                        self.line_deltas_complete = self.entries.is_empty();
                        if !self.entries.is_empty() {
                            self.delta_scan = Some(spawn_git_line_deltas(
                                ctx.clone(),
                                self.request.clone(),
                                self.entries.clone(),
                            ));
                        }
                    }
                    Err(err) => {
                        self.error = Some(err);
                        self.entries.clear();
                        self.tree.clear();
                        self.flat_rows.clear();
                        self.visible_file_count = 0;
                        self.flat_gen = self.flat_gen.wrapping_add(1);
                        self.cached_action_flags = None;
                        self.cached_multi_menu = None;
                        self.cancel_delta_scan();
                        self.line_deltas.clear();
                    }
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.scan = None;
                self.cancel_delta_scan();
                self.line_deltas.clear();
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
        let (can_revert, can_delete) = self.selected_action_flags();
        let left_label = self.request.left.label().to_owned();
        let right_is_worktree = self.is_worktree_right();

        let selected_text = self
            .list
            .has_multi_selection()
            .then(|| format!("{} selected", self.list.selected_files().len()));
        let summary_text = (self.action_rx.is_none() && self.scan.is_none() && self.error.is_none())
            .then(|| {
                let visible_files = self.visible_file_count;
                format!(
                    "{visible_files} / {} changed ({:.1} ms)",
                    self.entries.len(),
                    self.elapsed_ms
                )
            });
        let mut trailing_items = Vec::with_capacity(2);
        if let Some(text) = selected_text.as_deref() {
            trailing_items.push(crate::status_ui::ToolbarStatusItem {
                text,
                color: palette.muted,
            });
        }
        if let Some(text) = summary_text.as_deref() {
            trailing_items.push(crate::status_ui::ToolbarStatusItem {
                text,
                color: palette.muted,
            });
        }
        let trailing = crate::status_ui::ToolbarTrailing::body(&trailing_items);
        let mut trailing_drawn_inline = false;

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
                    "Revert selected file(s) or folder to {left_label} (Alt+Right)"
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
            trailing_drawn_inline = trailing.try_show_inline(ui);
        });
        if !trailing_drawn_inline {
            trailing.show_wrapped_row(ui);
        }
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
            OpenContextMenu,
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
            (NONE, Key::F10, VcsShortcut::OpenContextMenu),
        ];
        let action = ui.input_mut(|i| crate::consume_exact_binding(i, VCS_BINDINGS))?;
        match action {
            VcsShortcut::StepChange(delta) => return self.step_change(delta, row_stride),
            VcsShortcut::OpenExternal => self.open_selected_external(external_editor),
            VcsShortcut::Revert => {
                let rows = self.selected_action_rows();
                self.request_revert_rows(&rows);
            }
            VcsShortcut::Delete => {
                let rows = self.selected_action_rows();
                self.request_delete_rows(&rows);
            }
            VcsShortcut::OpenContextMenu => {
                return self
                    .list
                    .request_keyboard_context_menu(self.flat_rows.len(), row_stride);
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
        &mut self,
        ui: &mut Ui,
        row_pos: usize,
        palette: &Palette,
        tree_font: &TreeFontMetrics,
        arrow_w: f32,
        row_h: f32,
        open_context_menu: bool,
        clicked_row: &mut Option<TreeRowClick>,
        row_action: &mut Option<RowAction>,
    ) -> crate::context_menu::ContextMenuOutcome {
        let row = &self.flat_rows[row_pos];
        let entry = row.entry_idx.and_then(|idx| self.entries.get(idx));
        let is_untracked = row_is_untracked(row);
        let width = ui.available_width();
        let row_key = (&row.tree_path, row.is_dir, is_untracked);
        let (rect, resp) =
            crate::tree_list::allocate_row_with_id(ui, vec2(width, row_h), ui.id().with(row_key));
        crate::tree_list::paint_row_background(
            ui,
            rect,
            self.list.is_file_selected(row_pos),
            self.list.is_focused(row_pos),
            self.list.has_multi_selection(),
            resp.hovered(),
            palette,
        );

        let color = kind_color(&row.kind, palette);
        let indent = row.depth as f32 * arrow_w + 8.0;
        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(row_key)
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
                let delta = self
                    .line_deltas
                    .get(&(row.tree_path.clone(), is_untracked))
                    .copied();
                render_file_name_with_delta(
                    ui,
                    &e.tree_leaf_label(&row.name),
                    color,
                    delta,
                    palette,
                    tree_font,
                );
            }
        });

        if resp.clicked() {
            *clicked_row = Some(TreeRowClick {
                row: row_pos,
                secondary: false,
                modifiers: pointer_click_modifiers(ui, egui::PointerButton::Primary),
            });
        } else if resp.secondary_clicked() {
            *clicked_row = Some(TreeRowClick {
                row: row_pos,
                secondary: true,
                modifiers: pointer_click_modifiers(ui, egui::PointerButton::Secondary),
            });
        }
        let primary_mods = pointer_click_modifiers(ui, egui::PointerButton::Primary);
        let no_click_mods =
            !primary_mods.ctrl && !primary_mods.command && !primary_mods.shift && !primary_mods.alt;
        if resp.double_clicked() && no_click_mods {
            if row.is_dir {
                *row_action = Some(RowAction::ToggleDir(row.tree_path.clone()));
            } else if let Some(entry_idx) = row.entry_idx {
                *row_action = Some(RowAction::OpenDiff(entry_idx));
            }
        }

        // Compute revert/delete eligibility and disk existence lazily only while the
        // context menu is actually open so normal repaint frames stay allocation-free.
        let open_at =
            open_context_menu.then(|| crate::context_menu::row_menu_anchor(ui, rect, indent + 24.0));
        crate::context_menu::show_context_menu(ui, &resp, open_at, |menu| {
            self.show_row_context_menu(menu, resp.id, row_pos, row_action);
        })
    }

    fn show_row_context_menu(
        &mut self,
        menu: &mut crate::context_menu::ContextMenuUi<'_>,
        owner_id: Id,
        row_pos: usize,
        row_action: &mut Option<RowAction>,
    ) {
        if self.list.is_multi_context_menu(row_pos) {
            self.show_multi_context_menu(menu, owner_id, row_action);
        } else {
            self.show_single_context_menu(menu, row_pos, row_action);
        }
    }

    fn build_multi_menu_snapshot(&self) -> MultiMenuSnapshot {
        let right_is_worktree = self.is_worktree_right();
        let selected_rows = self.selected_file_row_indices();
        let entry_indices = self.entry_indices_for_rows(&selected_rows);
        let mut openable_files = 0usize;
        let mut revertible_count = 0usize;
        let mut deletable_count = 0usize;
        for &idx in &entry_indices {
            let Some(entry) = self.entries.get(idx) else {
                continue;
            };
            if is_openable_regular_file(&entry.abs_worktree_path()) {
                openable_files += 1;
            }
            if right_is_worktree {
                if entry.can_revert(&self.request.left) {
                    revertible_count += 1;
                }
                if entry.can_delete() {
                    deletable_count += 1;
                }
            }
        }
        let unique_existing_dirs = unique_existing_dirs_for_rows(
            &self.request.repo_root,
            selected_rows
                .iter()
                .map(|&i| (self.flat_rows[i].tree_path.as_path(), self.flat_rows[i].is_dir)),
        );
        MultiMenuSnapshot {
            selected_count: selected_rows.len(),
            entry_count: entry_indices.len(),
            openable_files,
            unique_existing_dirs,
            revertible_count,
            deletable_count,
        }
    }

    fn show_multi_context_menu(
        &mut self,
        menu: &mut crate::context_menu::ContextMenuUi<'_>,
        owner_id: Id,
        row_action: &mut Option<RowAction>,
    ) {
        let cache_key = self.selection_cache_key();
        let cache_valid = self
            .cached_multi_menu
            .as_ref()
            .is_some_and(|(id, key, _)| *id == owner_id && *key == cache_key);
        if !cache_valid {
            let snapshot = self.build_multi_menu_snapshot();
            self.cached_multi_menu = Some((owner_id, cache_key, snapshot));
        }
        let (count, entry_count, external_count, dir_count, revertible_count, deletable_count) = {
            let (_, _, snap) = self.cached_multi_menu.as_ref().expect("just populated");
            (
                snap.selected_count,
                snap.entry_count,
                snap.openable_files,
                snap.unique_existing_dirs.len(),
                snap.revertible_count,
                snap.deletable_count,
            )
        };
        let left_label = self.request.left.label();
        let right_is_worktree = self.is_worktree_right();
        let action_idle = self.action_rx.is_none();

        if menu.add_button(
            entry_count > 0,
            Button::new(format_file_count_label("Open in Background", entry_count))
                .shortcut_text("Enter"),
            None,
            None,
        ) {
            let selected_rows = self.selected_file_row_indices();
            *row_action = Some(RowAction::OpenBackground(
                self.entry_indices_for_rows(&selected_rows),
            ));
        }
        if menu.add_button(
            external_count > 0,
            Button::new(format_file_count_label(
                "Open in External Editor",
                external_count,
            ))
            .shortcut_text("Shift+Ctrl+O"),
            None,
            Some("None of the selected files exist in the working tree"),
        ) {
            let selected_rows = self.selected_file_row_indices();
            *row_action = Some(RowAction::OpenExternal(
                self.entry_indices_for_rows(&selected_rows),
            ));
        }
        if menu.add_button(
            dir_count > 0,
            Button::new(format_dir_count_label(
                "Open Directory",
                "Open Directories",
                dir_count,
            )),
            None,
            Some("None of the selected directories exist on disk"),
        ) {
            if let Some((_, _, snap)) = self.cached_multi_menu.as_ref() {
                *row_action = Some(RowAction::OpenDirectories(snap.unique_existing_dirs.clone()));
            }
        }
        menu.separator();
        if menu.button(format!("Copy Filenames ({count})")) {
            let selected_rows = self.selected_file_row_indices();
            let text = selected_rows
                .iter()
                .map(|&i| self.flat_rows[i].name.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            *row_action = Some(RowAction::CopyText {
                label: format!("{count} filenames"),
                text,
            });
        }
        if menu.button(format!("Copy Relative Paths ({count})")) {
            let selected_rows = self.selected_file_row_indices();
            let text = selected_rows
                .iter()
                .map(|&i| self.flat_rows[i].tree_path.display().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            *row_action = Some(RowAction::CopyText {
                label: format!("{count} relative paths"),
                text,
            });
        }
        if menu.button(format!("Copy Full Paths ({count})")) {
            let selected_rows = self.selected_file_row_indices();
            let cwd = std::env::current_dir().ok();
            let text = selected_rows
                .iter()
                .map(|&i| {
                    crate::tree_list::full_path_for_copy_with_cwd(
                        &self.request.repo_root,
                        &self.flat_rows[i].tree_path,
                        cwd.as_deref(),
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            *row_action = Some(RowAction::CopyText {
                label: format!("{count} full paths"),
                text,
            });
        }
        menu.separator();
        let revert_label = match revertible_count {
            0 => format!("Revert to {left_label}..."),
            1 => format!("Revert 1 File to {left_label}..."),
            n => format!("Revert {n} Files to {left_label}..."),
        };
        if worktree_context_button(
            menu,
            action_idle && right_is_worktree && revertible_count > 0,
            right_is_worktree,
            &revert_label,
            Some("Alt+Right"),
        ) {
            *row_action = Some(RowAction::RevertRows(self.selected_file_row_indices()));
        }
        let delete_label = match deletable_count {
            0 => "Delete from Working Tree...".to_owned(),
            1 => "Delete 1 File from Working Tree...".to_owned(),
            n => format!("Delete {n} Files from Working Tree..."),
        };
        if worktree_context_button(
            menu,
            action_idle && right_is_worktree && deletable_count > 0,
            right_is_worktree,
            &delete_label,
            Some("Delete"),
        ) {
            *row_action = Some(RowAction::DeleteRows(self.selected_file_row_indices()));
        }
    }

    fn show_single_context_menu(
        &self,
        menu: &mut crate::context_menu::ContextMenuUi<'_>,
        row_pos: usize,
        row_action: &mut Option<RowAction>,
    ) {
        let left_label = self.request.left.label();
        let right_is_worktree = self.is_worktree_right();
        let Some(row) = self.flat_rows.get(row_pos) else {
            return;
        };
        let entry = row.entry_idx.and_then(|idx| self.entries.get(idx));

        if row.is_dir {
            let label = if row.expanded { "Collapse" } else { "Expand" };
            if menu.button(label) {
                *row_action = Some(RowAction::ToggleDir(row.tree_path.clone()));
            }
        } else if let Some(entry_idx) = row.entry_idx {
            if menu.add_button(true, Button::new("Open Diff").shortcut_text("Enter"), None, None) {
                *row_action = Some(RowAction::OpenDiff(entry_idx));
            }
            if menu.add_button(
                true,
                Button::new("Open in Background").shortcut_text("Shift+Enter"),
                None,
                None,
            ) {
                *row_action = Some(RowAction::OpenBackground(vec![entry_idx]));
            }
            let worktree_path = entry
                .map(GitEntry::abs_worktree_path)
                .filter(|p| is_openable_regular_file(p));
            let worktree_exists = worktree_path.is_some();
            if let Some(md_path) = worktree_path
                .as_ref()
                .filter(|p| crate::markdown_view::is_markdown_path(p))
            {
                if menu.button("Preview Markdown") {
                    *row_action = Some(RowAction::OpenMarkdown(md_path.clone()));
                }
            }
            if menu.add_button(
                worktree_exists,
                Button::new("Open in External Editor").shortcut_text("Shift+Ctrl+O"),
                None,
                None,
            ) {
                *row_action = Some(RowAction::OpenExternal(vec![entry_idx]));
            }
        }
        let existing_dir = existing_dir_for_row(&self.request.repo_root, &row.tree_path, row.is_dir);
        if menu.add_button(
            existing_dir.is_some(),
            Button::new("Open Directory"),
            None,
            Some("Directory does not exist on disk"),
        ) {
            if let Some(dir) = existing_dir {
                *row_action = Some(RowAction::OpenDirectories(vec![dir]));
            }
        }
        menu.separator();
        if menu.button("Copy Filename") {
            *row_action = Some(RowAction::CopyText {
                label: "filename".into(),
                text: row.name.clone(),
            });
        }
        if menu.button("Copy Relative Path") {
            *row_action = Some(RowAction::CopyText {
                label: "relative path".into(),
                text: row.tree_path.display().to_string(),
            });
        }
        if menu.button("Copy Full Path") {
            *row_action = Some(RowAction::CopyText {
                label: "full path".into(),
                text: crate::tree_list::full_path_for_copy(&self.request.repo_root, &row.tree_path),
            });
        }
        menu.separator();

        let revert_label = if row.is_dir {
            format!("Revert Folder to {left_label}...")
        } else {
            format!("Revert to {left_label}...")
        };
        if worktree_context_button(
            menu,
            self.row_can_revert(row_pos),
            right_is_worktree,
            &revert_label,
            Some("Alt+Right"),
        ) {
            *row_action = Some(RowAction::RevertRows(vec![row_pos]));
        }

        let delete_label = if row.is_dir {
            "Delete Changed Files in Folder..."
        } else {
            "Delete from Working Tree..."
        };
        if worktree_context_button(
            menu,
            self.row_can_delete(row_pos),
            right_is_worktree,
            delete_label,
            Some("Delete"),
        ) {
            *row_action = Some(RowAction::DeleteRows(vec![row_pos]));
        }
    }

    fn apply_row_action(
        &mut self,
        ctx: &egui::Context,
        action: Option<RowAction>,
        external_editor: &ExternalEditorConfig,
    ) -> Option<TreeOpenBatch<GitOpenAction>> {
        match action {
            Some(RowAction::ToggleDir(path)) => {
                if !self.expanded.remove(&path) {
                    self.expanded.insert(path);
                }
                self.rebuild_flat();
                None
            }
            Some(RowAction::OpenDiff(entry_idx)) => {
                self.open_action_for_entry(entry_idx).map(|item| TreeOpenBatch {
                    items: vec![item],
                    background: false,
                })
            }
            Some(RowAction::OpenBackground(entry_indices)) => {
                self.open_entries_background(&entry_indices)
            }
            Some(RowAction::OpenExternal(entry_indices)) => {
                self.open_entries_external(&entry_indices, external_editor);
                None
            }
            Some(RowAction::OpenMarkdown(path)) => {
                self.pending_open_markdown = Some(path);
                None
            }
            Some(RowAction::OpenDirectories(dirs)) => {
                let missing_msg = if dirs.len() > 1 {
                    "None of the selected directories exist on disk."
                } else {
                    "Directory does not exist on disk."
                };
                self.set_status_message(open_directories_with_system_default(&dirs, missing_msg));
                None
            }
            Some(RowAction::CopyText { label, text }) => {
                ctx.copy_text(text.clone());
                self.set_status_message(if text.contains('\n') {
                    format!("Copied {label}.")
                } else {
                    format!("Copied {label}: {text}")
                });
                None
            }
            Some(RowAction::RevertRows(rows)) => {
                self.request_revert_rows(&rows);
                None
            }
            Some(RowAction::DeleteRows(rows)) => {
                self.request_delete_rows(&rows);
                None
            }
            None => None,
        }
    }

    /// Draws the toolbar/header separator chrome without text while custom startup
    /// fonts are loading, while continuing to poll the background Git scan.
    pub fn show_loading_chrome(&mut self, ui: &mut Ui) {
        self.poll_scan(ui.ctx());
        crate::reserve_list_loading_header(ui);
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        prefs: &mut GitVcsSettings,
        palette: &Palette,
        tree_font_size: f32,
        external_editor: &ExternalEditorConfig,
        shortcuts_enabled: bool,
    ) -> Option<TreeOpenBatch<GitOpenAction>> {
        let toast_anchor_rect = ui.available_rect_before_wrap();
        self.poll_scan(ui.ctx());
        if ui.is_enabled() && shortcuts_enabled {
            crate::context_menu::lock_focus_if_open(ui.ctx(), self.list.open_context_menu_id);
        } else {
            self.list.pending_keyboard_menu.clear();
            crate::context_menu::clear_open_context_menu(
                ui.ctx(),
                &mut self.list.open_context_menu_id,
            );
            self.cached_multi_menu = None;
        }
        let prefs_before = self.prefs();
        let popup_open =
            egui::Popup::is_any_open(ui.ctx()) || self.list.is_context_menu_open();
        let focus_filter = shortcuts_enabled
            && !self.has_modal_open()
            && !popup_open
            && crate::find_shortcut_pressed(ui);
        let toolbar = self.show_toolbar(ui, palette, focus_filter);
        prefs.merge_diff(prefs_before, self.prefs());

        self.show_header(ui, palette);
        ui.separator();

        let tree_focus_id = self.id.with("tree_focus");
        let focus_on_tree = ui
            .ctx()
            .memory(|m| m.focused().is_none_or(|id| id == tree_focus_id));
        let keys_active = ui.is_enabled()
            && shortcuts_enabled
            && !toolbar.filter_focused
            && focus_on_tree
            && !self.has_modal_open()
            && !popup_open;
        if keys_active {
            ui.ctx().memory_mut(|m| {
                if m.focused().is_none() {
                    m.request_focus(tree_focus_id);
                }
                if m.focused() == Some(tree_focus_id) {
                    m.set_focus_lock_filter(
                        tree_focus_id,
                        egui::EventFilter {
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            tab: false,
                            escape: false,
                        },
                    );
                }
            });
        }
        if keys_active && ui.input_mut(crate::escape_shortcut_pressed) {
            if let Some(handle) = self.scan.take() {
                handle.cancel();
                self.set_status_message("Cancelled git scan.");
                self.maybe_restart_delta_scan(ui.ctx());
            } else {
                self.status_message = None;
            }
        }

        if toolbar.refresh
            || (shortcuts_enabled
                && !self.has_modal_open()
                && !popup_open
                && crate::refresh_shortcut_pressed(ui))
        {
            self.refresh(ui.ctx());
        } else if toolbar.refilter {
            self.rebuild_flat();
        }
        if toolbar.revert_selected {
            let rows = self.selected_action_rows();
            self.request_revert_rows(&rows);
        } else if toolbar.delete_selected {
            let rows = self.selected_action_rows();
            self.request_delete_rows(&rows);
        }

        if let Some(err) = &self.error {
            self.list.pending_keyboard_menu.clear();
            crate::context_menu::clear_open_context_menu(ui.ctx(), &mut self.list.open_context_menu_id);
            self.cached_multi_menu = None;
            ui.colored_label(palette.status_error, err);
            self.show_toast(ui, toast_anchor_rect, palette);
            return None;
        }
        if self.action_rx.is_none() && self.scan.is_none() && self.entries.is_empty() {
            self.list.pending_keyboard_menu.clear();
            crate::context_menu::clear_open_context_menu(ui.ctx(), &mut self.list.open_context_menu_id);
            self.cached_multi_menu = None;
            let empty_msg = if !self.has_completed_initial_scan {
                "Git scan was cancelled before completing. Press Refresh (Ctrl+R / F5) to scan."
            } else {
                match self.request.mode {
                    GitDiffMode::Status => "Working tree is clean.",
                    GitDiffMode::Diff { .. } | GitDiffMode::AllSubmodules { .. } => {
                        "No differences found."
                    }
                }
            };
            ui.label(RichText::new(empty_msg).color(palette.muted));
            self.show_toast(ui, toast_anchor_rect, palette);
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

        let nav_scroll_y = {
            let rows = &self.flat_rows;
            self.list.handle_keyboard_nav_tagged(
                ui,
                !keys_active,
                rows.len(),
                row_stride,
                |i| row_selection_info(&rows[i]),
            )
        };
        let change_scroll_y = if keys_active {
            self.handle_shortcuts(ui, row_stride, external_editor)
        } else {
            None
        };

        self.list
            .pending_keyboard_menu
            .retain_if(|idx| idx < self.flat_rows.len());
        let pending_scroll_y = change_scroll_y
            .or(nav_scroll_y)
            .or_else(|| self.list.scroll_for_pending_keyboard_menu(row_stride))
            .or(rescaled_scroll_y);

        let mut row_action: Option<RowAction> = None;
        if keys_active {
            if let Some(row) = self.list.selected_row.and_then(|i| self.flat_rows.get(i)) {
                if row.is_dir {
                    const DIR_ARROWS: &[(Modifiers, Key, bool)] = &[
                        (Modifiers::NONE, Key::ArrowRight, true),
                        (Modifiers::NONE, Key::ArrowLeft, false),
                    ];
                    if let Some(want_expand) =
                        ui.input_mut(|i| crate::consume_exact_binding(i, DIR_ARROWS))
                    {
                        if want_expand != row.expanded {
                            row_action = Some(RowAction::ToggleDir(row.tree_path.clone()));
                        }
                    }
                }
            }
        }

        let mut clicked_row: Option<TreeRowClick> = None;
        let mut menu_tracker = crate::context_menu::RowMenuFrameTracker::default();
        let mut pending_kb_menu = self.list.pending_keyboard_menu;
        let mut scroll_area = ScrollArea::vertical()
            .id_salt(self.id.with("rows"))
            .auto_shrink([false, false]);
        if let Some(target_y) = pending_scroll_y {
            scroll_area = scroll_area.vertical_scroll_offset(target_y);
        }
        let scroll_out = scroll_area.show_rows(ui, row_h, self.flat_rows.len(), |ui, range| {
            // Keep tree row labels non-selectable so mouse-dragging does not highlight
            // text and clicks/right-clicks over labels pass through to the row response.
            ui.style_mut().interaction.selectable_labels = false;
            for row_pos in range {
                let open_context_menu = pending_kb_menu.take_if_matches(row_pos);
                menu_tracker.record(self.render_tree_row(
                    ui,
                    row_pos,
                    palette,
                    &tree_font,
                    arrow_w,
                    row_h,
                    open_context_menu,
                    &mut clicked_row,
                    &mut row_action,
                ));
            }
        });
        // Register `tree_focus_id` in egui's `used_ids` every frame so its
        // arrow-key `EventFilter` persists across `Focus::end_pass`.
        let _ = ui.interact(
            scroll_out.inner_rect,
            tree_focus_id,
            egui::Sense::focusable_noninteractive(),
        );
        pending_kb_menu.finish_frame(ui.ctx());
        self.list.pending_keyboard_menu = pending_kb_menu;
        menu_tracker.finish(ui.ctx(), &mut self.list.open_context_menu_id);
        if !self.list.is_context_menu_open()
            || self
                .cached_multi_menu
                .as_ref()
                .is_some_and(|(owner_id, _, _)| Some(*owner_id) != self.list.open_context_menu_id)
        {
            self.cached_multi_menu = None;
        }
        self.list
            .sync_viewport(scroll_out.state.offset.y, scroll_out.inner_rect.height(), row_stride);

        if let Some(click) = clicked_row {
            let rows = &self.flat_rows;
            self.list
                .handle_click_tagged(click, rows.len(), |i| row_selection_info(&rows[i]));
            if !self.list.is_context_menu_open() {
                let tree_focus_id = self.id.with("tree_focus");
                ui.ctx().memory_mut(|m| m.request_focus(tree_focus_id));
            }
            // Repaint immediately so selection highlights and toolbar buttons reflect the click.
            ui.ctx().request_repaint();
        }

        const ENTER_BINDINGS: &[(Modifiers, Key, bool)] = &[
            (Modifiers::NONE, Key::Enter, false),
            (Modifiers::SHIFT, Key::Enter, true),
        ];
        if row_action.is_none() && keys_active {
            if let Some(is_shift) = ui.input_mut(|i| crate::consume_exact_binding(i, ENTER_BINDINGS))
            {
                let selected_files = self.selected_file_row_indices();
                if selected_files.len() > 1 || (is_shift && selected_files.len() == 1) {
                    let entries = self.entry_indices_for_rows(&selected_files);
                    if !entries.is_empty() {
                        row_action = Some(RowAction::OpenBackground(entries));
                    }
                } else if !is_shift && selected_files.len() == 1 {
                    if let Some(entry_idx) = self.flat_rows[selected_files[0]].entry_idx {
                        row_action = Some(RowAction::OpenDiff(entry_idx));
                    }
                } else if !is_shift {
                    if let Some(row) = self.list.selected_row.and_then(|i| self.flat_rows.get(i)) {
                        if row.is_dir {
                            row_action = Some(RowAction::ToggleDir(row.tree_path.clone()));
                        }
                    }
                }
            }
        }

        let batch = self.apply_row_action(ui.ctx(), row_action, external_editor);
        self.show_toast(ui, toast_anchor_rect, palette);
        batch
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
    } else if entries.len() > 1 {
        format!(
            "Revert {} selected files to {}? Local changes ({scope}) will be discarded.",
            entries.len(),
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
    } else if entries.len() > 1 {
        format!(
            "Permanently delete {} selected files from the working tree?",
            entries.len()
        )
    } else if let Some(entry) = entries.first() {
        format!(
            "Permanently delete {} from the working tree?",
            entry.tree_path.display()
        )
    } else {
        format!("Permanently delete {target_label} from the working tree?")
    }
}

fn is_openable_regular_file(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn worktree_context_button(
    menu: &mut crate::context_menu::ContextMenuUi<'_>,
    enabled: bool,
    right_is_worktree: bool,
    label: &str,
    shortcut: Option<&str>,
) -> bool {
    let disabled_tip =
        (!right_is_worktree).then_some("Only available when comparing against the working tree");
    let mut btn = Button::new(label);
    if let Some(sc) = shortcut {
        btn = btn.shortcut_text(sc);
    }
    menu.add_button(enabled, btn, None, disabled_tip)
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
                show_modal_path_preview(
                    ui,
                    entries.iter().map(GitEntry::display_path),
                    entries.len(),
                    palette,
                );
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

fn row_selection_info(row: &FlatGitRow) -> (&Path, bool, u8) {
    (
        row.tree_path.as_path(),
        row.is_dir,
        u8::from(row_is_untracked(row)),
    )
}

fn row_selection_key(row: &FlatGitRow) -> (PathBuf, bool, u8) {
    (
        row.tree_path.clone(),
        row.is_dir,
        u8::from(row_is_untracked(row)),
    )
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
        tab.request_revert_rows(&[0]);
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

    #[test]
    fn tree_rows_disable_text_selection_and_context_menu_copies_filename_rel_and_full_path() {
        use std::path::Path;
        use crate::tree_list::test_support::{
            copied_texts, drag_across_rect_and_copy, find_text_center, find_text_rect, key_input,
            pointer_button_input,
        };

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 4, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();
        let mut renamed = make_entry(dir.path(), "sub/new_name.rs", GitStatusKind::Renamed);
        renamed.orig_path = Some(PathBuf::from("sub/old_name.rs"));
        let deleted = make_entry(dir.path(), "gone.rs", GitStatusKind::Deleted);
        tab.entries = vec![renamed, deleted];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        collect_initial_expanded_dirs(&tab.tree, &mut tab.expanded);
        tab.rebuild_flat();
        // Flat rows: [0: sub/, 1: sub/new_name.rs, 2: gone.rs]
        assert_eq!(tab.flat_rows.len(), 3);

        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut prefs = GitVcsSettings::default();

        let pump = |tab: &mut GitVcsTab, prefs: &mut GitVcsSettings, input: egui::RawInput| {
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, prefs, &palette, 13.0, &ext, true);
                });
            })
        };
        let click = |tab: &mut GitVcsTab,
                     prefs: &mut GitVcsSettings,
                     pos: egui::Pos2,
                     button: egui::PointerButton| {
            let _ = pump(tab, prefs, pointer_button_input(pos, button, true));
            pump(tab, prefs, pointer_button_input(pos, button, false))
        };

        let initial = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let file_rect = find_text_rect(&initial.shapes, &|t| t == "new_name.rs (<- old_name.rs)")
            .expect("renamed file label should be rendered");

        // Mouse-dragging across the filename text must NOT select text for Ctrl+C.
        let dragged = drag_across_rect_and_copy(file_rect, |input| pump(&mut tab, &mut prefs, input));
        assert!(
            dragged.is_empty(),
            "mouse drag over tree row label must not select text"
        );

        // Right-clicking directly on the filename text selects the row and opens the context menu.
        let expected_rel = Path::new("sub").join("new_name.rs").display().to_string();
        let expected_full = crate::tree_list::full_path_for_copy(
            dir.path(),
            &Path::new("sub").join("new_name.rs"),
        );
        for (menu_item, expected_copy, expected_status) in [
            ("Copy Filename", "new_name.rs", "Copied filename: new_name.rs"),
            (
                "Copy Relative Path",
                expected_rel.as_str(),
                &format!("Copied relative path: {expected_rel}"),
            ),
            (
                "Copy Full Path",
                expected_full.as_str(),
                &format!("Copied full path: {expected_full}"),
            ),
        ] {
            let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
            let file_pos =
                find_text_center(&frame.shapes, &|t| t == "new_name.rs (<- old_name.rs)")
                    .expect("file row should be rendered");
            let _ = click(&mut tab, &mut prefs, file_pos, egui::PointerButton::Secondary);
            assert_eq!(tab.list.selected_row, Some(1));
            assert!(tab.list.is_context_menu_open());

            let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
            let item_pos = find_text_center(&menu_out.shapes, &|t| t == menu_item)
                .unwrap_or_else(|| panic!("context menu item '{menu_item}' should be rendered"));
            let out = click(&mut tab, &mut prefs, item_pos, egui::PointerButton::Primary);
            assert_eq!(copied_texts(&out), vec![expected_copy.to_owned()]);
            assert_eq!(tab.status_message.as_deref(), Some(expected_status));
            assert!(!tab.list.is_context_menu_open());
        }

        // Deleted file still supports Copy Full Path.
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let gone_pos = find_text_center(&frame.shapes, &|t| t == "gone.rs")
            .expect("deleted file row should be rendered");
        let _ = click(&mut tab, &mut prefs, gone_pos, egui::PointerButton::Secondary);
        let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let copy_full_pos = find_text_center(&menu_out.shapes, &|t| t == "Copy Full Path")
            .expect("Copy Full Path should be rendered for deleted file");
        let out = click(&mut tab, &mut prefs, copy_full_pos, egui::PointerButton::Primary);
        assert_eq!(
            copied_texts(&out),
            vec![crate::tree_list::full_path_for_copy(dir.path(), Path::new("gone.rs"))]
        );

        // Directory row context menu copies directory name, relative path, and full path without trailing slash.
        let expected_dir_full = crate::tree_list::full_path_for_copy(dir.path(), Path::new("sub"));
        for (menu_item, expected_copy) in [
            ("Copy Filename", "sub"),
            ("Copy Relative Path", "sub"),
            ("Copy Full Path", expected_dir_full.as_str()),
        ] {
            let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
            let dir_pos = find_text_center(&frame.shapes, &|t| t == "sub/")
                .expect("directory row should be rendered");
            let _ = click(&mut tab, &mut prefs, dir_pos, egui::PointerButton::Secondary);
            assert_eq!(tab.list.selected_row, Some(0));
            let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
            let item_pos = find_text_center(&menu_out.shapes, &|t| t == menu_item)
                .unwrap_or_else(|| panic!("dir menu item '{menu_item}' should be rendered"));
            let out = click(&mut tab, &mut prefs, item_pos, egui::PointerButton::Primary);
            assert_eq!(copied_texts(&out), vec![expected_copy.to_owned()]);
        }

        // Shortcuts (Ctrl+R, F5, Ctrl+F, ArrowDown) and Escape are gated while context menu is open.
        tab.status_message = Some("keep me".into());
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let file_pos = find_text_center(&frame.shapes, &|t| t == "new_name.rs (<- old_name.rs)")
            .expect("file row should be rendered");
        let _ = click(&mut tab, &mut prefs, file_pos, egui::PointerButton::Secondary);
        assert!(tab.list.is_context_menu_open());
        let _ = pump(&mut tab, &mut prefs, key_input(Key::R, Modifiers::COMMAND));
        let _ = pump(&mut tab, &mut prefs, key_input(Key::F5, Modifiers::NONE));
        let _ = pump(&mut tab, &mut prefs, key_input(Key::F, Modifiers::COMMAND));
        let _ = pump(&mut tab, &mut prefs, key_input(Key::ArrowDown, Modifiers::NONE));
        assert!(tab.scan.is_none(), "refresh shortcut must not start scan behind context menu");
        assert!(!ctx.memory(|m| m.has_focus(tab.id.with("filter_input"))));
        assert_eq!(tab.list.selected_row, Some(1));

        let _ = pump(&mut tab, &mut prefs, key_input(Key::Escape, Modifiers::NONE));
        assert!(!tab.list.is_context_menu_open());
        assert_eq!(tab.status_message.as_deref(), Some("keep me"));

        // Second Escape clears status_message normally.
        let _ = pump(&mut tab, &mut prefs, key_input(Key::Escape, Modifiers::NONE));
        assert!(tab.status_message.is_none());

        // F10 with no selection is a no-op.
        tab.list.clear_selection();
        let _ = pump(&mut tab, &mut prefs, key_input(Key::F10, Modifiers::NONE));
        assert!(!tab.list.is_context_menu_open());

        // F10 on selected file row opens menu; two ArrowDown presses step past
        // "Open Diff" (0) and "Open in Background" (1), skip disabled "Open in External Editor"
        // and "Open Directory" (neither the file nor `sub/` exists on disk), and land on
        // "Copy Filename" (2).
        tab.set_selected_row(Some(1));
        let _ = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let _ = pump(&mut tab, &mut prefs, key_input(Key::F10, Modifiers::NONE));
        assert!(tab.list.is_context_menu_open());
        for _ in 0..2 {
            let _ = pump(&mut tab, &mut prefs, key_input(Key::ArrowDown, Modifiers::NONE));
        }
        assert_eq!(
            tab.list.selected_row,
            Some(1),
            "ArrowDown inside open menu must not move tree selection"
        );
        let enter_out = pump(&mut tab, &mut prefs, key_input(Key::Enter, Modifiers::NONE));
        assert_eq!(copied_texts(&enter_out), vec!["new_name.rs".to_owned()]);
        assert!(!tab.list.is_context_menu_open());

        // Pressing F10 while menu is open closes it, and subsequent ArrowDown -> Enter opens the
        // newly selected row (verifying temporary row focus was surrendered on close).
        let _ = pump(&mut tab, &mut prefs, key_input(Key::F10, Modifiers::NONE));
        assert!(tab.list.is_context_menu_open());
        let _ = pump(&mut tab, &mut prefs, key_input(Key::F10, Modifiers::NONE));
        assert!(!tab.list.is_context_menu_open());
        let _ = pump(&mut tab, &mut prefs, key_input(Key::ArrowDown, Modifiers::NONE));
        assert_eq!(tab.list.selected_row, Some(2));
        let mut opened = None;
        let _ = ctx.run(key_input(Key::Enter, Modifiers::NONE), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                opened = tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });
        let batch = opened.expect("Enter should open row 2");
        assert!(!batch.background);
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].entry.tree_path, PathBuf::from("gone.rs"));
    }

    #[test]
    fn context_menu_handles_all_submodules_paths_and_row_shifts_or_filtering() {
        use std::path::Path;
        use crate::tree_list::test_support::{
            copied_texts, find_text_center, pointer_button_input,
        };

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let super_dir = tempfile::tempdir().unwrap();
        let req = GitDiffRequest {
            repo_root: super_dir.path().to_path_buf(),
            left: GitSide::Tree {
                rev: "HEAD".into(),
                label: "HEAD".into(),
            },
            right: GitSide::Worktree,
            mode: GitDiffMode::AllSubmodules {
                no_rename_detection: false,
            },
        };
        let mut tab = GitVcsTab::new(&ctx, 5, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();
        tab.entries = vec![GitEntry {
            repo_root: super_dir.path().join("deps").join("submod"),
            tree_path: Path::new("deps").join("submod").join("lib.rs"),
            rel_path: PathBuf::from("lib.rs"),
            orig_path: None,
            status_code: "M".into(),
            similarity: None,
            kind: GitStatusKind::Modified,
            left_present: true,
            right_present: true,
            right_is_symlink: false,
        }];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        collect_initial_expanded_dirs(&tab.tree, &mut tab.expanded);
        tab.rebuild_flat();

        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut prefs = GitVcsSettings::default();
        let pump = |tab: &mut GitVcsTab, prefs: &mut GitVcsSettings, input: egui::RawInput| {
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, prefs, &palette, 13.0, &ext, true);
                });
            })
        };
        let click = |tab: &mut GitVcsTab,
                     prefs: &mut GitVcsSettings,
                     pos: egui::Pos2,
                     button: egui::PointerButton| {
            let _ = pump(tab, prefs, pointer_button_input(pos, button, true));
            pump(tab, prefs, pointer_button_input(pos, button, false))
        };

        // In AllSubmodules mode, Copy Relative Path includes submodule prefix and Copy Full Path
        // joins against the superproject tree root.
        let expected_rel = Path::new("deps")
            .join("submod")
            .join("lib.rs")
            .display()
            .to_string();
        let expected_full = crate::tree_list::full_path_for_copy(
            super_dir.path(),
            &Path::new("deps").join("submod").join("lib.rs"),
        );
        for (menu_item, expected_copy) in [
            ("Copy Relative Path", expected_rel.as_str()),
            ("Copy Full Path", expected_full.as_str()),
        ] {
            let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
            let lib_pos = find_text_center(&frame.shapes, &|t| t == "lib.rs")
                .expect("submodule file should be rendered");
            let _ = click(&mut tab, &mut prefs, lib_pos, egui::PointerButton::Secondary);
            let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
            let item_pos = find_text_center(&menu_out.shapes, &|t| t == menu_item)
                .unwrap_or_else(|| panic!("menu item '{menu_item}' should be rendered"));
            let out = click(&mut tab, &mut prefs, item_pos, egui::PointerButton::Primary);
            assert_eq!(copied_texts(&out), vec![expected_copy.to_owned()]);
        }

        // Open menu on lib.rs, then insert an alphabetically earlier folder above it:
        // stable row IDs keep the open menu bound to lib.rs.
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let lib_pos = find_text_center(&frame.shapes, &|t| t == "lib.rs").unwrap();
        let _ = click(&mut tab, &mut prefs, lib_pos, egui::PointerButton::Secondary);
        assert!(tab.list.is_context_menu_open());

        tab.entries.push(make_entry(
            super_dir.path(),
            "aaa/first.rs",
            GitStatusKind::Untracked,
        ));
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        collect_initial_expanded_dirs(&tab.tree, &mut tab.expanded);
        tab.rebuild_flat();
        let shifted_menu = pump(&mut tab, &mut prefs, egui::RawInput::default());
        assert!(tab.list.is_context_menu_open());
        let copy_name_pos = find_text_center(&shifted_menu.shapes, &|t| t == "Copy Filename")
            .expect("menu should remain open after row shift");
        let shifted_out = click(&mut tab, &mut prefs, copy_name_pos, egui::PointerButton::Primary);
        assert_eq!(copied_texts(&shifted_out), vec!["lib.rs".to_owned()]);

        // Filtering out the owning row closes egui's menu state so clearing the filter does not reopen it.
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let lib_pos = find_text_center(&frame.shapes, &|t| t == "lib.rs").unwrap();
        let _ = click(&mut tab, &mut prefs, lib_pos, egui::PointerButton::Secondary);
        assert!(tab.list.is_context_menu_open());

        tab.query = "first.rs".into();
        tab.rebuild_flat();
        let _ = pump(&mut tab, &mut prefs, egui::RawInput::default());
        assert!(!tab.list.is_context_menu_open());

        tab.query.clear();
        tab.rebuild_flat();
        let _ = pump(&mut tab, &mut prefs, egui::RawInput::default());
        assert!(
            !tab.list.is_context_menu_open(),
            "restoring a filtered row must not reopen its dismissed context menu"
        );
    }

    #[test]
    fn multi_select_background_open_context_menu_and_batch_confirmations() {
        use crate::tree_list::test_support::{
            copied_texts, find_text_center, key_input, pointer_button_input,
        };

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "a").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "b").unwrap();
        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 11, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();
        tab.entries = vec![
            make_entry(dir.path(), "src/a.rs", GitStatusKind::Modified),
            make_entry(dir.path(), "src/b.rs", GitStatusKind::Modified),
            make_entry(dir.path(), "c.rs", GitStatusKind::Untracked),
        ];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.expanded.insert(PathBuf::from("src"));
        tab.rebuild_flat();
        // Flat rows: 0 = src/ (dir), 1 = src/a.rs, 2 = src/b.rs, 3 = c.rs.
        assert_eq!(tab.flat_rows.len(), 4);
        assert!(tab.flat_rows[0].is_dir);

        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut prefs = GitVcsSettings::default();
        let pump = |tab: &mut GitVcsTab,
                    prefs: &mut GitVcsSettings,
                    input: egui::RawInput|
         -> (egui::FullOutput, Option<TreeOpenBatch<GitOpenAction>>) {
            let mut opened = None;
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    opened = tab.show(ui, prefs, &palette, 13.0, &ext, true);
                });
            });
            (out, opened)
        };
        let click = |tab: &mut GitVcsTab,
                     prefs: &mut GitVcsSettings,
                     pos: egui::Pos2,
                     button: egui::PointerButton| {
            let _ = pump(tab, prefs, pointer_button_input(pos, button, true));
            pump(tab, prefs, pointer_button_input(pos, button, false))
        };

        // Single file + Shift+Enter opens that file in background.
        tab.set_selected_row(Some(1));
        let (_, batch) = pump(&mut tab, &mut prefs, key_input(Key::Enter, Modifiers::SHIFT));
        let batch = batch.expect("Shift+Enter should open single file in background");
        assert!(batch.background);
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].entry.tree_path, PathBuf::from("src/a.rs"));

        // Single file context menu -> "Open in Background" opens in background.
        let (frame, _) = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let a_pos = find_text_center(&frame.shapes, &|t| t == "a.rs").unwrap();
        let _ = click(&mut tab, &mut prefs, a_pos, egui::PointerButton::Secondary);
        let (menu_out, _) = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let bg_pos = find_text_center(&menu_out.shapes, &|t| t == "Open in Background")
            .expect("Open in Background item should be visible");
        let (_, bg_batch) = click(&mut tab, &mut prefs, bg_pos, egui::PointerButton::Primary);
        let bg_batch = bg_batch.expect("Open in Background should return background batch");
        assert!(bg_batch.background);
        assert_eq!(bg_batch.items.len(), 1);
        assert_eq!(bg_batch.items[0].entry.tree_path, PathBuf::from("src/a.rs"));

        // Ctrl+A selects all 3 files (excluding dir row 0) and Enter opens all 3 in background.
        let _ = pump(&mut tab, &mut prefs, key_input(Key::A, Modifiers::COMMAND));
        assert_eq!(
            tab.list.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let (_, multi_batch) = pump(&mut tab, &mut prefs, key_input(Key::Enter, Modifiers::NONE));
        let multi_batch = multi_batch.expect("Enter on multi-select should open background tabs");
        assert!(multi_batch.background);
        let opened_paths: Vec<PathBuf> = multi_batch
            .items
            .iter()
            .map(|a| a.entry.tree_path.clone())
            .collect();
        assert_eq!(
            opened_paths,
            vec![
                PathBuf::from("src/a.rs"),
                PathBuf::from("src/b.rs"),
                PathBuf::from("c.rs"),
            ]
        );

        // Right-clicking a selected file preserves multi-selection, shows eligible counts on
        // every multi-select menu item (2 of 3 exist on disk; 2 of 3 are revertible), and
        // copies all relative paths.
        let (frame, _) = pump(&mut tab, &mut prefs, egui::RawInput::default());
        assert!(
            find_text_center(&frame.shapes, &|t| t == "3 selected").is_some(),
            "toolbar should display multi-selection count"
        );
        let b_pos = find_text_center(&frame.shapes, &|t| t == "b.rs").unwrap();
        let _ = click(&mut tab, &mut prefs, b_pos, egui::PointerButton::Secondary);
        assert_eq!(tab.list.selected_file_count(), 3);
        let (menu_out, _) = pump(&mut tab, &mut prefs, egui::RawInput::default());
        for expected in [
            "Open in Background (3 files)",
            "Open in External Editor (2 files)",
            "Open Directories (2)",
            "Copy Filenames (3)",
            "Copy Relative Paths (3)",
            "Copy Full Paths (3)",
            "Revert 2 Files to HEAD...",
            "Delete 3 Files from Working Tree...",
        ] {
            assert!(
                find_text_center(&menu_out.shapes, &|t| t == expected).is_some(),
                "expected multi-select menu item {expected:?}"
            );
        }
        let copy_rel_pos =
            find_text_center(&menu_out.shapes, &|t| t == "Copy Relative Paths (3)").unwrap();
        let (copy_out, _) = click(&mut tab, &mut prefs, copy_rel_pos, egui::PointerButton::Primary);
        assert_eq!(copied_texts(&copy_out), vec!["src/a.rs\nsrc/b.rs\nc.rs".to_owned()]);

        // Batch Revert and Delete open confirmation dialogs defaulting to No.
        let _ = pump(&mut tab, &mut prefs, key_input(Key::ArrowRight, Modifiers::ALT));
        let revert_confirm = tab
            .pending_confirm
            .as_ref()
            .expect("batch Revert must open confirmation dialog");
        assert_eq!(revert_confirm.kind, GitConfirmKind::Revert);
        assert!(revert_confirm.focus_no);
        assert_eq!(revert_confirm.entries.len(), 2); // a.rs & b.rs are revertible; c.rs is untracked
        tab.pending_confirm = None;

        let _ = pump(&mut tab, &mut prefs, key_input(Key::Delete, Modifiers::NONE));
        let delete_confirm = tab
            .pending_confirm
            .as_ref()
            .expect("batch Delete must open confirmation dialog");
        assert_eq!(delete_confirm.kind, GitConfirmKind::Delete);
        assert!(delete_confirm.focus_no);
        assert_eq!(delete_confirm.entries.len(), 3);
        tab.pending_confirm = None;

        // Mixed multi-selection where only 1 file is deletable names that exact file in the prompt.
        tab.entries.push(make_entry(dir.path(), "gone.rs", GitStatusKind::Deleted));
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.rebuild_flat();
        let a_idx = tab.flat_rows.iter().position(|r| r.name == "a.rs").unwrap();
        let gone_idx = tab.flat_rows.iter().position(|r| r.name == "gone.rs").unwrap();
        tab.request_delete_rows(&[a_idx, gone_idx]);
        let mixed_confirm = tab
            .pending_confirm
            .as_ref()
            .expect("mixed Delete should open confirmation dialog");
        assert_eq!(mixed_confirm.entries.len(), 1);
        assert_eq!(
            build_delete_prompt(
                &mixed_confirm.target_label,
                mixed_confirm.is_dir,
                &mixed_confirm.entries
            ),
            "Permanently delete src/a.rs from the working tree?"
        );
        tab.pending_confirm = None;

        // Ctrl+Home moves focus onto dir row 0 while preserving multi-selection; F10 still opens
        // the multi-file context menu anchored on a selected file.
        let _ = pump(&mut tab, &mut prefs, key_input(Key::A, Modifiers::COMMAND));
        let _ = pump(&mut tab, &mut prefs, key_input(Key::Home, Modifiers::COMMAND));
        assert_eq!(tab.list.selected_row, Some(0));
        assert_eq!(tab.list.selected_file_count(), 4);
        let _ = pump(&mut tab, &mut prefs, key_input(Key::F10, Modifiers::NONE));
        let (f10_out, _) = pump(&mut tab, &mut prefs, egui::RawInput::default());
        assert!(tab.list.is_context_menu_open());
        assert!(
            find_text_center(&f10_out.shapes, &|t| t == "Open in Background (4 files)").is_some(),
            "F10 after Ctrl+Home onto dir must still open the multi-file context menu"
        );
        let _ = pump(&mut tab, &mut prefs, key_input(Key::Escape, Modifiers::NONE));

        // While the filter TextEdit is focused, Ctrl+A / Shift+Arrow / Space must not alter tree selection.
        tab.set_selected_row(Some(a_idx));
        let _ = pump(&mut tab, &mut prefs, key_input(Key::F, Modifiers::COMMAND));
        let _ = pump(&mut tab, &mut prefs, key_input(Key::A, Modifiers::COMMAND));
        let _ = pump(&mut tab, &mut prefs, key_input(Key::ArrowDown, Modifiers::SHIFT));
        let _ = pump(&mut tab, &mut prefs, key_input(Key::Space, Modifiers::COMMAND));
        assert_eq!(
            tab.list.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![a_idx],
            "keyboard shortcuts while filter TextEdit is focused must not mutate tree selection"
        );
    }

    #[test]
    fn context_menu_open_directory_handles_files_dirs_multi_select_and_missing() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use crate::tree_list::test_support::{find_text_center, pointer_button_input};

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("a.rs"), "a").unwrap();
        std::fs::write(src_dir.join("b.rs"), "b").unwrap();

        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 12, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();
        tab.entries = vec![
            make_entry(dir.path(), "deleted_dir/old.rs", GitStatusKind::Deleted),
            make_entry(dir.path(), "src/a.rs", GitStatusKind::Modified),
            make_entry(dir.path(), "src/b.rs", GitStatusKind::Modified),
            make_entry(dir.path(), "gone.rs", GitStatusKind::Deleted),
        ];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        collect_initial_expanded_dirs(&tab.tree, &mut tab.expanded);
        tab.rebuild_flat();

        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut prefs = GitVcsSettings::default();
        let pump = |tab: &mut GitVcsTab, prefs: &mut GitVcsSettings, input: egui::RawInput| {
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, prefs, &palette, 13.0, &ext, true);
                });
            })
        };
        let click = |tab: &mut GitVcsTab,
                     prefs: &mut GitVcsSettings,
                     pos: egui::Pos2,
                     button: egui::PointerButton| {
            let _ = pump(tab, prefs, pointer_button_input(pos, button, true));
            pump(tab, prefs, pointer_button_input(pos, button, false))
        };

        let opened: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
        let opened_rec = Rc::clone(&opened);
        let _guard = crate::external_editor::install_system_default_test_hook(move |p| {
            opened_rec.borrow_mut().push(p.to_path_buf());
            Ok(())
        });

        // 1. Directory row `src/` opens `repo_root/src`.
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let src_pos = find_text_center(&frame.shapes, &|t| t == "src/").unwrap();
        let _ = click(&mut tab, &mut prefs, src_pos, egui::PointerButton::Secondary);
        let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let item_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Directory")
            .expect("directory row should show Open Directory");
        let _ = click(&mut tab, &mut prefs, item_pos, egui::PointerButton::Primary);
        assert_eq!(*opened.borrow(), vec![src_dir.clone()]);
        assert_eq!(
            tab.status_message.as_deref(),
            Some(format!("Opened directory: {}", src_dir.display()).as_str())
        );

        // 2. File row `src/a.rs` opens containing directory `repo_root/src`.
        opened.borrow_mut().clear();
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let a_pos = find_text_center(&frame.shapes, &|t| t == "a.rs").unwrap();
        let _ = click(&mut tab, &mut prefs, a_pos, egui::PointerButton::Secondary);
        let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let item_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Directory").unwrap();
        let _ = click(&mut tab, &mut prefs, item_pos, egui::PointerButton::Primary);
        assert_eq!(*opened.borrow(), vec![src_dir.clone()]);

        // 3. Top-level deleted file `gone.rs` opens `repo_root` even though the file is gone.
        opened.borrow_mut().clear();
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let gone_pos = find_text_center(&frame.shapes, &|t| t == "gone.rs").unwrap();
        let _ = click(&mut tab, &mut prefs, gone_pos, egui::PointerButton::Secondary);
        let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let item_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Directory").unwrap();
        let _ = click(&mut tab, &mut prefs, item_pos, egui::PointerButton::Primary);
        assert_eq!(*opened.borrow(), vec![dir.path().to_path_buf()]);

        // 4. Missing directory row `deleted_dir/` has disabled Open Directory (clicking opens nothing).
        opened.borrow_mut().clear();
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let del_dir_pos = find_text_center(&frame.shapes, &|t| t == "deleted_dir/").unwrap();
        let _ = click(&mut tab, &mut prefs, del_dir_pos, egui::PointerButton::Secondary);
        let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let item_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Directory")
            .expect("disabled Open Directory should still be rendered");
        let _ = click(&mut tab, &mut prefs, item_pos, egui::PointerButton::Primary);
        assert!(opened.borrow().is_empty());
        let _ = pump(
            &mut tab,
            &mut prefs,
            crate::tree_list::test_support::key_input(Key::Escape, Modifiers::NONE),
        );
        assert!(!tab.list.is_context_menu_open());

        // 5. Multi-select two files in the same folder (`src/a.rs` + `src/b.rs`):
        // deduplicates to singular "Open Directory" and opens `src/` once.
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let a_pos = find_text_center(&frame.shapes, &|t| t == "a.rs").unwrap();
        let b_pos = find_text_center(&frame.shapes, &|t| t == "b.rs").unwrap();
        let _ = click(&mut tab, &mut prefs, a_pos, egui::PointerButton::Primary);
        let _ = pump(
            &mut tab,
            &mut prefs,
            crate::tree_list::test_support::pointer_button_input_with_mods(
                b_pos,
                egui::PointerButton::Primary,
                true,
                Modifiers::SHIFT,
            ),
        );
        let _ = pump(
            &mut tab,
            &mut prefs,
            crate::tree_list::test_support::pointer_button_input_with_mods(
                b_pos,
                egui::PointerButton::Primary,
                false,
                Modifiers::SHIFT,
            ),
        );
        assert_eq!(tab.list.selected_file_count(), 2);

        let _ = click(&mut tab, &mut prefs, b_pos, egui::PointerButton::Secondary);
        let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let item_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Directory")
            .expect("multi-select in one folder should show singular Open Directory");
        let _ = click(&mut tab, &mut prefs, item_pos, egui::PointerButton::Primary);
        assert_eq!(*opened.borrow(), vec![src_dir.clone()]);

        // 6. Multi-select all files (Ctrl+A): spans `src/` and `repo_root` (skipping missing `deleted_dir/`).
        opened.borrow_mut().clear();
        let _ = pump(
            &mut tab,
            &mut prefs,
            crate::tree_list::test_support::key_input(Key::A, Modifiers::COMMAND),
        );
        let _ = click(&mut tab, &mut prefs, b_pos, egui::PointerButton::Secondary);
        let menu_out = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let item_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Directories (2)")
            .expect("multi-select across two existing folders should show Open Directories (2)");
        let _ = click(&mut tab, &mut prefs, item_pos, egui::PointerButton::Primary);
        assert_eq!(*opened.borrow(), vec![src_dir, dir.path().to_path_buf()]);
        assert_eq!(tab.status_message.as_deref(), Some("Opened 2 directories."));

        // 7. Multi-select where all selected files have missing directories disables Open Directory.
        opened.borrow_mut().clear();
        let missing_req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut missing_tab = GitVcsTab::new(&ctx, 13, missing_req, &GitVcsSettings::default());
        missing_tab.cancel_in_flight_scan();
        missing_tab.entries = vec![
            make_entry(dir.path(), "missing_a/one.rs", GitStatusKind::Deleted),
            make_entry(dir.path(), "missing_b/two.rs", GitStatusKind::Deleted),
        ];
        missing_tab.tree = crate::git_vcs::build_git_tree(&missing_tab.entries);
        collect_initial_expanded_dirs(&missing_tab.tree, &mut missing_tab.expanded);
        missing_tab.rebuild_flat();
        let _ = pump(
            &mut missing_tab,
            &mut prefs,
            crate::tree_list::test_support::key_input(Key::A, Modifiers::COMMAND),
        );
        let frame = pump(&mut missing_tab, &mut prefs, egui::RawInput::default());
        let one_pos = find_text_center(&frame.shapes, &|t| t == "one.rs").unwrap();
        let _ = click(&mut missing_tab, &mut prefs, one_pos, egui::PointerButton::Secondary);
        let menu_out = pump(&mut missing_tab, &mut prefs, egui::RawInput::default());
        let item_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Directory")
            .expect("disabled Open Directory should render when all selected dirs are missing");
        let _ = click(&mut missing_tab, &mut prefs, item_pos, egui::PointerButton::Primary);
        assert!(opened.borrow().is_empty());
        let _ = pump(
            &mut missing_tab,
            &mut prefs,
            crate::tree_list::test_support::key_input(Key::Escape, Modifiers::NONE),
        );

        // 8. AllSubmodules mode resolves both submodule directory rows and file rows under superproject root.
        opened.borrow_mut().clear();
        let sub_dir = dir.path().join("deps").join("submod");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(sub_dir.join("lib.rs"), "pub fn f() {}").unwrap();
        let sub_req = GitDiffRequest {
            repo_root: dir.path().to_path_buf(),
            left: GitSide::Tree {
                rev: "HEAD".into(),
                label: "HEAD".into(),
            },
            right: GitSide::Worktree,
            mode: GitDiffMode::AllSubmodules {
                no_rename_detection: false,
            },
        };
        let mut sub_tab = GitVcsTab::new(&ctx, 14, sub_req, &GitVcsSettings::default());
        sub_tab.cancel_in_flight_scan();
        sub_tab.entries = vec![GitEntry {
            repo_root: sub_dir.clone(),
            tree_path: std::path::Path::new("deps").join("submod").join("lib.rs"),
            rel_path: PathBuf::from("lib.rs"),
            orig_path: None,
            status_code: "M".into(),
            similarity: None,
            kind: GitStatusKind::Modified,
            left_present: true,
            right_present: true,
            right_is_symlink: false,
        }];
        sub_tab.tree = crate::git_vcs::build_git_tree(&sub_tab.entries);
        collect_initial_expanded_dirs(&sub_tab.tree, &mut sub_tab.expanded);
        sub_tab.rebuild_flat();

        for target_label in ["submod/", "lib.rs"] {
            opened.borrow_mut().clear();
            let frame = pump(&mut sub_tab, &mut prefs, egui::RawInput::default());
            let pos = find_text_center(&frame.shapes, &|t| t == target_label).unwrap();
            let _ = click(&mut sub_tab, &mut prefs, pos, egui::PointerButton::Secondary);
            let menu_out = pump(&mut sub_tab, &mut prefs, egui::RawInput::default());
            let item_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Directory").unwrap();
            let _ = click(&mut sub_tab, &mut prefs, item_pos, egui::PointerButton::Primary);
            assert_eq!(*opened.borrow(), vec![sub_dir.clone()]);
        }
    }

    #[test]
    fn async_line_deltas_render_inline_with_green_plus_red_minus_and_binary() {
        use std::process::Command;
        use crate::tree_list::test_support::{find_text_center, find_text_rect};

        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .env("LC_ALL", "C")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/mod.txt"), "a\nb\nc\n").unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"\x00\x01").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);

        std::fs::write(dir.path().join("sub/mod.txt"), "a\nb1\nb2\nc\n").unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"\x00\x09").unwrap();
        std::fs::write(dir.path().join("new.txt"), "n1\nn2\nn3\n").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut prefs = GitVcsSettings::default();
        let mut tab = GitVcsTab::new(
            &ctx,
            15,
            GitDiffRequest::status(dir.path().to_path_buf()),
            &prefs,
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut last_out = None;
        while tab.scan.is_some() || tab.delta_scan.is_some() || last_out.is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for git scan and async line deltas"
            );
            last_out = Some(ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
                });
            }));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Pump one final frame after the last delta batch was ingested.
        let frame = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });

        let mod_rect = find_text_rect(&frame.shapes, &|t| t == "mod.txt")
            .expect("mod.txt label should be rendered");
        let delta_rect = find_text_rect(&frame.shapes, &|t| t == "(+2, -1)")
            .expect("(+2, -1) inline delta should be rendered");
        assert!(
            delta_rect.min.x >= mod_rect.max.x && (delta_rect.center().y - mod_rect.center().y).abs() < 4.0,
            "delta {delta_rect:?} should be inline after mod.txt {mod_rect:?}"
        );
        assert!(
            find_text_center(&frame.shapes, &|t| t == "(+3, -0)").is_some(),
            "untracked file should display (+3, -0)"
        );
        assert!(
            find_text_center(&frame.shapes, &|t| t == "(binary)").is_some(),
            "binary file should display (binary)"
        );

        // Verify directory row `sub/` has no delta on its line.
        let sub_rect = find_text_rect(&frame.shapes, &|t| t == "sub/").unwrap();
        let any_delta_on_dir_row = frame.shapes.iter().any(|clipped| {
            if let egui::epaint::Shape::Text(ts) = &clipped.shape {
                let text = ts.galley.text();
                (text.starts_with("(+") || text == "(binary)")
                    && (ts.pos.y - sub_rect.min.y).abs() < 6.0
            } else {
                false
            }
        });
        assert!(!any_delta_on_dir_row, "directory rows must not show line deltas");

        // Verify green added and red removed colors in the painted delta galley.
        let mut saw_colored = false;
        for clipped in &frame.shapes {
            if let egui::epaint::Shape::Text(ts) = &clipped.shape {
                if ts.galley.text() == "(+2, -1)" {
                    let plus = ts
                        .galley
                        .job
                        .sections
                        .iter()
                        .find(|s| &ts.galley.text()[s.byte_range.clone()] == "+2")
                        .unwrap();
                    let minus = ts
                        .galley
                        .job
                        .sections
                        .iter()
                        .find(|s| &ts.galley.text()[s.byte_range.clone()] == "-1")
                        .unwrap();
                    assert_eq!(plus.format.color, palette.status_added);
                    assert_eq!(minus.format.color, palette.status_deleted);
                    saw_colored = true;
                }
            }
        }
        assert!(saw_colored);
    }

    #[test]
    fn right_click_keeps_tree_unfocused_and_cancelled_initial_scan_reports_message() {
        use crate::tree_list::test_support::{find_text_center, key_input, pointer_button_input};

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 16, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();

        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: false,
            command: "nonexistent-editor-cmd".into(),
        };
        let mut prefs = GitVcsSettings::default();
        let pump = |tab: &mut GitVcsTab, prefs: &mut GitVcsSettings, input: egui::RawInput| {
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, prefs, &palette, 13.0, &ext, true);
                });
            })
        };

        // Before an initial scan finishes, empty entries with no active scan must not claim clean.
        let cancelled_frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        assert!(
            find_text_center(&cancelled_frame.shapes, &|t| t == "Working tree is clean.").is_none()
        );
        assert!(
            find_text_center(&cancelled_frame.shapes, &|t| t.contains("cancelled")).is_some()
        );

        // Once the initial scan has completed with no entries, show the clean-tree message.
        tab.has_completed_initial_scan = true;
        let clean_frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        assert!(
            find_text_center(&clean_frame.shapes, &|t| t == "Working tree is clean.").is_some()
        );

        // Right-clicking a row while filter input holds focus opens the menu without focusing tree_focus_id.
        tab.entries = vec![
            make_entry(dir.path(), "a.rs", GitStatusKind::Modified),
            make_entry(dir.path(), "b.rs", GitStatusKind::Untracked),
        ];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.rebuild_flat();
        assert_eq!(tab.visible_file_count, 2);

        let _ = pump(&mut tab, &mut prefs, key_input(Key::F, Modifiers::COMMAND));
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let a_pos = find_text_center(&frame.shapes, &|t| t == "a.rs").unwrap();
        let _ = pump(
            &mut tab,
            &mut prefs,
            pointer_button_input(a_pos, egui::PointerButton::Secondary, true),
        );
        let _ = pump(
            &mut tab,
            &mut prefs,
            pointer_button_input(a_pos, egui::PointerButton::Secondary, false),
        );
        assert!(tab.list.is_context_menu_open());
        assert!(!ctx.memory(|m| m.has_focus(tab.id.with("tree_focus"))));

        // Close menu, then primary-clicking focuses tree_focus_id.
        let _ = pump(&mut tab, &mut prefs, key_input(Key::Escape, Modifiers::NONE));
        let _ = pump(
            &mut tab,
            &mut prefs,
            pointer_button_input(a_pos, egui::PointerButton::Primary, true),
        );
        let _ = pump(
            &mut tab,
            &mut prefs,
            pointer_button_input(a_pos, egui::PointerButton::Primary, false),
        );
        assert!(ctx.memory(|m| m.has_focus(tab.id.with("tree_focus"))));

        // Batch external open caps launching cleanly without opening over the limit.
        let many_count = crate::tree_list::MAX_BATCH_EXTERNAL_LAUNCHES + 2;
        tab.entries = (0..many_count)
            .map(|i| {
                let name = format!("f{i}.txt");
                std::fs::write(dir.path().join(&name), "x").unwrap();
                make_entry(dir.path(), &name, GitStatusKind::Modified)
            })
            .collect();
        let indices: Vec<usize> = (0..many_count).collect();
        tab.open_entries_external(&indices, &ext);
        assert!(tab
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("Refusing to open more than")));
    }

    #[test]
    fn caches_action_flags_and_multi_menu_snapshot_and_clears_on_close_or_error() {
        use crate::tree_list::test_support::{find_text_center, key_input, pointer_button_input};

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "a").unwrap();
        std::fs::write(dir.path().join("b.rs"), "b").unwrap();
        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 17, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();
        tab.entries = vec![
            make_entry(dir.path(), "a.rs", GitStatusKind::Modified),
            make_entry(dir.path(), "b.rs", GitStatusKind::Untracked),
        ];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.rebuild_flat();
        assert_eq!(tab.visible_file_count, 2);

        // Single untracked file -> deletable, not revertible.
        tab.set_selected_row(Some(1));
        assert_eq!(tab.selected_action_flags(), (false, true));
        assert!(tab.cached_action_flags.is_some());

        // Switching to modified file invalidates cache -> both revertible and deletable.
        tab.set_selected_row(Some(0));
        assert_eq!(tab.selected_action_flags(), (true, true));

        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut prefs = GitVcsSettings::default();
        let pump = |tab: &mut GitVcsTab, prefs: &mut GitVcsSettings, input: egui::RawInput| {
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, prefs, &palette, 13.0, &ext, true);
                });
            })
        };

        let _ = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let _ = pump(&mut tab, &mut prefs, key_input(Key::A, Modifiers::COMMAND));
        let frame = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let a_pos = find_text_center(&frame.shapes, &|t| t == "a.rs").unwrap();
        let _ = pump(
            &mut tab,
            &mut prefs,
            pointer_button_input(a_pos, egui::PointerButton::Secondary, true),
        );
        let _ = pump(
            &mut tab,
            &mut prefs,
            pointer_button_input(a_pos, egui::PointerButton::Secondary, false),
        );
        assert!(tab.list.is_context_menu_open());
        let _ = pump(&mut tab, &mut prefs, egui::RawInput::default());
        let cached_key = tab.cached_multi_menu.as_ref().expect("snapshot cached").1;
        let _ = pump(&mut tab, &mut prefs, egui::RawInput::default());
        assert_eq!(
            tab.cached_multi_menu.as_ref().map(|(_, k, _)| *k),
            Some(cached_key)
        );

        let _ = pump(&mut tab, &mut prefs, key_input(Key::Escape, Modifiers::NONE));
        assert!(!tab.list.is_context_menu_open());
        assert!(tab.cached_multi_menu.is_none());

        // Scan error clears cached counts and flat rows.
        let (tx, rx) = mpsc::channel();
        tx.send(crate::git_vcs::GitScanResult {
            resolved_request: None,
            entries: Err("boom".into()),
            tree: Vec::new(),
            header_summary: None,
            elapsed_ms: 0.0,
            cancelled: false,
        })
        .unwrap();
        tab.scan = Some(GitScanHandle {
            rx,
            cancel: std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new()),
        });
        tab.poll_scan(&ctx);
        assert_eq!(tab.visible_file_count, 0);
        assert!(tab.cached_action_flags.is_none());
        assert!(tab.cached_multi_menu.is_none());
    }

    #[test]
    fn selection_distinguishes_deleted_and_untracked_rows_with_same_path() {
        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 18, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();

        let deleted = make_entry(dir.path(), "foo.txt", GitStatusKind::Deleted);
        let untracked = make_entry(dir.path(), "foo.txt", GitStatusKind::Untracked);
        tab.entries = vec![deleted.clone(), untracked.clone()];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.rebuild_flat();
        assert_eq!(tab.flat_rows.len(), 2);
        assert_eq!(tab.flat_rows[0].kind, GitStatusKind::Deleted);
        assert_eq!(tab.flat_rows[1].kind, GitStatusKind::Untracked);

        // Selecting only `D  foo.txt` and rebuilding restores strictly that row.
        tab.set_selected_row(Some(0));
        tab.rebuild_flat();
        assert_eq!(tab.list.selected_row, Some(0));
        assert_eq!(
            tab.list.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![0]
        );

        // Selection follows the deleted entry when the pair reorders.
        tab.entries = vec![untracked.clone(), deleted.clone()];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.rebuild_flat();
        assert_eq!(tab.flat_rows[0].kind, GitStatusKind::Untracked);
        assert_eq!(tab.flat_rows[1].kind, GitStatusKind::Deleted);
        assert_eq!(tab.list.selected_row, Some(1));
        assert_eq!(
            tab.list.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1]
        );

        // Ctrl+Click adds and removes `?? foo.txt` and `D  foo.txt` independently.
        let rows = &tab.flat_rows;
        tab.list.handle_click_tagged(
            TreeRowClick {
                row: 0,
                secondary: false,
                modifiers: Modifiers::COMMAND,
            },
            rows.len(),
            |i| row_selection_info(&rows[i]),
        );
        assert_eq!(
            tab.list.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![0, 1]
        );
        tab.list.handle_click_tagged(
            TreeRowClick {
                row: 1,
                secondary: false,
                modifiers: Modifiers::COMMAND,
            },
            rows.len(),
            |i| row_selection_info(&rows[i]),
        );
        tab.rebuild_flat();
        assert_eq!(tab.list.selected_row, Some(1));
        assert_eq!(
            tab.list.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![0]
        );

        // Stepping to `?? foo.txt` tracks strictly the untracked row across rebuilds.
        tab.step_change(1, 20.0);
        assert_eq!(tab.list.selected_row, Some(0));
        tab.entries = vec![deleted, untracked];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.rebuild_flat();
        assert_eq!(tab.list.selected_row, Some(1));
        assert_eq!(
            tab.list.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[test]
    fn vcs_toolbar_summary_wraps_and_toast_never_overlaps_controls() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let req = GitDiffRequest::status(dir.path().to_path_buf());
        let mut tab = GitVcsTab::new(&ctx, 19, req, &GitVcsSettings::default());
        tab.cancel_in_flight_scan();
        tab.entries = vec![
            make_entry(dir.path(), "alpha.rs", GitStatusKind::Modified),
            make_entry(dir.path(), "beta.rs", GitStatusKind::Modified),
        ];
        tab.tree = crate::git_vcs::build_git_tree(&tab.entries);
        tab.rebuild_flat();
        tab.elapsed_ms = 1.8;
        tab.set_selected_row(Some(0));
        let rows = &tab.flat_rows;
        tab.list.handle_click_tagged(
            TreeRowClick {
                row: 1,
                secondary: false,
                modifiers: Modifiers::COMMAND,
            },
            rows.len(),
            |i| row_selection_info(&rows[i]),
        );
        tab.set_status_message("Opened 2 tabs in background.");
        let palette = Palette::for_theme(crate::theme::ThemeId::Light);

        let mut saw_inline = false;
        let mut saw_wrapped = false;
        for width_i in (360..=1500).step_by(40) {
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
            crate::status_ui::assert_no_text_overlap_or_overflow(&texts, width, "vcs_toolbar");
            assert!(
                texts
                    .iter()
                    .any(|(t, _)| t.contains("Opened 2 tabs in background.")),
                "width={width}: expected background-open toast text"
            );
            let collapse_rect = texts
                .iter()
                .find(|(t, _)| t == "Collapse all")
                .map(|(_, r)| *r)
                .unwrap();
            let summary_rect = texts
                .iter()
                .find(|(t, _)| t.contains("changed (1.8 ms)"))
                .map(|(_, r)| *r)
                .unwrap();
            if (summary_rect.center().y - collapse_rect.center().y).abs() < 4.0 {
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
