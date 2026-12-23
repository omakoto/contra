use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;

use eframe::egui::{
    self, vec2, Align, Button, Color32, Id, Key, Layout, Modifiers, RichText, ScrollArea, Ui,
    Window,
};

use crate::dir_diff::{
    checked_child_path, collect_all_dir_paths, collect_changed_dir_paths, copy_entry, delete_entry,
    flatten_tree, populate_one_side_children, spawn_dir_scan, DirCompareOptions, DirCounts,
    DirFilter, DirNode, DirScanHandle, EntryStatus, FlatDirRow,
};
use crate::external_editor::ExternalEditorConfig;
use crate::filters::{CompiledFileFilters, FileFilterRule};
use crate::fonts::{tree_arrow_width, tree_font_metrics, TreeFontMetrics};
use crate::settings::DirDiffSettings;
use crate::theme::Palette;
use crate::tree_list::TreeListState;

pub struct DirOpenAction {
    pub left: Option<PathBuf>,
    pub right: Option<PathBuf>,
    pub rel_path: PathBuf,
}

enum DirConfirmAction {
    CopyOverwrite {
        rel_path: PathBuf,
        to_right: bool,
        src: PathBuf,
        dst: PathBuf,
        src_is_dir: bool,
        dst_is_dir: bool,
    },
    Delete {
        rel_path: PathBuf,
        left: Option<PathBuf>,
        right: Option<PathBuf>,
        is_dir: bool,
    },
}

#[derive(Clone, Copy)]
enum DirShortcut {
    CopyToLeft,
    CopyToRight,
    Delete,
    StepChange(i32),
    OpenExternal,
    SwapPanes,
    StopAction,
    OpenContextMenu,
}

#[derive(Default)]
struct ToolbarOutcome {
    rescan: bool,
    filters_changed: bool,
    refilter: bool,
    filter_focused: bool,
    copy_to_left: bool,
    copy_to_right: bool,
    delete_selected: bool,
}

enum DirRowAction {
    ToggleDir(PathBuf),
    OpenDiff(usize),
    OpenExternal(usize),
    CopyText { label: &'static str, text: String },
    CopyToLeft(usize),
    CopyToRight(usize),
    DeleteRow(usize),
}

pub(crate) struct DirActionOutcome {
    pub(crate) status_message: String,
    pub(crate) rescan: bool,
}

pub struct DirDiffTab {
    id: Id,
    title: String,
    left_root: PathBuf,
    right_root: PathBuf,
    options: DirCompareOptions,
    filter: DirFilter,
    nodes: Vec<DirNode>,
    counts: DirCounts,
    elapsed_ms: f32,
    expanded: HashSet<PathBuf>,
    has_completed_initial_scan: bool,
    flat_rows: Vec<FlatDirRow>,
    list: TreeListState,
    scan: Option<DirScanHandle>,
    action_rx: Option<(&'static str, Receiver<DirActionOutcome>)>,
    pending_rescan: bool,
    scan_error: Option<String>,
    status_message: Option<String>,
    pending_confirm: Option<DirConfirmAction>,
    cancelled: bool,
}

impl DirDiffTab {
    pub fn new(
        ctx: &egui::Context,
        id_seed: u64,
        left_root: PathBuf,
        right_root: PathBuf,
        prefs: &DirDiffSettings,
        file_filters: &[FileFilterRule],
    ) -> Self {
        let options = DirCompareOptions {
            quick_stat: prefs.quick_stat,
            file_filters: Arc::new(CompiledFileFilters::compile(file_filters)),
        };
        let scan = spawn_dir_scan(
            ctx.clone(),
            left_root.clone(),
            right_root.clone(),
            options.clone(),
        );
        Self::new_with_scan(id_seed, left_root, right_root, prefs, options, scan)
    }

    pub fn new_with_scan(
        id_seed: u64,
        left_root: PathBuf,
        right_root: PathBuf,
        prefs: &DirDiffSettings,
        options: DirCompareOptions,
        scan: DirScanHandle,
    ) -> Self {
        let ln = crate::path_display_name(&left_root);
        let rn = crate::path_display_name(&right_root);
        let filter = DirFilter {
            show_same: prefs.show_same,
            show_modified: prefs.show_modified,
            show_left_only: prefs.show_left_only,
            show_right_only: prefs.show_right_only,
            query: String::new(),
        };
        Self {
            id: Id::new(("dir_diff_tab", id_seed)),
            title: format!("{ln} <> {rn}"),
            left_root,
            right_root,
            options,
            filter,
            nodes: Vec::new(),
            counts: DirCounts::default(),
            elapsed_ms: 0.0,
            expanded: HashSet::new(),
            has_completed_initial_scan: false,
            flat_rows: Vec::new(),
            list: TreeListState::new(),
            scan: Some(scan),
            action_rx: None,
            pending_rescan: false,
            scan_error: None,
            status_message: None,
            pending_confirm: None,
            cancelled: false,
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn has_modal_open(&self) -> bool {
        self.pending_confirm.is_some()
    }

    pub fn is_mutating(&self) -> bool {
        self.action_rx.is_some()
    }

    #[cfg(test)]
    pub(crate) fn start_test_in_flight_action(
        &mut self,
    ) -> std::sync::mpsc::Sender<DirActionOutcome> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.action_rx = Some(("Copying...", rx));
        tx
    }

    #[cfg(test)]
    pub(crate) fn list_selected_for_test(&self) -> Option<usize> {
        self.list.selected_row
    }

    #[cfg(test)]
    pub(crate) fn is_context_menu_open_for_test(&self) -> bool {
        self.list.is_context_menu_open()
    }

    pub fn notify_close_blocked_by_mutation(&mut self) {
        self.status_message = Some(
            "Wait for the running directory copy/delete operation to finish before closing.".into(),
        );
    }

    pub fn poll_action(&mut self, ctx: &egui::Context) {
        if let Some((_, rx)) = &self.action_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.action_rx = None;
                    self.status_message = Some(outcome.status_message);
                    if outcome.rescan || std::mem::take(&mut self.pending_rescan) {
                        self.restart_scan(ctx);
                    }
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.action_rx = None;
                    self.pending_rescan = false;
                    self.status_message =
                        Some("Directory action thread terminated unexpectedly.".into());
                    self.restart_scan(ctx);
                    ctx.request_repaint();
                }
            }
        }
    }

    pub fn set_file_filters(&mut self, ctx: &egui::Context, rules: &[FileFilterRule]) {
        self.options.file_filters = Arc::new(CompiledFileFilters::compile(rules));
        self.restart_scan(ctx);
    }

    fn swap_roots(&mut self, ctx: &egui::Context) {
        if self.action_rx.is_some() {
            return;
        }
        std::mem::swap(&mut self.left_root, &mut self.right_root);
        let ln = crate::path_display_name(&self.left_root);
        let rn = crate::path_display_name(&self.right_root);
        self.title = format!("{ln} <> {rn}");
        // Clear pre-swap rows immediately so copy/delete shortcuts cannot act on
        // stale left/right orientation while the rescan is in flight.
        self.nodes.clear();
        self.flat_rows.clear();
        self.list.clear_selection();
        self.pending_confirm = None;
        self.status_message = Some("Swapped left and right directories.".into());
        self.restart_scan(ctx);
    }

    fn request_copy(&mut self, ctx: &egui::Context, to_right: bool) {
        if let Some(row_idx) = self.list.selected_row {
            self.request_copy_row(ctx, row_idx, to_right);
        }
    }

    fn request_copy_row(&mut self, ctx: &egui::Context, row_idx: usize, to_right: bool) {
        if self.action_rx.is_some() {
            return;
        }
        let Some(row) = self.flat_rows.get(row_idx).cloned() else {
            return;
        };
        let (src_root, dst_root) = if to_right {
            (&self.left_root, &self.right_root)
        } else {
            (&self.right_root, &self.left_root)
        };
        let (src, dst) = match (
            checked_child_path(src_root, &row.rel_path),
            checked_child_path(dst_root, &row.rel_path),
        ) {
            (Ok(s), Ok(d)) => (s, d),
            (Err(err), _) | (_, Err(err)) => {
                self.status_message = Some(err);
                return;
            }
        };
        let Ok(src_meta) = fs::symlink_metadata(&src) else {
            self.status_message = Some(if to_right {
                "Nothing on left side to copy.".into()
            } else {
                "Nothing on right side to copy.".into()
            });
            return;
        };
        if let Ok(dst_meta) = fs::symlink_metadata(&dst) {
            self.pending_confirm = Some(DirConfirmAction::CopyOverwrite {
                rel_path: row.rel_path,
                to_right,
                src,
                dst,
                src_is_dir: src_meta.file_type().is_dir(),
                dst_is_dir: dst_meta.file_type().is_dir(),
            });
        } else {
            self.execute_copy(ctx, &row.rel_path, to_right, &src, &dst);
        }
    }

    fn execute_copy(
        &mut self,
        ctx: &egui::Context,
        rel_path: &std::path::Path,
        to_right: bool,
        src: &std::path::Path,
        dst: &std::path::Path,
    ) {
        if self.action_rx.is_some() {
            return;
        }
        let rel = rel_path.to_path_buf();
        let src = src.to_path_buf();
        let dst = dst.to_path_buf();
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("contra-dir-copy".into())
            .spawn(move || {
                let outcome = match copy_entry(&src, &dst) {
                    Ok(warning) => {
                        let side = if to_right { "right" } else { "left" };
                        let status_message = match warning {
                            None => format!("Copied {} to {side}.", rel.display()),
                            Some(warn) => {
                                format!("Copied {} to {side}, but {warn}", rel.display())
                            }
                        };
                        DirActionOutcome {
                            status_message,
                            rescan: true,
                        }
                    }
                    Err(err) => DirActionOutcome {
                        status_message: err,
                        rescan: false,
                    },
                };
                let _ = tx.send(outcome);
                ctx_clone.request_repaint();
            }) {
            Ok(_) => {
                if let Some(prev) = self.scan.take() {
                    prev.cancel.store(true, Ordering::Relaxed);
                }
                self.action_rx = Some(("Copying...", rx));
            }
            Err(err) => {
                self.status_message = Some(format!("Failed to start copy thread: {err}"));
            }
        }
    }

    fn request_delete(&mut self) {
        if let Some(row_idx) = self.list.selected_row {
            self.request_delete_row(row_idx);
        }
    }

    fn request_delete_row(&mut self, row_idx: usize) {
        if self.action_rx.is_some() {
            return;
        }
        let Some(row) = self.flat_rows.get(row_idx).cloned() else {
            return;
        };
        let left = checked_child_path(&self.left_root, &row.rel_path)
            .ok()
            .filter(|p| fs::symlink_metadata(p).is_ok());
        let right = checked_child_path(&self.right_root, &row.rel_path)
            .ok()
            .filter(|p| fs::symlink_metadata(p).is_ok());
        if left.is_none() && right.is_none() {
            self.status_message = Some("Selected entry does not exist on disk.".into());
            return;
        }
        let is_dir = left
            .as_deref()
            .and_then(|p| fs::symlink_metadata(p).ok())
            .is_some_and(|m| m.file_type().is_dir())
            || right
                .as_deref()
                .and_then(|p| fs::symlink_metadata(p).ok())
                .is_some_and(|m| m.file_type().is_dir());
        self.pending_confirm = Some(DirConfirmAction::Delete {
            rel_path: row.rel_path,
            left,
            right,
            is_dir,
        });
    }

    fn open_selected_external(&mut self, external_editor: &ExternalEditorConfig) {
        if let Some(row_idx) = self.list.selected_row {
            self.open_row_external(row_idx, external_editor);
        }
    }

    fn open_row_external(&mut self, row_idx: usize, external_editor: &ExternalEditorConfig) {
        let Some(row) = self.flat_rows.get(row_idx).cloned() else {
            return;
        };
        let mut targets = Vec::new();
        if let Ok(lp) = checked_child_path(&self.left_root, &row.rel_path) {
            if lp.exists() {
                targets.push(lp);
            }
        }
        if let Ok(rp) = checked_child_path(&self.right_root, &row.rel_path) {
            if rp.exists() {
                targets.push(rp);
            }
        }
        if targets.is_empty() {
            self.status_message =
                Some("Selected entry does not exist on disk (or is a dangling symlink).".into());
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
            self.status_message = Some(errors.join("; "));
        } else {
            self.status_message = Some(format!(
                "Opened {} ({opened} side(s)) in external editor.",
                row.rel_path.display()
            ));
        }
    }

    fn step_change(&mut self, delta: i32, row_stride: f32) -> Option<f32> {
        let rows = &self.flat_rows;
        self.list.step_matching(
            delta,
            rows.len(),
            row_stride,
            |i| !matches!(rows[i].status, EntryStatus::Same),
            |i| (rows[i].rel_path.clone(), rows[i].is_dir),
        )
    }

    fn set_selected_row(&mut self, row: Option<usize>) {
        let rows = &self.flat_rows;
        self.list
            .set_selected_row(row, rows.len(), |i| (rows[i].rel_path.clone(), rows[i].is_dir));
    }

    pub fn show_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
        let Some(action) = self.pending_confirm.take() else {
            return;
        };
        let esc_pressed = ctx.input_mut(crate::escape_shortcut_pressed);
        let dismissed = match &action {
            DirConfirmAction::CopyOverwrite {
                rel_path,
                to_right,
                src,
                dst,
                src_is_dir,
                dst_is_dir,
            } => {
                let (confirmed, closed) = self.show_copy_overwrite_modal(
                    ctx,
                    palette,
                    rel_path,
                    src,
                    dst,
                    *src_is_dir,
                    *dst_is_dir,
                );
                if confirmed {
                    self.execute_copy(ctx, rel_path, *to_right, src, dst);
                    ctx.request_repaint();
                    return;
                }
                closed || esc_pressed
            }
            DirConfirmAction::Delete {
                rel_path,
                left,
                right,
                is_dir,
            } => {
                let (del_left, del_right, closed) = self.show_delete_modal(
                    ctx,
                    palette,
                    rel_path,
                    left.as_deref(),
                    right.as_deref(),
                    *is_dir,
                );
                if del_left || del_right {
                    self.execute_delete(
                        ctx,
                        rel_path,
                        del_left.then_some(left.as_deref()).flatten(),
                        del_right.then_some(right.as_deref()).flatten(),
                    );
                    ctx.request_repaint();
                    return;
                }
                closed || esc_pressed
            }
        };
        if dismissed {
            ctx.request_repaint();
        } else {
            self.pending_confirm = Some(action);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_copy_overwrite_modal(
        &self,
        ctx: &egui::Context,
        palette: &Palette,
        rel_path: &std::path::Path,
        src: &std::path::Path,
        dst: &std::path::Path,
        src_is_dir: bool,
        dst_is_dir: bool,
    ) -> (bool, bool) {
        let mut confirmed = false;
        let mut closed = false;
        let mut open = true;
        let prompt = match (dst_is_dir, src_is_dir) {
            (true, true) => format!(
                "Replace existing directory {}? All files currently in the destination directory (including unique, hidden, and filtered entries such as .git) will be permanently deleted, and all source entries (including filtered ones) will be copied.",
                rel_path.display()
            ),
            (true, false) => format!(
                "Replace existing directory {} and all its contents (including hidden and filtered entries such as .git) with file?",
                rel_path.display()
            ),
            (false, true) => format!(
                "Overwrite existing file {} with directory (including hidden and filtered entries)?",
                rel_path.display()
            ),
            (false, false) => format!("Overwrite existing {}?", rel_path.display()),
        };
        Window::new("Confirm Overwrite")
            .id(self.id.with("confirm_copy"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(prompt);
                ui.label(
                    RichText::new(format!("From: {}", src.display()))
                        .small()
                        .color(palette.muted),
                );
                ui.label(
                    RichText::new(format!("To:   {}", dst.display()))
                        .small()
                        .color(palette.muted),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Overwrite").clicked() {
                        confirmed = true;
                        closed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        closed = true;
                    }
                });
            });
        (confirmed, closed || !open)
    }

    fn show_delete_modal(
        &self,
        ctx: &egui::Context,
        palette: &Palette,
        rel_path: &std::path::Path,
        left: Option<&std::path::Path>,
        right: Option<&std::path::Path>,
        is_dir: bool,
    ) -> (bool, bool, bool) {
        let mut delete_left = false;
        let mut delete_right = false;
        let mut closed = false;
        let mut open = true;
        let dir_note = if is_dir {
            " (directory, including hidden and filtered entries such as .git)"
        } else {
            ""
        };
        Window::new("Confirm Delete")
            .id(self.id.with("confirm_delete"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Permanently delete {}{}?",
                    rel_path.display(),
                    dir_note
                ));
                if let Some(lp) = left {
                    ui.label(
                        RichText::new(format!("Left:  {}", lp.display()))
                            .small()
                            .color(palette.muted),
                    );
                }
                if let Some(rp) = right {
                    ui.label(
                        RichText::new(format!("Right: {}", rp.display()))
                            .small()
                            .color(palette.muted),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if left.is_some() && ui.button("Delete Left").clicked() {
                        delete_left = true;
                        closed = true;
                    }
                    if right.is_some() && ui.button("Delete Right").clicked() {
                        delete_right = true;
                        closed = true;
                    }
                    if left.is_some() && right.is_some() && ui.button("Delete Both").clicked() {
                        delete_left = true;
                        delete_right = true;
                        closed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        closed = true;
                    }
                });
            });
        (delete_left, delete_right, closed || !open)
    }

    fn execute_delete(
        &mut self,
        ctx: &egui::Context,
        rel_path: &std::path::Path,
        left: Option<&std::path::Path>,
        right: Option<&std::path::Path>,
    ) {
        if self.action_rx.is_some() {
            return;
        }
        let targets: Vec<PathBuf> = [left, right]
            .into_iter()
            .flatten()
            .map(PathBuf::from)
            .collect();
        if targets.is_empty() {
            return;
        }
        let rel = rel_path.to_path_buf();
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("contra-dir-delete".into())
            .spawn(move || {
                let mut errors = Vec::new();
                let mut deleted = 0usize;
                for target in &targets {
                    match delete_entry(target) {
                        Ok(()) => deleted += 1,
                        Err(err) => errors.push(err),
                    }
                }
                let status_message = if !errors.is_empty() {
                    errors.join("; ")
                } else {
                    format!("Deleted {} ({deleted} side(s)).", rel.display())
                };
                // Always rescan so partial recursive directory deletions stay in sync with disk.
                let _ = tx.send(DirActionOutcome {
                    status_message,
                    rescan: true,
                });
                ctx_clone.request_repaint();
            }) {
            Ok(_) => {
                if let Some(prev) = self.scan.take() {
                    prev.cancel.store(true, Ordering::Relaxed);
                }
                self.action_rx = Some(("Deleting...", rx));
            }
            Err(err) => {
                self.status_message = Some(format!("Failed to start delete thread: {err}"));
            }
        }
    }

    fn handle_shortcuts(
        &mut self,
        ui: &Ui,
        row_stride: f32,
        external_editor: &ExternalEditorConfig,
    ) -> Option<f32> {
        const NONE: Modifiers = Modifiers::NONE;
        const ALT: Modifiers = Modifiers::ALT;
        const CMD: Modifiers = Modifiers::COMMAND;
        const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
        const DIR_BINDINGS: &[(Modifiers, Key, DirShortcut)] = &[
            (NONE, Key::Escape, DirShortcut::StopAction),
            (ALT, Key::ArrowLeft, DirShortcut::CopyToLeft),
            (ALT, Key::ArrowRight, DirShortcut::CopyToRight),
            (NONE, Key::Delete, DirShortcut::Delete),
            (ALT, Key::Delete, DirShortcut::Delete),
            (ALT, Key::ArrowUp, DirShortcut::StepChange(-1)),
            (ALT, Key::ArrowDown, DirShortcut::StepChange(1)),
            (CMD, Key::E, DirShortcut::StepChange(-1)),
            (CMD, Key::D, DirShortcut::StepChange(1)),
            (CMD_SHIFT, Key::O, DirShortcut::OpenExternal),
            (ALT, Key::Backslash, DirShortcut::SwapPanes),
            (NONE, Key::F10, DirShortcut::OpenContextMenu),
        ];
        let action = ui.input_mut(|i| crate::consume_exact_binding(i, DIR_BINDINGS))?;
        match action {
            DirShortcut::StopAction => {
                if let Some(handle) = &self.scan {
                    handle.cancel.store(true, Ordering::Relaxed);
                } else {
                    self.status_message = None;
                }
            }
            DirShortcut::CopyToLeft => self.request_copy(ui.ctx(), false),
            DirShortcut::CopyToRight => self.request_copy(ui.ctx(), true),
            DirShortcut::Delete => self.request_delete(),
            DirShortcut::StepChange(delta) => return self.step_change(delta, row_stride),
            DirShortcut::OpenExternal => self.open_selected_external(external_editor),
            DirShortcut::SwapPanes => self.swap_roots(ui.ctx()),
            DirShortcut::OpenContextMenu => {
                return self
                    .list
                    .request_keyboard_context_menu(self.flat_rows.len(), row_stride);
            }
        }
        None
    }

    fn restart_scan(&mut self, ctx: &egui::Context) {
        self.list.pending_keyboard_menu.clear();
        if self.action_rx.is_some() {
            self.pending_rescan = true;
            return;
        }
        self.pending_rescan = false;
        if let Some(prev) = self.scan.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        self.cancelled = false;
        self.scan = Some(spawn_dir_scan(
            ctx.clone(),
            self.left_root.clone(),
            self.right_root.clone(),
            self.options.clone(),
        ));
    }

    fn rebuild_flat(&mut self) {
        self.flat_rows = flatten_tree(&self.nodes, &self.expanded, &self.filter);
        let rows = &self.flat_rows;
        self.list.restore_selection(rows.len(), |i, (path, is_dir)| {
            rows[i].rel_path == *path && rows[i].is_dir == *is_dir
        });
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        self.poll_action(ctx);
        let Some(handle) = &self.scan else {
            return;
        };
        match handle.rx.try_recv() {
            Ok(result) => {
                self.scan = None;
                self.elapsed_ms = result.elapsed_ms;
                self.cancelled = result.cancelled;
                if result.cancelled {
                    // Preserve any previously completed tree, counts, and expanded
                    // folder state when a scan is cancelled mid-flight.
                    return;
                }
                self.scan_error = None;
                self.nodes = result.nodes;
                self.counts = result.counts;
                if !self.has_completed_initial_scan {
                    self.has_completed_initial_scan = true;
                    self.expanded.clear();
                    collect_changed_dir_paths(&self.nodes, &mut self.expanded);
                } else {
                    // Preserve the user's expanded folders across rescans: re-populate
                    // previously expanded one-sided subtrees top-down, then prune paths
                    // that no longer exist as directories.
                    let mut expanded_sorted: Vec<PathBuf> = self.expanded.iter().cloned().collect();
                    expanded_sorted.sort_by_key(|p| p.components().count());
                    for rel in &expanded_sorted {
                        populate_one_side_children(
                            &mut self.nodes,
                            rel,
                            &self.left_root,
                            &self.right_root,
                            &self.options.file_filters,
                        );
                    }
                    let mut existing_dirs = HashSet::new();
                    collect_all_dir_paths(&self.nodes, &mut existing_dirs);
                    self.expanded.retain(|p| existing_dirs.contains(p));
                }
                self.rebuild_flat();
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
            }
            Err(TryRecvError::Disconnected) => {
                self.scan = None;
                self.scan_error = Some("Directory scan thread terminated unexpectedly.".into());
            }
        }
    }

    fn show_toolbar(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        file_filters: &mut [FileFilterRule],
        focus_filter: bool,
    ) -> ToolbarOutcome {
        let mut out = ToolbarOutcome::default();
        let busy = self.action_rx.is_some();
        let selected_row = self.list.selected_row.and_then(|i| self.flat_rows.get(i));
        let can_copy_left = !busy
            && selected_row
                .is_some_and(|r| !matches!(r.status, EntryStatus::LeftOnly | EntryStatus::Error(_)));
        let can_copy_right = !busy
            && selected_row
                .is_some_and(|r| !matches!(r.status, EntryStatus::RightOnly | EntryStatus::Error(_)));
        let can_delete =
            !busy && selected_row.is_some_and(|r| !matches!(r.status, EntryStatus::Error(_)));

        ui.horizontal_wrapped(|ui| {
            if let Some((label, _)) = &self.action_rx {
                ui.spinner();
                ui.label(RichText::new(*label).color(palette.muted));
            } else if let Some(handle) = &self.scan {
                if ui
                    .button("Cancel")
                    .on_hover_text("Cancel the running directory scan (Escape)")
                    .clicked()
                {
                    handle.cancel.store(true, Ordering::Relaxed);
                }
                ui.spinner();
                let count = handle.scanned.load(Ordering::Relaxed);
                ui.label(RichText::new(format!("Scanning ({count} entries)...")).color(palette.muted));
            } else if ui
                .button("Refresh")
                .on_hover_text("Rescan left and right directories (Ctrl+R / F5)")
                .clicked()
            {
                out.rescan = true;
            }
            ui.separator();
            if ui
                .add_enabled(can_copy_left, Button::new("Copy <-"))
                .on_hover_text("Copy selected entry from right to left (Alt+Left)")
                .on_disabled_hover_text("Select an entry present on the right side to copy left")
                .clicked()
            {
                out.copy_to_left = true;
            }
            if ui
                .add_enabled(can_copy_right, Button::new("Copy ->"))
                .on_hover_text("Copy selected entry from left to right (Alt+Right)")
                .on_disabled_hover_text("Select an entry present on the left side to copy right")
                .clicked()
            {
                out.copy_to_right = true;
            }
            if ui
                .add_enabled(can_delete, Button::new("Delete"))
                .on_hover_text("Delete selected entry from disk (Delete)")
                .on_disabled_hover_text("Select an entry to delete")
                .clicked()
            {
                out.delete_selected = true;
            }
            ui.separator();
            out.refilter |= ui
                .checkbox(&mut self.filter.show_modified, "Modified")
                .on_hover_text("Show files and directories that differ between left and right")
                .changed();
            out.refilter |= ui
                .checkbox(&mut self.filter.show_left_only, "Left only")
                .on_hover_text("Show entries that exist only in the left directory")
                .changed();
            out.refilter |= ui
                .checkbox(&mut self.filter.show_right_only, "Right only")
                .on_hover_text("Show entries that exist only in the right directory")
                .changed();
            out.refilter |= ui
                .checkbox(&mut self.filter.show_same, "Same")
                .on_hover_text("Show identical files and directories")
                .changed();
            ui.separator();
            out.rescan |= ui
                .checkbox(&mut self.options.quick_stat, "Fast size+mtime")
                .on_hover_text("Skip byte comparison when regular file sizes and modification times match")
                .changed();
            let active_filters = file_filters.iter().filter(|r| r.active).count();
            let filter_label = if active_filters > 0 {
                format!("Filters ({active_filters})")
            } else {
                "Filters".into()
            };
            ui.menu_button(filter_label, |ui| {
                if file_filters.is_empty() {
                    ui.label(RichText::new("No file filters configured.").color(palette.muted));
                } else {
                    for rule in file_filters.iter_mut() {
                        let label = if !rule.name.trim().is_empty() {
                            rule.name.as_str()
                        } else if !rule.pattern.trim().is_empty() {
                            rule.pattern.as_str()
                        } else {
                            "(unnamed)"
                        };
                        if ui
                            .checkbox(&mut rule.active, label)
                            .on_hover_text(&rule.pattern)
                            .changed()
                        {
                            out.filters_changed = true;
                        }
                    }
                }
            })
            .response
            .on_hover_text("Toggle filename ignore filters (configure in Settings -> File Filters)");
            if ui
                .button("Expand changed")
                .on_hover_text("Expand all folders containing differences")
                .clicked()
            {
                collect_changed_dir_paths(&self.nodes, &mut self.expanded);
                out.refilter = true;
            }
            if ui
                .button("Collapse all")
                .on_hover_text("Collapse all expanded folders")
                .clicked()
            {
                self.expanded.clear();
                out.refilter = true;
            }
            let filter_input = crate::tree_list::show_filter_text_edit(
                ui,
                self.id.with("filter_input"),
                &mut self.filter.query,
                "Filter name...",
                "Filter displayed entries by name (case-insensitive substring, Ctrl+F)",
                focus_filter,
            );
            out.filter_focused = filter_input.focused;
            if filter_input.changed {
                out.refilter = true;
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.action_rx.is_none() && self.scan.is_none() {
                    let prefix = if self.cancelled { "Cancelled: " } else { "" };
                    let err_part = if self.counts.errors > 0 {
                        format!(", {} err", self.counts.errors)
                    } else {
                        String::new()
                    };
                    let summary = format!(
                        "{prefix}{} mod, {} left, {} right, {} same{err_part} ({:.1} ms)",
                        self.counts.modified,
                        self.counts.left_only,
                        self.counts.right_only,
                        self.counts.same,
                        self.elapsed_ms
                    );
                    ui.label(RichText::new(summary).color(palette.muted));
                }
                if let Some(msg) = &self.status_message {
                    ui.separator();
                    ui.label(RichText::new(msg).color(palette.status_modified));
                }
            });
        });
        out
    }

    fn prefs(&self) -> DirDiffSettings {
        DirDiffSettings {
            quick_stat: self.options.quick_stat,
            show_same: self.filter.show_same,
            show_modified: self.filter.show_modified,
            show_left_only: self.filter.show_left_only,
            show_right_only: self.filter.show_right_only,
        }
    }

    fn row_side_presence(&self, row: &FlatDirRow) -> (bool, bool) {
        let Ok(left_path) = checked_child_path(&self.left_root, &row.rel_path) else {
            return (false, false);
        };
        match row.status {
            EntryStatus::LeftOnly => (true, false),
            EntryStatus::RightOnly => (false, true),
            EntryStatus::Modified | EntryStatus::Same | EntryStatus::TypeMismatch => (true, true),
            EntryStatus::Error(_) => {
                let left = fs::symlink_metadata(&left_path).is_ok();
                let right = checked_child_path(&self.right_root, &row.rel_path)
                    .ok()
                    .is_some_and(|p| fs::symlink_metadata(&p).is_ok());
                (left, right)
            }
        }
    }

    fn row_open_paths(&self, row: &FlatDirRow) -> (Option<PathBuf>, Option<PathBuf>) {
        let left = match row.status {
            EntryStatus::RightOnly => None,
            _ => Some(self.left_root.join(&row.rel_path)),
        };
        let right = match row.status {
            EntryStatus::LeftOnly => None,
            _ => Some(self.right_root.join(&row.rel_path)),
        };
        (left, right)
    }

    fn row_can_open_diff(&self, row: &FlatDirRow) -> bool {
        if row.is_dir
            || matches!(row.status, EntryStatus::Error(_) | EntryStatus::TypeMismatch)
        {
            return false;
        }
        let (left, right) = self.row_open_paths(row);
        left.iter()
            .chain(right.iter())
            .all(|path| is_openable_regular_file(path))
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
        open_context_menu: bool,
        clicked_row: &mut Option<usize>,
        row_action: &mut Option<DirRowAction>,
    ) -> crate::context_menu::ContextMenuOutcome {
        let row = &self.flat_rows[row_pos];
        let selected = self.list.selected_row == Some(row_pos);
        let width = ui.available_width();
        let row_key = (&row.rel_path, row.is_dir);
        let (rect, resp) =
            crate::tree_list::allocate_row_with_id(ui, vec2(width, row_h), ui.id().with(row_key));
        if selected {
            ui.painter().rect_filled(rect, 0.0, palette.selection_bg);
        } else if resp.hovered() {
            ui.painter().rect_filled(rect, 0.0, palette.active_line_tint);
        }
        let color = status_color(&row.status, palette);
        let indent = row.depth as f32 * arrow_w + 8.0;
        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(row_key)
                .max_rect(rect)
                .layout(Layout::right_to_left(Align::Center)),
        );
        row_ui.add_space(8.0);
        let status_text = match &row.status {
            EntryStatus::Error(msg) => format!("Error: {msg}"),
            other => other.label().to_owned(),
        };
        row_ui.label(
            RichText::new(status_text)
                .font(tree_font.secondary.clone())
                .color(color),
        );
        row_ui.add_space(12.0);
        row_ui.label(
            RichText::new(format_size(row.right_size))
                .font(tree_font.mono_small.clone())
                .color(palette.muted),
        );
        row_ui.label(
            RichText::new(format_size(row.left_size))
                .font(tree_font.mono_small.clone())
                .color(palette.muted),
        );
        row_ui.add_space(8.0);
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
                    *row_action = Some(DirRowAction::ToggleDir(row.rel_path.clone()));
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
            } else {
                ui.allocate_space(vec2(arrow_w, row_h));
                ui.add(
                    egui::Label::new(
                        RichText::new(&row.name)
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
                *row_action = Some(DirRowAction::ToggleDir(row.rel_path.clone()));
            } else {
                *row_action = Some(DirRowAction::OpenDiff(row_pos));
            }
        }

        // Compute disk existence and action eligibility lazily only while the context
        // menu is actually open so normal repaint frames avoid per-row stat syscalls.
        let open_at =
            open_context_menu.then(|| crate::context_menu::row_menu_anchor(ui, rect, indent + 24.0));
        crate::context_menu::show_context_menu(ui, &resp, open_at, |menu| {
            self.show_row_context_menu(menu, row_pos, row_action);
        })
    }

    fn show_row_context_menu(
        &self,
        menu: &mut crate::context_menu::ContextMenuUi<'_>,
        row_pos: usize,
        row_action: &mut Option<DirRowAction>,
    ) {
        let Some(row) = self.flat_rows.get(row_pos) else {
            return;
        };
        let busy = self.action_rx.is_some();
        let is_error = matches!(row.status, EntryStatus::Error(_));
        let (has_left, has_right) = self.row_side_presence(row);
        let has_real_entry = has_left || has_right;

        let mut menu_item = |menu: &mut crate::context_menu::ContextMenuUi<'_>,
                             enabled: bool,
                             label: &str,
                             shortcut: Option<&str>,
                             hover: Option<&str>,
                             disabled_tip: Option<&str>,
                             action: DirRowAction| {
            let mut btn = Button::new(label);
            if let Some(sc) = shortcut {
                btn = btn.shortcut_text(sc);
            }
            if menu.add_button(enabled, btn, hover, disabled_tip) {
                *row_action = Some(action);
            }
        };

        if row.is_dir {
            let label = if row.expanded { "Collapse" } else { "Expand" };
            menu_item(
                menu,
                true,
                label,
                Some("Enter"),
                None,
                None,
                DirRowAction::ToggleDir(row.rel_path.clone()),
            );
        } else {
            let can_open = self.row_can_open_diff(row);
            menu_item(
                menu,
                can_open,
                "Open Diff",
                Some("Enter"),
                None,
                Some("Only matching regular files can be opened in file diff"),
                DirRowAction::OpenDiff(row_pos),
            );
            let any_exists = checked_child_path(&self.left_root, &row.rel_path)
                .ok()
                .is_some_and(|p| p.exists())
                || checked_child_path(&self.right_root, &row.rel_path)
                    .ok()
                    .is_some_and(|p| p.exists());
            menu_item(
                menu,
                any_exists,
                "Open in External Editor",
                Some("Shift+Ctrl+O"),
                None,
                Some("Entry does not exist on disk"),
                DirRowAction::OpenExternal(row_pos),
            );
        }

        menu.separator();
        menu_item(
            menu,
            has_real_entry,
            "Copy Filename",
            None,
            None,
            None,
            DirRowAction::CopyText {
                label: "filename",
                text: row.name.clone(),
            },
        );
        menu_item(
            menu,
            has_real_entry,
            "Copy Relative Path",
            None,
            None,
            None,
            DirRowAction::CopyText {
                label: "relative path",
                text: row.rel_path.display().to_string(),
            },
        );
        menu_item(
            menu,
            has_left,
            "Copy Left Full Path",
            None,
            None,
            Some("Entry does not exist on the left side"),
            DirRowAction::CopyText {
                label: "left full path",
                text: crate::tree_list::full_path_for_copy(&self.left_root, &row.rel_path),
            },
        );
        menu_item(
            menu,
            has_right,
            "Copy Right Full Path",
            None,
            None,
            Some("Entry does not exist on the right side"),
            DirRowAction::CopyText {
                label: "right full path",
                text: crate::tree_list::full_path_for_copy(&self.right_root, &row.rel_path),
            },
        );

        menu.separator();
        let can_copy_left = !busy && !matches!(row.status, EntryStatus::LeftOnly | EntryStatus::Error(_));
        let copy_left_disabled_tip = if busy {
            "A directory copy/delete operation is already in progress"
        } else if is_error {
            "Cannot copy an error entry"
        } else {
            "Entry does not exist on the right side"
        };
        menu_item(
            menu,
            can_copy_left,
            "Copy <-",
            Some("Alt+Left"),
            Some("Copy entry from right to left (Alt+Left)"),
            Some(copy_left_disabled_tip),
            DirRowAction::CopyToLeft(row_pos),
        );

        let can_copy_right =
            !busy && !matches!(row.status, EntryStatus::RightOnly | EntryStatus::Error(_));
        let copy_right_disabled_tip = if busy {
            "A directory copy/delete operation is already in progress"
        } else if is_error {
            "Cannot copy an error entry"
        } else {
            "Entry does not exist on the left side"
        };
        menu_item(
            menu,
            can_copy_right,
            "Copy ->",
            Some("Alt+Right"),
            Some("Copy entry from left to right (Alt+Right)"),
            Some(copy_right_disabled_tip),
            DirRowAction::CopyToRight(row_pos),
        );

        let can_delete = !busy && !is_error;
        let delete_disabled_tip = if busy {
            "A directory copy/delete operation is already in progress"
        } else {
            "Cannot delete an error entry"
        };
        menu_item(
            menu,
            can_delete,
            "Delete...",
            Some("Delete"),
            Some("Delete entry from disk (Delete)"),
            Some(delete_disabled_tip),
            DirRowAction::DeleteRow(row_pos),
        );
    }

    fn apply_row_action(
        &mut self,
        ctx: &egui::Context,
        action: Option<DirRowAction>,
        external_editor: &ExternalEditorConfig,
    ) -> Option<DirOpenAction> {
        match action {
            Some(DirRowAction::ToggleDir(rel)) => {
                if !self.expanded.remove(&rel) {
                    populate_one_side_children(
                        &mut self.nodes,
                        &rel,
                        &self.left_root,
                        &self.right_root,
                        &self.options.file_filters,
                    );
                    self.expanded.insert(rel);
                }
                self.rebuild_flat();
                None
            }
            Some(DirRowAction::OpenDiff(idx)) => self
                .flat_rows
                .get(idx)
                .cloned()
                .and_then(|row| self.action_for_row(&row)),
            Some(DirRowAction::OpenExternal(idx)) => {
                self.open_row_external(idx, external_editor);
                None
            }
            Some(DirRowAction::CopyText { label, text }) => {
                ctx.copy_text(text.clone());
                self.status_message = Some(format!("Copied {label}: {text}"));
                None
            }
            Some(DirRowAction::CopyToLeft(idx)) => {
                self.request_copy_row(ctx, idx, false);
                None
            }
            Some(DirRowAction::CopyToRight(idx)) => {
                self.request_copy_row(ctx, idx, true);
                None
            }
            Some(DirRowAction::DeleteRow(idx)) => {
                self.request_delete_row(idx);
                None
            }
            None => None,
        }
    }

    /// Draws the toolbar/header separator chrome without text while custom startup
    /// fonts are loading, while continuing to poll the background directory scan.
    pub fn show_loading_chrome(&mut self, ui: &mut Ui) {
        self.poll_scan(ui.ctx());
        crate::reserve_list_loading_header(ui);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        prefs: &mut DirDiffSettings,
        file_filters: &mut [FileFilterRule],
        palette: &Palette,
        tree_font_size: f32,
        external_editor: &ExternalEditorConfig,
        shortcuts_enabled: bool,
    ) -> Option<DirOpenAction> {
        self.poll_scan(ui.ctx());
        if ui.is_enabled() && shortcuts_enabled {
            crate::context_menu::lock_focus_if_open(ui.ctx(), self.list.open_context_menu_id);
        } else {
            self.list.pending_keyboard_menu.clear();
            crate::context_menu::clear_open_context_menu(
                ui.ctx(),
                &mut self.list.open_context_menu_id,
            );
        }
        let prefs_before = self.prefs();
        let popup_open =
            ui.ctx().memory(|m| m.any_popup_open()) || self.list.is_context_menu_open();
        let focus_filter = shortcuts_enabled
            && !self.has_modal_open()
            && !popup_open
            && crate::find_shortcut_pressed(ui);
        let toolbar = self.show_toolbar(ui, palette, file_filters, focus_filter);
        prefs.merge_diff(prefs_before, self.prefs());
        if let Some(err) = &self.scan_error {
            ui.colored_label(palette.status_error, err);
        }

        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("L: {}", self.left_root.display())).small().color(palette.muted));
            ui.separator();
            ui.label(RichText::new(format!("R: {}", self.right_root.display())).small().color(palette.muted));
        });
        ui.separator();

        if toolbar.filters_changed {
            self.options.file_filters = Arc::new(CompiledFileFilters::compile(file_filters));
            self.restart_scan(ui.ctx());
        } else if toolbar.rescan
            || (shortcuts_enabled
                && !self.has_modal_open()
                && !popup_open
                && crate::refresh_shortcut_pressed(ui))
        {
            self.restart_scan(ui.ctx());
        } else if toolbar.refilter {
            self.rebuild_flat();
        }
        if toolbar.copy_to_left {
            self.request_copy(ui.ctx(), false);
        } else if toolbar.copy_to_right {
            self.request_copy(ui.ctx(), true);
        } else if toolbar.delete_selected {
            self.request_delete();
        }

        let tree_font = tree_font_metrics(ui, tree_font_size);
        let arrow_w = tree_arrow_width(ui, &tree_font.primary);
        let row_h = tree_font.row_height;
        let item_spacing_y = ui.spacing().item_spacing.y;
        let row_stride = row_h + item_spacing_y;
        let rescaled_scroll_y =
            self.list
                .rescale_scroll(row_stride, item_spacing_y, self.flat_rows.len());

        let keys_active = ui.is_enabled()
            && shortcuts_enabled
            && !toolbar.filter_focused
            && !self.has_modal_open()
            && !popup_open;
        let nav_scroll_y = {
            let rows = &self.flat_rows;
            self.list.handle_keyboard_nav(
                ui,
                !keys_active,
                rows.len(),
                row_stride,
                |i| (rows[i].rel_path.clone(), rows[i].is_dir),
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

        let mut row_action: Option<DirRowAction> = None;
        let no_mods = ui.input(|i| !i.modifiers.command && !i.modifiers.alt);
        if keys_active && no_mods {
            if let Some(row) = self.list.selected_row.and_then(|i| self.flat_rows.get(i)) {
                if row.is_dir
                    && ((ui.input(|i| i.key_pressed(Key::ArrowRight)) && !row.expanded)
                        || (ui.input(|i| i.key_pressed(Key::ArrowLeft)) && row.expanded))
                {
                    row_action = Some(DirRowAction::ToggleDir(row.rel_path.clone()));
                }
            }
        }

        let mut clicked_row: Option<usize> = None;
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
        pending_kb_menu.finish_frame(ui.ctx());
        self.list.pending_keyboard_menu = pending_kb_menu;
        menu_tracker.finish(ui.ctx(), &mut self.list.open_context_menu_id);
        self.list.sync_viewport(
            scroll_out.state.offset.y,
            scroll_out.inner_rect.height(),
            row_stride,
        );

        if let Some(pos) = clicked_row {
            self.set_selected_row(Some(pos));
        }

        if row_action.is_none() && keys_active && no_mods && ui.input(|i| i.key_pressed(Key::Enter))
        {
            if let Some(idx) = self.list.selected_row {
                if let Some(row) = self.flat_rows.get(idx) {
                    if row.is_dir {
                        row_action = Some(DirRowAction::ToggleDir(row.rel_path.clone()));
                    } else {
                        row_action = Some(DirRowAction::OpenDiff(idx));
                    }
                }
            }
        }

        self.apply_row_action(ui.ctx(), row_action, external_editor)
    }

    fn action_for_row(&mut self, row: &FlatDirRow) -> Option<DirOpenAction> {
        if row.is_dir {
            return None;
        }
        if let EntryStatus::Error(err) = &row.status {
            self.status_message = Some(format!("Cannot open '{}': {err}", row.name));
            return None;
        }
        if row.status == EntryStatus::TypeMismatch {
            self.status_message = Some(format!(
                "Cannot open '{}': left and right entry types do not match.",
                row.name
            ));
            return None;
        }
        let (left, right) = self.row_open_paths(row);
        for path in left.iter().chain(right.iter()) {
            if !is_openable_regular_file(path) {
                self.status_message = Some(format!(
                    "Cannot open '{}': only regular files can be opened in file diff.",
                    row.name
                ));
                return None;
            }
        }
        Some(DirOpenAction {
            left,
            right,
            rel_path: row.rel_path.clone(),
        })
    }
}

impl Drop for DirDiffTab {
    fn drop(&mut self) {
        if let Some(handle) = &self.scan {
            handle.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Returns `true` when `path` resolves to an existing regular file (following
/// symlinks to regular files while rejecting FIFOs, sockets, device nodes,
/// directories, directory symlinks, and dangling links).
fn is_openable_regular_file(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn status_color(status: &EntryStatus, palette: &Palette) -> Color32 {
    match status {
        EntryStatus::Same => palette.status_same,
        EntryStatus::Modified | EntryStatus::TypeMismatch => palette.status_modified,
        EntryStatus::LeftOnly => palette.status_deleted,
        EntryStatus::RightOnly => palette.status_added,
        EntryStatus::Error(_) => palette.status_error,
    }
}

fn format_size(size: Option<u64>) -> String {
    let Some(bytes) = size else {
        return format!("{:>9}", "-");
    };
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut val = bytes as f64;
    let mut unit = 0usize;
    while val >= 1024.0 && unit + 1 < UNITS.len() {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes:>7} B")
    } else {
        format!("{val:>5.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for_scan(ctx: &egui::Context, tab: &mut DirDiffTab) {
        for _ in 0..80 {
            tab.poll_scan(ctx);
            if tab.action_rx.is_none() && tab.scan.is_none() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("dir scan did not finish in time");
    }

    #[test]
    fn dir_view_copy_delete_modals_step_change_and_swap_roots() {
        let ctx = egui::Context::default();
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();

        fs::write(left.path().join("a_same.txt"), "same").unwrap();
        fs::write(right.path().join("a_same.txt"), "same").unwrap();
        fs::write(left.path().join("b_left_only.txt"), "only_l").unwrap();
        fs::write(left.path().join("c_mod.txt"), "left_v").unwrap();
        fs::write(right.path().join("c_mod.txt"), "right_v").unwrap();
        fs::write(left.path().join("d_type"), "file_content").unwrap();
        fs::create_dir(right.path().join("d_type")).unwrap();

        let prefs = DirDiffSettings {
            show_same: true,
            ..DirDiffSettings::default()
        };
        let mut tab = DirDiffTab::new(
            &ctx,
            1,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &[],
        );
        wait_for_scan(&ctx, &mut tab);

        // step_change skips EntryStatus::Same and wraps around changed rows.
        tab.step_change(1, 20.0);
        let first = tab.list.selected_row.unwrap();
        assert!(!matches!(tab.flat_rows[first].status, EntryStatus::Same));
        tab.step_change(-1, 20.0);
        let last = tab.list.selected_row.unwrap();
        assert!(!matches!(tab.flat_rows[last].status, EntryStatus::Same));
        assert!(last > first);

        // Copying a LeftOnly file to right executes immediately without a modal.
        let left_only_idx = tab
            .flat_rows
            .iter()
            .position(|r| r.name == "b_left_only.txt")
            .unwrap();
        tab.list.selected_row = Some(left_only_idx);
        tab.request_copy(&ctx, true);
        assert!(!tab.has_modal_open());
        wait_for_scan(&ctx, &mut tab);
        assert_eq!(
            fs::read_to_string(right.path().join("b_left_only.txt")).unwrap(),
            "only_l"
        );

        // Copying a file over an existing directory opens CopyOverwrite with dst_is_dir = true.
        let type_idx = tab
            .flat_rows
            .iter()
            .position(|r| r.name == "d_type")
            .unwrap();
        tab.list.selected_row = Some(type_idx);
        tab.request_copy(&ctx, true);
        assert!(tab.has_modal_open());
        match &tab.pending_confirm {
            Some(DirConfirmAction::CopyOverwrite {
                src_is_dir,
                dst_is_dir,
                ..
            }) => {
                assert!(!*src_is_dir);
                assert!(*dst_is_dir);
            }
            _ => panic!("expected CopyOverwrite confirmation"),
        }

        // Escape dismisses the modal cleanly.
        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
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
        let _ = ctx.run(esc, |ctx| {
            tab.show_modal(ctx, &palette);
        });
        assert!(!tab.has_modal_open());

        // Delete on a Modified row offers both Left and Right paths.
        let mod_idx = tab
            .flat_rows
            .iter()
            .position(|r| r.name == "c_mod.txt")
            .unwrap();
        tab.list.selected_row = Some(mod_idx);
        tab.request_delete();
        match &tab.pending_confirm {
            Some(DirConfirmAction::Delete { left, right, .. }) => {
                assert!(left.is_some());
                assert!(right.is_some());
            }
            _ => panic!("expected Delete confirmation"),
        }

        // swap_roots clears stale rows and pending confirmation before rescanning.
        let orig_left = tab.left_root.clone();
        let orig_right = tab.right_root.clone();
        tab.swap_roots(&ctx);
        assert_eq!(tab.left_root, orig_right);
        assert_eq!(tab.right_root, orig_left);
        assert!(tab.flat_rows.is_empty());
        assert!(!tab.has_modal_open());
        wait_for_scan(&ctx, &mut tab);
        assert!(!tab.flat_rows.is_empty());
    }

    #[test]
    fn selection_tracks_rel_path_and_expanded_dirs_survive_rescans() {
        let ctx = egui::Context::default();
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();

        fs::create_dir_all(left.path().join("a_dir")).unwrap();
        fs::create_dir_all(right.path().join("a_dir")).unwrap();
        fs::write(left.path().join("a_dir/same_inside.txt"), "same").unwrap();
        fs::write(right.path().join("a_dir/same_inside.txt"), "same").unwrap();
        fs::create_dir_all(left.path().join("only_left_dir")).unwrap();
        fs::write(left.path().join("only_left_dir/item.txt"), "x").unwrap();
        fs::write(left.path().join("z_target.txt"), "l").unwrap();
        fs::write(right.path().join("z_target.txt"), "r").unwrap();

        let prefs = DirDiffSettings {
            show_same: true,
            ..DirDiffSettings::default()
        };
        let mut tab = DirDiffTab::new(
            &ctx,
            2,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &[],
        );
        wait_for_scan(&ctx, &mut tab);

        // Select z_target.txt by identity.
        let z_idx = tab
            .flat_rows
            .iter()
            .position(|r| r.rel_path == std::path::Path::new("z_target.txt"))
            .unwrap();
        tab.set_selected_row(Some(z_idx));

        // Expand a_dir (a Same folder above z_target.txt) and one-sided only_left_dir.
        tab.expanded.insert(PathBuf::from("a_dir"));
        populate_one_side_children(
            &mut tab.nodes,
            std::path::Path::new("only_left_dir"),
            &tab.left_root,
            &tab.right_root,
            &tab.options.file_filters,
        );
        tab.expanded.insert(PathBuf::from("only_left_dir"));
        tab.rebuild_flat();

        // Selection must follow z_target.txt to its new row index instead of staying at the old index.
        let new_z_idx = tab.list.selected_row.unwrap();
        assert!(new_z_idx > z_idx);
        assert_eq!(tab.flat_rows[new_z_idx].rel_path, std::path::Path::new("z_target.txt"));

        // Rescanning must keep both user-expanded folders (including re-populating lazy one-sided dir)
        // and keep z_target.txt selected.
        tab.restart_scan(&ctx);
        wait_for_scan(&ctx, &mut tab);
        assert!(tab.expanded.contains(&PathBuf::from("a_dir")));
        assert!(tab.expanded.contains(&PathBuf::from("only_left_dir")));
        assert!(tab
            .flat_rows
            .iter()
            .any(|r| r.rel_path == std::path::Path::new("only_left_dir/item.txt")));
        let after_rescan = tab.list.selected_row.unwrap();
        assert_eq!(
            tab.flat_rows[after_rescan].rel_path,
            std::path::Path::new("z_target.txt")
        );

        // Filtering out Modified hides z_target.txt -> selected_row clears to None instead of drifting.
        tab.filter.show_modified = false;
        tab.rebuild_flat();
        assert_eq!(tab.list.selected_row, None);
    }

    #[test]
    fn poll_scan_preserves_previous_tree_and_expanded_state_on_cancel() {
        let ctx = egui::Context::default();
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::create_dir_all(left.path().join("sub")).unwrap();
        fs::create_dir_all(right.path().join("sub")).unwrap();
        fs::write(left.path().join("sub/file.txt"), "left").unwrap();
        fs::write(right.path().join("sub/file.txt"), "right").unwrap();

        let mut tab = DirDiffTab::new(
            &ctx,
            10,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);
        assert!(tab.has_completed_initial_scan);
        assert!(tab.expanded.contains(&PathBuf::from("sub")));
        let prev_row_count = tab.flat_rows.len();
        assert!(prev_row_count >= 2);

        // Simulate a cancelled rescan completing.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(crate::dir_diff::DirScanResult {
            nodes: Vec::new(),
            counts: crate::dir_diff::DirCounts::default(),
            elapsed_ms: 1.0,
            cancelled: true,
        })
        .unwrap();
        tab.scan = Some(crate::dir_diff::DirScanHandle {
            rx,
            scanned: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        });
        tab.poll_scan(&ctx);

        assert!(tab.cancelled);
        assert_eq!(tab.flat_rows.len(), prev_row_count);
        assert!(tab.expanded.contains(&PathBuf::from("sub")));
    }

    #[test]
    fn action_for_row_rejects_errors_type_mismatches_and_special_files() {
        let ctx = egui::Context::default();
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("ok.txt"), "a").unwrap();
        fs::write(right.path().join("ok.txt"), "b").unwrap();

        let mut tab = DirDiffTab::new(
            &ctx,
            11,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);

        // Regular files on both sides open normally.
        let ok_row = FlatDirRow {
            rel_path: PathBuf::from("ok.txt"),
            name: "ok.txt".into(),
            depth: 0,
            is_dir: false,
            expanded: false,
            status: EntryStatus::Modified,
            left_size: Some(1),
            right_size: Some(1),
        };
        let ok_action = tab
            .action_for_row(&ok_row)
            .expect("regular file row should open");
        assert_eq!(ok_action.left, Some(left.path().join("ok.txt")));
        assert_eq!(ok_action.right, Some(right.path().join("ok.txt")));

        let err_row = FlatDirRow {
            rel_path: PathBuf::from("<left read error #1>"),
            name: "<left read error #1>".into(),
            depth: 0,
            is_dir: false,
            expanded: false,
            status: EntryStatus::Error("permission denied".into()),
            left_size: None,
            right_size: None,
        };
        assert!(tab.action_for_row(&err_row).is_none());
        assert!(tab.status_message.as_deref().is_some_and(|m| m.contains("Cannot open")));

        // TypeMismatch rows (e.g. file vs directory) must be rejected.
        fs::write(left.path().join("mismatch"), "file").unwrap();
        fs::create_dir_all(right.path().join("mismatch")).unwrap();
        let mismatch_row = FlatDirRow {
            rel_path: PathBuf::from("mismatch"),
            name: "mismatch".into(),
            depth: 0,
            is_dir: false,
            expanded: false,
            status: EntryStatus::TypeMismatch,
            left_size: Some(4),
            right_size: None,
        };
        tab.status_message = None;
        assert!(tab.action_for_row(&mismatch_row).is_none());
        assert!(tab
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("do not match")));

        #[cfg(unix)]
        {
            let fifo_l = left.path().join("pipe");
            let st = std::process::Command::new("mkfifo").arg(&fifo_l).status().unwrap();
            assert!(st.success());
            let fifo_row = FlatDirRow {
                rel_path: PathBuf::from("pipe"),
                name: "pipe".into(),
                depth: 0,
                is_dir: false,
                expanded: false,
                status: EntryStatus::LeftOnly,
                left_size: None,
                right_size: None,
            };
            assert!(tab.action_for_row(&fifo_row).is_none());

            // Symlink to a directory must also be rejected.
            let target_dir = left.path().join("real_dir");
            fs::create_dir_all(&target_dir).unwrap();
            std::os::unix::fs::symlink(&target_dir, left.path().join("dir_link")).unwrap();
            let link_row = FlatDirRow {
                rel_path: PathBuf::from("dir_link"),
                name: "dir_link".into(),
                depth: 0,
                is_dir: false,
                expanded: false,
                status: EntryStatus::LeftOnly,
                left_size: None,
                right_size: None,
            };
            assert!(tab.action_for_row(&link_row).is_none());
        }
    }

    #[test]
    fn in_flight_action_blocks_mutations_and_defers_rescan_until_finished() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("only_left.txt"), "hello").unwrap();

        let ctx = egui::Context::default();
        let mut tab = DirDiffTab::new(
            &ctx,
            77,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);
        tab.list.selected_row = Some(0);

        let tx = tab.start_test_in_flight_action();
        assert!(tab.is_mutating());

        // Copy and delete requests are ignored while an action is already running.
        tab.request_copy(&ctx, true);
        tab.request_delete();
        assert!(tab.pending_confirm.is_none());
        assert!(!right.path().join("only_left.txt").exists());

        // Rescan requests are deferred until the running action finishes.
        tab.restart_scan(&ctx);
        assert!(tab.pending_rescan);
        assert!(tab.scan.is_none());

        // Completing the action consumes `pending_rescan` and triggers the scan.
        tx.send(DirActionOutcome {
            status_message: "Done".into(),
            rescan: false,
        })
        .unwrap();
        tab.poll_action(&ctx);
        assert!(!tab.is_mutating());
        assert!(!tab.pending_rescan);
        assert!(tab.scan.is_some());
    }

    #[test]
    fn ctrl_f_focuses_and_selects_filter_input_unless_disabled() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("alpha.txt"), "a").unwrap();
        fs::write(left.path().join("beta.txt"), "b").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut tab = DirDiffTab::new(
            &ctx,
            88,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);
        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut prefs = DirDiffSettings::default();
        let mut file_filters = Vec::new();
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
                tab.show(ui, &mut prefs, &mut file_filters, &palette, 13.0, &ext, false);
            });
        });
        assert!(!ctx.memory(|m| m.has_focus(filter_id)));

        // Focuses the filter box when shortcuts are enabled.
        let _ = ctx.run(ctrl_f_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &mut file_filters, &palette, 13.0, &ext, true);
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
                tab.show(ui, &mut prefs, &mut file_filters, &palette, 13.0, &ext, true);
            });
        });
        assert_eq!(tab.filter.query, "alpha");
        assert_eq!(tab.flat_rows.len(), 1);
        assert_eq!(tab.flat_rows[0].name, "alpha.txt");

        // Pressing Ctrl+F again selects existing text so typing replaces it.
        let _ = ctx.run(ctrl_f_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &mut file_filters, &palette, 13.0, &ext, true);
            });
        });
        let _ = ctx.run(type_text("beta"), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &mut file_filters, &palette, 13.0, &ext, true);
            });
        });
        assert_eq!(tab.filter.query, "beta");
        assert_eq!(tab.flat_rows.len(), 1);
        assert_eq!(tab.flat_rows[0].name, "beta.txt");
    }

    fn pump_dir_tab(
        ctx: &egui::Context,
        tab: &mut DirDiffTab,
        prefs: &mut DirDiffSettings,
        file_filters: &mut [FileFilterRule],
        enabled: bool,
        input: egui::RawInput,
    ) -> (egui::FullOutput, Option<DirOpenAction>) {
        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let mut opened = None;
        let full = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                    opened = tab.show(ui, prefs, file_filters, &palette, 13.0, &ext, enabled);
                });
            });
        });
        (full, opened)
    }

    fn click_dir_tab(
        ctx: &egui::Context,
        tab: &mut DirDiffTab,
        prefs: &mut DirDiffSettings,
        file_filters: &mut [FileFilterRule],
        pos: egui::Pos2,
        button: egui::PointerButton,
    ) -> (egui::FullOutput, Option<DirOpenAction>) {
        use crate::tree_list::test_support::pointer_button_input;
        let _ = pump_dir_tab(
            ctx,
            tab,
            prefs,
            file_filters,
            true,
            pointer_button_input(pos, button, true),
        );
        pump_dir_tab(
            ctx,
            tab,
            prefs,
            file_filters,
            true,
            pointer_button_input(pos, button, false),
        )
    }

    #[test]
    fn tree_rows_disable_text_selection_and_context_menu_copies_file_and_dir_paths() {
        use std::path::Path;
        use crate::tree_list::test_support::{
            copied_texts, drag_across_rect_and_copy, find_text_center, find_text_rect,
        };

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::create_dir_all(left.path().join("sub")).unwrap();
        fs::create_dir_all(right.path().join("sub")).unwrap();
        fs::write(left.path().join("sub").join("mod.txt"), "left").unwrap();
        fs::write(right.path().join("sub").join("mod.txt"), "right").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut tab = DirDiffTab::new(
            &ctx,
            89,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);
        // Flat rows: [0: sub/, 1: sub/mod.txt]
        assert_eq!(tab.flat_rows.len(), 2);

        let mut prefs = DirDiffSettings::default();
        let mut file_filters = Vec::new();

        let (initial, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let mod_rect = find_text_rect(&initial.shapes, &|t| t == "mod.txt")
            .expect("mod.txt label should be rendered");

        // Mouse-dragging across filename text must NOT select label text.
        let dragged = drag_across_rect_and_copy(mod_rect, |input| {
            pump_dir_tab(&ctx, &mut tab, &mut prefs, &mut file_filters, true, input).0
        });
        assert!(
            dragged.is_empty(),
            "mouse drag over dir tree label must not select text"
        );

        // Two-sided modified file row: all four copy actions work via right-click on filename text.
        let rel_mod = Path::new("sub").join("mod.txt");
        let expected_rel = rel_mod.display().to_string();
        let expected_left_full = crate::tree_list::full_path_for_copy(left.path(), &rel_mod);
        let expected_right_full = crate::tree_list::full_path_for_copy(right.path(), &rel_mod);
        for (menu_item, expected_copy, expected_status) in [
            ("Copy Filename", "mod.txt", "Copied filename: mod.txt"),
            (
                "Copy Relative Path",
                expected_rel.as_str(),
                &format!("Copied relative path: {expected_rel}"),
            ),
            (
                "Copy Left Full Path",
                expected_left_full.as_str(),
                &format!("Copied left full path: {expected_left_full}"),
            ),
            (
                "Copy Right Full Path",
                expected_right_full.as_str(),
                &format!("Copied right full path: {expected_right_full}"),
            ),
        ] {
            let (frame, _) = pump_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut file_filters,
                true,
                egui::RawInput::default(),
            );
            let mod_pos = find_text_center(&frame.shapes, &|t| t == "mod.txt")
                .expect("mod.txt row should be rendered");
            let _ = click_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut file_filters,
                mod_pos,
                egui::PointerButton::Secondary,
            );
            assert_eq!(tab.list.selected_row, Some(1));
            assert!(tab.list.is_context_menu_open());

            let (menu_out, _) = pump_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut file_filters,
                true,
                egui::RawInput::default(),
            );
            let item_pos = find_text_center(&menu_out.shapes, &|t| t == menu_item)
                .unwrap_or_else(|| panic!("context menu item '{menu_item}' should be rendered"));
            let (out, _) = click_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut file_filters,
                item_pos,
                egui::PointerButton::Primary,
            );
            assert_eq!(copied_texts(&out), vec![expected_copy.to_owned()]);
            assert_eq!(tab.status_message.as_deref(), Some(expected_status));
            assert!(!tab.list.is_context_menu_open());
        }

        // Directory row context menu copies name without trailing slash, omits Open Diff,
        // and toggles Collapse.
        let expected_dir_left = crate::tree_list::full_path_for_copy(left.path(), Path::new("sub"));
        let expected_dir_right =
            crate::tree_list::full_path_for_copy(right.path(), Path::new("sub"));
        for (menu_item, expected_copy) in [
            ("Copy Filename", "sub"),
            ("Copy Relative Path", "sub"),
            ("Copy Left Full Path", expected_dir_left.as_str()),
            ("Copy Right Full Path", expected_dir_right.as_str()),
        ] {
            let (frame, _) = pump_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut file_filters,
                true,
                egui::RawInput::default(),
            );
            let dir_pos = find_text_center(&frame.shapes, &|t| t == "sub/")
                .expect("sub/ directory row should be rendered");
            let _ = click_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut file_filters,
                dir_pos,
                egui::PointerButton::Secondary,
            );
            let (menu_out, _) = pump_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut file_filters,
                true,
                egui::RawInput::default(),
            );
            assert!(
                find_text_center(&menu_out.shapes, &|t| t == "Open Diff").is_none(),
                "directory row menu must not show Open Diff"
            );
            let item_pos = find_text_center(&menu_out.shapes, &|t| t == menu_item)
                .unwrap_or_else(|| panic!("dir menu item '{menu_item}' should be rendered"));
            let (out, _) = click_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut file_filters,
                item_pos,
                egui::PointerButton::Primary,
            );
            assert_eq!(copied_texts(&out), vec![expected_copy.to_owned()]);
        }

        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let dir_pos = find_text_center(&frame.shapes, &|t| t == "sub/").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            dir_pos,
            egui::PointerButton::Secondary,
        );
        let (menu_out, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let collapse_pos = find_text_center(&menu_out.shapes, &|t| t == "Collapse")
            .expect("expanded directory row menu should show Collapse");
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            collapse_pos,
            egui::PointerButton::Primary,
        );
        assert_eq!(tab.flat_rows.len(), 1);
    }

    #[test]
    fn context_menu_handles_one_sided_type_mismatch_error_and_file_actions() {
        use std::path::Path;
        use crate::tree_list::test_support::{copied_texts, find_text_center};

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("both.txt"), "l").unwrap();
        fs::write(right.path().join("both.txt"), "r").unwrap();
        fs::write(left.path().join("left_only.txt"), "only_l").unwrap();
        fs::write(right.path().join("right_only.txt"), "only_r").unwrap();
        fs::write(left.path().join("mismatch"), "file").unwrap();
        fs::create_dir(right.path().join("mismatch")).unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut tab = DirDiffTab::new(
            &ctx,
            90,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);
        let mut prefs = DirDiffSettings::default();
        let mut file_filters = Vec::new();

        // Open Diff on regular modified file returns DirOpenAction.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let both_pos = find_text_center(&frame.shapes, &|t| t == "both.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            both_pos,
            egui::PointerButton::Secondary,
        );
        let (menu_out, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let open_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Diff").unwrap();
        let (_, opened) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_pos,
            egui::PointerButton::Primary,
        );
        assert_eq!(opened.unwrap().rel_path, PathBuf::from("both.txt"));

        // LeftOnly row: Copy Right Full Path is disabled; Copy Left Full Path and Copy -> work.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let left_only_pos = find_text_center(&frame.shapes, &|t| t == "left_only.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            left_only_pos,
            egui::PointerButton::Secondary,
        );
        let (menu_out, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let copy_right_pos =
            find_text_center(&menu_out.shapes, &|t| t == "Copy Right Full Path").unwrap();
        let (disabled_out, _) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            copy_right_pos,
            egui::PointerButton::Primary,
        );
        assert!(copied_texts(&disabled_out).is_empty());
        assert!(tab.list.is_context_menu_open());

        let copy_to_right_pos = find_text_center(&menu_out.shapes, &|t| t == "Copy ->").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            copy_to_right_pos,
            egui::PointerButton::Primary,
        );
        wait_for_scan(&ctx, &mut tab);
        assert_eq!(
            fs::read_to_string(right.path().join("left_only.txt")).unwrap(),
            "only_l"
        );

        // RightOnly row: Copy Left Full Path is disabled; Copy Right Full Path and Delete... work.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let right_only_pos = find_text_center(&frame.shapes, &|t| t == "right_only.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            right_only_pos,
            egui::PointerButton::Secondary,
        );
        let (menu_out, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let copy_left_pos =
            find_text_center(&menu_out.shapes, &|t| t == "Copy Left Full Path").unwrap();
        let (disabled_out, _) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            copy_left_pos,
            egui::PointerButton::Primary,
        );
        assert!(copied_texts(&disabled_out).is_empty());
        let copy_right_pos =
            find_text_center(&menu_out.shapes, &|t| t == "Copy Right Full Path").unwrap();
        let (right_out, _) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            copy_right_pos,
            egui::PointerButton::Primary,
        );
        assert_eq!(
            copied_texts(&right_out),
            vec![crate::tree_list::full_path_for_copy(
                right.path(),
                Path::new("right_only.txt")
            )]
        );

        // TypeMismatch row: Open Diff is disabled while Copy Left/Right Full Path stay enabled.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let mismatch_pos = find_text_center(&frame.shapes, &|t| t == "mismatch").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            mismatch_pos,
            egui::PointerButton::Secondary,
        );
        let (menu_out, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let open_pos = find_text_center(&menu_out.shapes, &|t| t == "Open Diff").unwrap();
        let (_, opened) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_pos,
            egui::PointerButton::Primary,
        );
        assert!(opened.is_none());
        assert!(tab.list.is_context_menu_open());

        let del_pos = find_text_center(&menu_out.shapes, &|t| t == "Delete...").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            del_pos,
            egui::PointerButton::Primary,
        );
        assert!(tab.has_modal_open());
        tab.pending_confirm = None;

        // Synthetic error row disables Copy Filename; real error row enables existing-side Copy Full Path.
        tab.flat_rows = vec![
            FlatDirRow {
                rel_path: PathBuf::from("<left read error #1>"),
                name: "<left read error #1>".into(),
                depth: 0,
                is_dir: false,
                expanded: false,
                status: EntryStatus::Error("permission denied".into()),
                left_size: None,
                right_size: None,
            },
            FlatDirRow {
                rel_path: PathBuf::from("both.txt"),
                name: "both.txt".into(),
                depth: 0,
                is_dir: false,
                expanded: false,
                status: EntryStatus::Error("io error".into()),
                left_size: None,
                right_size: None,
            },
        ];
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let synth_pos = find_text_center(&frame.shapes, &|t| t == "<left read error #1>").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            synth_pos,
            egui::PointerButton::Secondary,
        );
        let (menu_out, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let copy_name_pos = find_text_center(&menu_out.shapes, &|t| t == "Copy Filename").unwrap();
        let (out, _) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            copy_name_pos,
            egui::PointerButton::Primary,
        );
        assert!(
            copied_texts(&out).is_empty(),
            "synthetic error row must disable Copy Filename"
        );

        let real_err_pos = find_text_center(&frame.shapes, &|t| t == "both.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            real_err_pos,
            egui::PointerButton::Secondary,
        );
        let (menu_out, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let copy_left_pos =
            find_text_center(&menu_out.shapes, &|t| t == "Copy Left Full Path").unwrap();
        let (out, _) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            copy_left_pos,
            egui::PointerButton::Primary,
        );
        assert_eq!(
            copied_texts(&out),
            vec![crate::tree_list::full_path_for_copy(
                left.path(),
                Path::new("both.txt")
            )]
        );
    }

    #[test]
    fn context_menu_gates_shortcuts_closes_on_disable_and_stays_bound_across_row_shifts() {
        use crate::tree_list::test_support::{copied_texts, find_text_center, key_input};

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("target.txt"), "l").unwrap();
        fs::write(right.path().join("target.txt"), "r").unwrap();
        fs::write(left.path().join("z_other.txt"), "only_l").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut tab = DirDiffTab::new(
            &ctx,
            91,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);
        let mut prefs = DirDiffSettings::default();
        let mut file_filters = Vec::new();

        // Shortcuts (Ctrl+R, F5, Ctrl+F, ArrowDown, Delete) are gated while context menu is open,
        // and Escape dismisses only the menu without clearing status_message.
        tab.status_message = Some("keep status".into());
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let target_pos = find_text_center(&frame.shapes, &|t| t == "target.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            target_pos,
            egui::PointerButton::Secondary,
        );
        assert!(tab.list.is_context_menu_open());
        assert_eq!(tab.list.selected_row, Some(0));

        for input in [
            key_input(Key::R, Modifiers::COMMAND),
            key_input(Key::F5, Modifiers::NONE),
            key_input(Key::F, Modifiers::COMMAND),
            key_input(Key::ArrowDown, Modifiers::NONE),
            key_input(Key::Delete, Modifiers::NONE),
        ] {
            let _ = pump_dir_tab(&ctx, &mut tab, &mut prefs, &mut file_filters, true, input);
        }
        assert!(tab.scan.is_none());
        assert!(!tab.has_modal_open());
        assert!(!ctx.memory(|m| m.has_focus(tab.id.with("filter_input"))));
        assert_eq!(tab.list.selected_row, Some(0));

        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::Escape, Modifiers::NONE),
        );
        assert!(!tab.list.is_context_menu_open());
        assert_eq!(tab.status_message.as_deref(), Some("keep status"));

        // Disabling UI (e.g., modal opening) closes the menu and does not reopen it later.
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            target_pos,
            egui::PointerButton::Secondary,
        );
        assert!(tab.list.is_context_menu_open());
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            false,
            egui::RawInput::default(),
        );
        assert!(!tab.list.is_context_menu_open());
        let (re_enabled, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        assert!(!tab.list.is_context_menu_open());

        // Inserting a row above while target.txt's menu is open keeps it bound to target.txt.
        let target_pos = find_text_center(&re_enabled.shapes, &|t| t == "target.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            target_pos,
            egui::PointerButton::Secondary,
        );
        assert!(tab.list.is_context_menu_open());
        tab.flat_rows.insert(
            0,
            FlatDirRow {
                rel_path: PathBuf::from("aaa_inserted.txt"),
                name: "aaa_inserted.txt".into(),
                depth: 0,
                is_dir: false,
                expanded: false,
                status: EntryStatus::LeftOnly,
                left_size: Some(1),
                right_size: None,
            },
        );
        let (shifted_menu, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let copy_name_pos = find_text_center(&shifted_menu.shapes, &|t| t == "Copy Filename")
            .expect("menu should stay open on target.txt after row insertion");
        let (out, _) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            copy_name_pos,
            egui::PointerButton::Primary,
        );
        assert_eq!(copied_texts(&out), vec!["target.txt".to_owned()]);

        // Filtering out the owning row closes egui's menu so clearing the filter does not reopen it.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let target_pos = find_text_center(&frame.shapes, &|t| t == "target.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            target_pos,
            egui::PointerButton::Secondary,
        );
        assert!(tab.list.is_context_menu_open());
        tab.filter.query = "z_other".into();
        tab.rebuild_flat();
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        assert!(!tab.list.is_context_menu_open());

        tab.filter.query.clear();
        tab.rebuild_flat();
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        assert!(
            !tab.list.is_context_menu_open(),
            "restoring a filtered row must not reopen its dismissed context menu"
        );

        // F10 with no selection is a no-op.
        tab.list.clear_selection();
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::F10, Modifiers::NONE),
        );
        assert!(!tab.list.is_context_menu_open());

        // F10 on LeftOnly row z_other.txt: enabled items are
        // [0: Open Diff, 1: Open in External Editor, 2: Copy Filename, 3: Copy Relative Path,
        //  4: Copy Left Full Path, 5: Copy ->, 6: Delete...] (Copy Right Full Path & Copy <- disabled).
        let z_idx = tab
            .flat_rows
            .iter()
            .position(|r| r.name == "z_other.txt")
            .unwrap();
        tab.set_selected_row(Some(z_idx));
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::F10, Modifiers::NONE),
        );
        assert!(tab.list.is_context_menu_open());
        for _ in 0..4 {
            let _ = pump_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut file_filters,
                true,
                key_input(Key::ArrowDown, Modifiers::NONE),
            );
        }
        let (enter_out, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::Enter, Modifiers::NONE),
        );
        assert_eq!(
            copied_texts(&enter_out),
            vec![crate::tree_list::full_path_for_copy(
                left.path(),
                std::path::Path::new("z_other.txt")
            )]
        );
        assert!(!tab.list.is_context_menu_open());

        // F10 toggles menu closed when already open.
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::F10, Modifiers::NONE),
        );
        assert!(tab.list.is_context_menu_open());
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::F10, Modifiers::NONE),
        );
        assert!(!tab.list.is_context_menu_open());

        // Closing the context menu surrenders row focus so ArrowDown -> Enter opens the newly
        // selected row rather than synthetically re-clicking the old row.
        tab.set_selected_row(Some(0));
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::F10, Modifiers::NONE),
        );
        assert!(tab.list.is_context_menu_open());
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::F10, Modifiers::NONE),
        );
        assert!(!tab.list.is_context_menu_open());
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::ArrowDown, Modifiers::NONE),
        );
        assert_eq!(tab.list.selected_row, Some(1));
        let (_, opened) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::Enter, Modifiers::NONE),
        );
        let opened = opened.expect("Enter after ArrowDown should open the newly selected row");
        assert_eq!(opened.rel_path, PathBuf::from("z_other.txt"));
    }
}
