use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::thread;

use eframe::egui::{
    self, vec2, Align, Button, Color32, Id, Key, Layout, Modifiers, RichText, ScrollArea, Ui,
    Window,
};

use crate::dir_diff::{
    apply_one_side_children, checked_child_path, collect_changed_dir_paths,
    collect_dir_and_lazy_paths, collect_dir_delta_tasks, copy_entry_checked_with_source,
    delete_entry, flatten_tree, lazy_one_side_side, read_one_side_children_cancellable,
    spawn_dir_line_deltas, spawn_dir_scan, spawn_dir_scan_with_expanded, tally_counts,
    DirCompareOptions, DirCounts, DirFilter, DirLineDeltaHandle, DirNode, DirScanHandle,
    EntryStatus, ExpectedDestState, FlatDirRow,
};
use crate::external_editor::ExternalEditorConfig;
use crate::filters::{CompiledFileFilters, FileFilterRule};
use crate::fonts::{tree_arrow_width, tree_font_metrics, TreeFontMetrics};
use crate::settings::DirDiffSettings;
use crate::theme::Palette;
use crate::tree_list::{
    existing_dir_for_row, format_dir_count_label, format_file_count_label,
    open_directories_with_system_default, pointer_click_modifiers, render_file_name_with_delta,
    show_modal_path_preview, unique_existing_dirs_for_rows, FileLineDelta, LineDeltaMsg,
    TreeListState, TreeOpenBatch, TreeRowClick,
};

pub struct DirOpenAction {
    pub left: Option<PathBuf>,
    pub right: Option<PathBuf>,
    pub left_root: Option<PathBuf>,
    pub right_root: Option<PathBuf>,
    pub rel_path: PathBuf,
}

struct PendingDirExpand {
    rel_path: PathBuf,
    cancel: Arc<AtomicBool>,
    rx: Receiver<DirExpandResult>,
}

const DIR_EXPAND_POOL_THREADS: usize = 4;

fn shared_dir_expand_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(DIR_EXPAND_POOL_THREADS)
            .thread_name(|idx| format!("contra-dir-expand-{idx}"))
            .panic_handler(|_| {})
            .build()
            .ok()
    })
    .as_ref()
}

fn retain_valid_expanded(nodes: &[DirNode], expanded: &mut HashSet<PathBuf>) {
    let mut existing_dirs = HashSet::new();
    let mut lazy_dirs = HashSet::new();
    collect_dir_and_lazy_paths(nodes, &mut existing_dirs, &mut lazy_dirs);
    // Keep paths nested under still-unloaded lazy directories so expansions
    // performed while a rescan is in flight survive and re-queue once their
    // parent finishes loading.
    expanded.retain(|p| {
        existing_dirs.contains(p) || p.ancestors().skip(1).any(|anc| lazy_dirs.contains(anc))
    });
}

struct DirCopyItem {
    rel_path: PathBuf,
    src: PathBuf,
    dst: PathBuf,
    src_is_dir: bool,
    dst_exists: bool,
    dst_is_dir: bool,
}

impl DirCopyItem {
    fn expected_dest(&self) -> ExpectedDestState {
        ExpectedDestState {
            exists: self.dst_exists,
            is_dir: self.dst_is_dir,
        }
    }
}

struct DirDeleteItem {
    rel_path: PathBuf,
    left: Option<PathBuf>,
    right: Option<PathBuf>,
    is_dir: bool,
}

enum DirConfirmAction {
    CopyOverwrite {
        to_right: bool,
        items: Vec<DirCopyItem>,
        focus_cancel: bool,
    },
    Delete {
        items: Vec<DirDeleteItem>,
        focus_cancel: bool,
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
    OpenBackground(Vec<usize>),
    OpenExternal(Vec<usize>),
    OpenMarkdown(PathBuf),
    OpenDirectories {
        dirs: Vec<PathBuf>,
        missing_msg: &'static str,
    },
    CopyText { label: String, text: String },
    CopyToLeft(Vec<usize>),
    CopyToRight(Vec<usize>),
    DeleteRows(Vec<usize>),
}

struct DirExpandResult {
    rel_path: PathBuf,
    result: Result<Vec<DirNode>, String>,
}

/// Cached eligibility counts and target directories for an open multi-file
/// context menu, avoiding repeated filesystem probes on every repaint frame.
struct MultiMenuSnapshot {
    key: (Id, u64, u64),
    selected_rows: Vec<usize>,
    openable_count: usize,
    external_files: usize,
    external_sides: usize,
    left_dirs: Vec<PathBuf>,
    right_dirs: Vec<PathBuf>,
    left_present_rows: Vec<usize>,
    right_present_rows: Vec<usize>,
    copy_left_count: usize,
    copy_right_count: usize,
    delete_count: usize,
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
    flat_gen: u64,
    list: TreeListState,
    scan: Option<DirScanHandle>,
    pending_expands: HashSet<PathBuf>,
    expand_rxs: Vec<PendingDirExpand>,
    multi_menu_cache: Option<MultiMenuSnapshot>,
    delta_scans: Vec<DirLineDeltaHandle>,
    line_deltas: HashMap<PathBuf, FileLineDelta>,
    delta_scheduled: HashSet<PathBuf>,
    action_rx: Option<(&'static str, Receiver<DirActionOutcome>)>,
    pending_rescan: bool,
    scan_error: Option<String>,
    status_message: Option<String>,
    status_toast: crate::status_ui::StatusToastTracker,
    pending_confirm: Option<DirConfirmAction>,
    pending_open_markdown: Option<PathBuf>,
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
            flat_gen: 0,
            list: TreeListState::new(),
            scan: Some(scan),
            pending_expands: HashSet::new(),
            expand_rxs: Vec::new(),
            multi_menu_cache: None,
            delta_scans: Vec::new(),
            line_deltas: HashMap::new(),
            delta_scheduled: HashSet::new(),
            action_rx: None,
            pending_rescan: false,
            scan_error: None,
            status_message: None,
            status_toast: crate::status_ui::StatusToastTracker::default(),
            pending_confirm: None,
            pending_open_markdown: None,
            cancelled: false,
        }
    }

    pub fn take_open_markdown(&mut self) -> Option<PathBuf> {
        self.pending_open_markdown.take()
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn roots(&self) -> (&Path, &Path) {
        (&self.left_root, &self.right_root)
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
        self.set_status_message(
            "Wait for the running directory copy/delete operation to finish before closing.",
        );
    }

    pub fn poll_action(&mut self, ctx: &egui::Context) {
        if let Some((_, rx)) = &self.action_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.action_rx = None;
                    self.set_status_message(outcome.status_message);
                    if outcome.rescan || std::mem::take(&mut self.pending_rescan) {
                        self.restart_scan(ctx);
                    } else {
                        if self.restart_pending_lazy_expands(ctx) {
                            self.rebuild_flat();
                        }
                        self.schedule_missing_line_deltas(ctx);
                    }
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.action_rx = None;
                    self.pending_rescan = false;
                    self.set_status_message("Directory action thread terminated unexpectedly.");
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
        self.counts = DirCounts::default();
        self.flat_rows.clear();
        self.flat_gen = self.flat_gen.wrapping_add(1);
        self.multi_menu_cache = None;
        self.clear_pending_expands();
        self.reset_line_deltas();
        self.list.clear_selection();
        self.pending_confirm = None;
        self.set_status_message("Swapped left and right directories.");
        self.restart_scan(ctx);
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
        // Do not silently escalate hidden selected files (e.g. after collapsing
        // a folder or filtering) into a whole-directory action.
        if self.list.has_hidden_selected_files() {
            return Vec::new();
        }
        self.list
            .selected_row
            .filter(|&idx| self.flat_rows.get(idx).is_some_and(|r| r.is_dir))
            .into_iter()
            .collect()
    }

    /// Computes `(can_copy_left, can_copy_right, can_delete)` directly from the
    /// active selection without cloning selected row indices into a `Vec`.
    fn selected_action_capabilities(&self) -> (bool, bool, bool) {
        let len = self.flat_rows.len();
        let mut selected = self
            .list
            .selected_files()
            .iter()
            .copied()
            .filter(|&i| i < len);
        if let Some(first) = selected.next() {
            let second = selected.next();
            let is_multi = second.is_some();
            let mut can_left = false;
            let mut can_right = false;
            let mut can_delete = false;
            for i in std::iter::once(first).chain(second).chain(selected) {
                let row = &self.flat_rows[i];
                can_left |= row_can_copy_left_in_batch(row, is_multi);
                can_right |= row_can_copy_right_in_batch(row, is_multi);
                can_delete |= row_can_delete(row);
                if can_left && can_right && can_delete {
                    break;
                }
            }
            return (can_left, can_right, can_delete);
        }
        if self.list.has_hidden_selected_files() {
            return (false, false, false);
        }
        match self
            .list
            .selected_row
            .and_then(|idx| self.flat_rows.get(idx))
            .filter(|r| r.is_dir)
        {
            Some(row) => (
                row_can_copy_left_in_batch(row, false),
                row_can_copy_right_in_batch(row, false),
                row_can_delete(row),
            ),
            None => (false, false, false),
        }
    }

    fn request_copy(&mut self, ctx: &egui::Context, to_right: bool) {
        let rows = self.selected_action_rows();
        self.request_copy_rows(ctx, &rows, to_right);
    }

    fn request_copy_rows(&mut self, ctx: &egui::Context, row_indices: &[usize], to_right: bool) {
        if self.action_rx.is_some() || row_indices.is_empty() {
            return;
        }
        let (src_root, dst_root) = if to_right {
            (&self.left_root, &self.right_root)
        } else {
            (&self.right_root, &self.left_root)
        };
        let mut items = Vec::new();
        let mut path_error = None;
        let skip_identical = row_indices.len() > 1;
        let mut skipped_identical = 0usize;
        for &row_idx in row_indices {
            let Some(row) = self.flat_rows.get(row_idx) else {
                continue;
            };
            if matches!(row.status, EntryStatus::Error(_)) {
                continue;
            }
            if skip_identical && matches!(row.status, EntryStatus::Same) {
                skipped_identical += 1;
                continue;
            }
            let (src, dst) = match (
                checked_child_path(src_root, &row.rel_path),
                checked_child_path(dst_root, &row.rel_path),
            ) {
                (Ok(s), Ok(d)) => (s, d),
                (Err(err), _) | (_, Err(err)) => {
                    if path_error.is_none() {
                        path_error = Some(err);
                    }
                    continue;
                }
            };
            let Ok(src_meta) = fs::symlink_metadata(&src) else {
                continue;
            };
            let dst_meta = fs::symlink_metadata(&dst).ok();
            items.push(DirCopyItem {
                rel_path: row.rel_path.clone(),
                src,
                dst,
                src_is_dir: src_meta.file_type().is_dir(),
                dst_exists: dst_meta.is_some(),
                dst_is_dir: dst_meta.is_some_and(|m| m.file_type().is_dir()),
            });
        }
        if items.is_empty() {
            self.set_status_message(path_error.unwrap_or_else(|| {
                if skipped_identical > 0 {
                    "Selected files are already identical.".into()
                } else if to_right {
                    "Nothing on left side to copy.".into()
                } else {
                    "Nothing on right side to copy.".into()
                }
            }));
            return;
        }
        if items.iter().any(|it| it.dst_exists) {
            self.pending_confirm = Some(DirConfirmAction::CopyOverwrite {
                to_right,
                items,
                focus_cancel: true,
            });
        } else {
            self.execute_copy_items(ctx, to_right, items);
        }
    }

    fn execute_copy_items(
        &mut self,
        ctx: &egui::Context,
        to_right: bool,
        items: Vec<DirCopyItem>,
    ) {
        if self.action_rx.is_some() || items.is_empty() {
            return;
        }
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("contra-dir-copy".into())
            .spawn(move || {
                let side = if to_right { "right" } else { "left" };
                let outcome = if items.len() == 1 {
                    let item = &items[0];
                    match copy_entry_checked_with_source(&item.src, &item.dst, Some(item.src_is_dir), Some(item.expected_dest())) {
                        Ok(warning) => {
                            let status_message = match warning {
                                None => format!("Copied {} to {side}.", item.rel_path.display()),
                                Some(warn) => format!(
                                    "Copied {} to {side}, but {warn}",
                                    item.rel_path.display()
                                ),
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
                    }
                } else {
                    let mut copied = 0usize;
                    let mut warnings = Vec::new();
                    let mut errors = Vec::new();
                    for item in &items {
                        match copy_entry_checked_with_source(&item.src, &item.dst, Some(item.src_is_dir), Some(item.expected_dest())) {
                            Ok(warning) => {
                                copied += 1;
                                if let Some(warn) = warning {
                                    warnings.push(warn);
                                }
                            }
                            Err(err) => errors.push(err),
                        }
                    }
                    let status_message = if !errors.is_empty() {
                        if copied > 0 {
                            format!(
                                "Copied {copied} file(s) to {side}; errors: {}",
                                errors.join("; ")
                            )
                        } else {
                            errors.join("; ")
                        }
                    } else if !warnings.is_empty() {
                        format!(
                            "Copied {copied} file(s) to {side}, with warning(s): {}",
                            warnings.join("; ")
                        )
                    } else {
                        format!("Copied {copied} file(s) to {side}.")
                    };
                    DirActionOutcome {
                        status_message,
                        rescan: copied > 0,
                    }
                };
                let _ = tx.send(outcome);
                ctx_clone.request_repaint();
            }) {
            Ok(_) => {
                if let Some(prev) = self.scan.take() {
                    prev.cancel.store(true, Ordering::Relaxed);
                    // Restart the interrupted scan after the copy finishes even if
                    // the copy fails and reports `rescan: false`.
                    self.pending_rescan = true;
                }
                self.clear_pending_expands();
                self.cancel_delta_scans();
                self.action_rx = Some(("Copying...", rx));
            }
            Err(err) => {
                self.set_status_message(format!("Failed to start copy thread: {err}"));
            }
        }
    }

    fn request_delete(&mut self) {
        let rows = self.selected_action_rows();
        self.request_delete_rows(&rows);
    }

    fn request_delete_rows(&mut self, row_indices: &[usize]) {
        if self.action_rx.is_some() || row_indices.is_empty() {
            return;
        }
        let mut items = Vec::new();
        for &row_idx in row_indices {
            let Some(row) = self.flat_rows.get(row_idx) else {
                continue;
            };
            if matches!(row.status, EntryStatus::Error(_)) {
                continue;
            }
            let left = checked_child_path(&self.left_root, &row.rel_path)
                .ok()
                .and_then(|p| fs::symlink_metadata(&p).ok().map(|m| (p, m)));
            let right = checked_child_path(&self.right_root, &row.rel_path)
                .ok()
                .and_then(|p| fs::symlink_metadata(&p).ok().map(|m| (p, m)));
            if left.is_none() && right.is_none() {
                continue;
            }
            let is_dir = left.as_ref().is_some_and(|(_, m)| m.file_type().is_dir())
                || right.as_ref().is_some_and(|(_, m)| m.file_type().is_dir());
            items.push(DirDeleteItem {
                rel_path: row.rel_path.clone(),
                left: left.map(|(p, _)| p),
                right: right.map(|(p, _)| p),
                is_dir,
            });
        }
        if items.is_empty() {
            self.set_status_message(if row_indices.len() > 1 {
                "None of the selected files exist on disk."
            } else {
                "Selected entry does not exist on disk."
            });
            return;
        }
        self.pending_confirm = Some(DirConfirmAction::Delete {
            items,
            focus_cancel: true,
        });
    }

    fn open_selected_external(&mut self, external_editor: &ExternalEditorConfig) {
        let rows = self.selected_file_row_indices();
        self.open_rows_external(&rows, external_editor);
    }

    fn open_rows_external(
        &mut self,
        row_indices: &[usize],
        external_editor: &ExternalEditorConfig,
    ) {
        if row_indices.is_empty() {
            return;
        }
        let mut row_targets: Vec<Vec<PathBuf>> = Vec::new();
        let mut total_targets = 0usize;
        let mut missing_rows = 0usize;
        for &row_idx in row_indices {
            let Some(row) = self.flat_rows.get(row_idx) else {
                continue;
            };
            if row.is_dir {
                continue;
            }
            let mut paths = Vec::new();
            if let Ok(lp) = checked_child_path(&self.left_root, &row.rel_path) {
                if is_openable_regular_file(&lp) {
                    paths.push(lp);
                }
            }
            if let Ok(rp) = checked_child_path(&self.right_root, &row.rel_path) {
                if is_openable_regular_file(&rp) {
                    paths.push(rp);
                }
            }
            if paths.is_empty() {
                missing_rows += 1;
            } else {
                total_targets += paths.len();
                row_targets.push(paths);
            }
        }
        if row_targets.is_empty() {
            self.set_status_message(if row_indices.len() > 1 {
                "None of the selected files are regular files on disk."
            } else {
                "Selected entry is not an existing regular file on disk."
            });
            return;
        }
        if total_targets > crate::tree_list::MAX_BATCH_EXTERNAL_LAUNCHES {
            self.set_status_message(format!(
                "Refusing to open {total_targets} files in external editor at once (limit: {}); narrow your selection.",
                crate::tree_list::MAX_BATCH_EXTERNAL_LAUNCHES
            ));
            return;
        }
        let mut opened_sides = 0usize;
        let mut opened_files = 0usize;
        let mut errors = Vec::new();
        for paths in row_targets {
            let mut row_opened = false;
            for path in paths {
                match external_editor.open_file(&path, 1) {
                    Ok(()) => {
                        opened_sides += 1;
                        row_opened = true;
                    }
                    Err(err) => errors.push(err),
                }
            }
            if row_opened {
                opened_files += 1;
            }
        }
        if !errors.is_empty() {
            self.set_status_message(if opened_sides > 0 {
                format!(
                    "Opened {opened_files} file(s) ({opened_sides} side(s)); errors: {}",
                    errors.join("; ")
                )
            } else {
                errors.join("; ")
            });
        } else if row_indices.len() == 1 {
            if let Some(row) = self.flat_rows.get(row_indices[0]) {
                self.set_status_message(format!(
                    "Opened {} ({opened_sides} side(s)) in external editor.",
                    row.rel_path.display()
                ));
            }
        } else if missing_rows > 0 {
            self.set_status_message(format!(
                "Opened {opened_files} file(s) ({opened_sides} side(s)) in external editor (skipped {missing_rows} missing from disk)."
            ));
        } else {
            self.set_status_message(format!(
                "Opened {opened_files} file(s) ({opened_sides} side(s)) in external editor."
            ));
        }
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

    fn open_rows_background(
        &mut self,
        row_indices: &[usize],
    ) -> Option<TreeOpenBatch<DirOpenAction>> {
        if row_indices.len() == 1 {
            let row = self.flat_rows.get(row_indices[0]).cloned()?;
            let action = self.action_for_row(&row)?;
            self.set_status_message(format!("Opened {} in background.", action.rel_path.display()));
            return Some(TreeOpenBatch {
                items: vec![action],
                background: true,
            });
        }
        let mut items = Vec::new();
        let mut skipped = 0usize;
        for &idx in row_indices {
            let Some(row) = self.flat_rows.get(idx) else {
                continue;
            };
            if !self.row_can_open_diff(row) {
                skipped += 1;
                continue;
            }
            let (left, right) = self.row_open_paths(row);
            items.push(DirOpenAction {
                left,
                right,
                left_root: Some(self.left_root.clone()),
                right_root: Some(self.right_root.clone()),
                rel_path: row.rel_path.clone(),
            });
        }
        if items.is_empty() {
            self.set_status_message(
                "Cannot open selected files: only regular files can be opened in file diff.",
            );
            return None;
        }
        self.set_status_message(if skipped > 0 {
            format!(
                "Opened {} tab(s) in background (skipped {skipped} non-regular/error entry).",
                items.len()
            )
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
        self.list.step_matching(
            delta,
            rows.len(),
            row_stride,
            |i| !matches!(rows[i].status, EntryStatus::Same),
            |i| (rows[i].rel_path.clone(), rows[i].is_dir),
        )
    }

    #[cfg(test)]
    fn set_selected_row(&mut self, row: Option<usize>) {
        let rows = &self.flat_rows;
        self.list
            .set_selected_row(row, rows.len(), |i| (rows[i].rel_path.clone(), rows[i].is_dir));
    }

    pub fn show_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
        let Some(mut action) = self.pending_confirm.take() else {
            return;
        };
        let esc_pressed = ctx.input_mut(crate::escape_shortcut_pressed);
        let dismissed = match &mut action {
            DirConfirmAction::CopyOverwrite {
                to_right,
                items,
                focus_cancel,
            } => {
                let (confirmed, closed) = self.show_copy_overwrite_modal(
                    ctx,
                    palette,
                    *to_right,
                    items,
                    focus_cancel,
                );
                if confirmed {
                    let to_right = *to_right;
                    let items = std::mem::take(items);
                    self.execute_copy_items(ctx, to_right, items);
                    ctx.request_repaint();
                    return;
                }
                closed || esc_pressed
            }
            DirConfirmAction::Delete {
                items,
                focus_cancel,
            } => {
                let (del_left, del_right, closed) =
                    self.show_delete_modal(ctx, palette, items, focus_cancel);
                if del_left || del_right {
                    let items = std::mem::take(items);
                    self.execute_delete_items(ctx, items, del_left, del_right);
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

    fn show_copy_overwrite_modal(
        &self,
        ctx: &egui::Context,
        palette: &Palette,
        to_right: bool,
        items: &[DirCopyItem],
        focus_cancel: &mut bool,
    ) -> (bool, bool) {
        let mut confirmed = false;
        let mut closed = false;
        let mut open = true;
        let side = if to_right { "right" } else { "left" };
        let overwrites: Vec<&DirCopyItem> = items.iter().filter(|it| it.dst_exists).collect();
        let any_dir_overwrite = overwrites.iter().any(|it| it.dst_is_dir || it.src_is_dir);
        let prompt = if items.len() == 1 {
            let item = &items[0];
            match (item.dst_is_dir, item.src_is_dir) {
                (true, true) => format!(
                    "Replace existing directory {}? All files currently in the destination directory (including unique, hidden, and filtered entries such as .git) will be permanently deleted, and all source entries (including filtered ones) will be copied.",
                    item.rel_path.display()
                ),
                (true, false) => format!(
                    "Replace existing directory {} and all its contents (including hidden and filtered entries such as .git) with file?",
                    item.rel_path.display()
                ),
                (false, true) => format!(
                    "Overwrite existing file {} with directory (including hidden and filtered entries)?",
                    item.rel_path.display()
                ),
                (false, false) => format!("Overwrite existing {}?", item.rel_path.display()),
            }
        } else if any_dir_overwrite {
            format!(
                "Copy {} selected entries to {side}? {} existing destination(s) will be overwritten, including directory contents (hidden and filtered entries such as .git) which will be permanently deleted.",
                items.len(),
                overwrites.len()
            )
        } else {
            format!(
                "Copy {} selected file(s) to {side}? {} existing file(s) on the {side} side will be overwritten.",
                items.len(),
                overwrites.len()
            )
        };
        Window::new("Confirm Overwrite")
            .id(self.id.with("confirm_copy"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(prompt);
                if items.len() == 1 {
                    let item = &items[0];
                    ui.label(
                        RichText::new(format!("From: {}", item.src.display()))
                            .small()
                            .color(palette.muted),
                    );
                    ui.label(
                        RichText::new(format!("To:   {}", item.dst.display()))
                            .small()
                            .color(palette.muted),
                    );
                } else {
                    show_modal_path_preview(
                        ui,
                        overwrites.iter().map(|item| {
                            if item.dst_is_dir || item.src_is_dir {
                                format!("{} (directory)", item.rel_path.display())
                            } else {
                                item.rel_path.display().to_string()
                            }
                        }),
                        overwrites.len(),
                        palette,
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Overwrite").clicked() {
                        confirmed = true;
                        closed = true;
                    }
                    let cancel_resp = ui.button("Cancel");
                    if *focus_cancel {
                        cancel_resp.request_focus();
                        *focus_cancel = false;
                    }
                    if cancel_resp.clicked() {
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
        items: &[DirDeleteItem],
        focus_cancel: &mut bool,
    ) -> (bool, bool, bool) {
        let mut delete_left = false;
        let mut delete_right = false;
        let mut closed = false;
        let mut open = true;
        let has_left = items.iter().any(|it| it.left.is_some());
        let has_right = items.iter().any(|it| it.right.is_some());
        Window::new("Confirm Delete")
            .id(self.id.with("confirm_delete"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                if items.len() == 1 {
                    let item = &items[0];
                    let dir_note = if item.is_dir {
                        " (directory, including hidden and filtered entries such as .git)"
                    } else {
                        ""
                    };
                    ui.label(format!(
                        "Permanently delete {}{}?",
                        item.rel_path.display(),
                        dir_note
                    ));
                    if let Some(lp) = &item.left {
                        ui.label(
                            RichText::new(format!("Left:  {}", lp.display()))
                                .small()
                                .color(palette.muted),
                        );
                    }
                    if let Some(rp) = &item.right {
                        ui.label(
                            RichText::new(format!("Right: {}", rp.display()))
                                .small()
                                .color(palette.muted),
                        );
                    }
                } else {
                    let any_dir = items.iter().any(|it| it.is_dir);
                    if any_dir {
                        ui.label(format!(
                            "Permanently delete {} selected entries (including directory contents, hidden and filtered entries such as .git)?",
                            items.len()
                        ));
                    } else {
                        ui.label(format!(
                            "Permanently delete {} selected file(s)?",
                            items.len()
                        ));
                    }
                    show_modal_path_preview(
                        ui,
                        items.iter().map(|item| {
                            if item.is_dir {
                                format!("{} (directory)", item.rel_path.display())
                            } else {
                                item.rel_path.display().to_string()
                            }
                        }),
                        items.len(),
                        palette,
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if has_left && ui.button("Delete Left").clicked() {
                        delete_left = true;
                        closed = true;
                    }
                    if has_right && ui.button("Delete Right").clicked() {
                        delete_right = true;
                        closed = true;
                    }
                    if has_left && has_right && ui.button("Delete Both").clicked() {
                        delete_left = true;
                        delete_right = true;
                        closed = true;
                    }
                    let cancel_resp = ui.button("Cancel");
                    if *focus_cancel {
                        cancel_resp.request_focus();
                        *focus_cancel = false;
                    }
                    if cancel_resp.clicked() {
                        closed = true;
                    }
                });
            });
        (delete_left, delete_right, closed || !open)
    }

    fn execute_delete_items(
        &mut self,
        ctx: &egui::Context,
        items: Vec<DirDeleteItem>,
        delete_left: bool,
        delete_right: bool,
    ) {
        if self.action_rx.is_some() || items.is_empty() {
            return;
        }
        let single_rel = (items.len() == 1).then(|| items[0].rel_path.clone());
        let mut entry_targets: Vec<Vec<PathBuf>> = Vec::new();
        for item in items {
            let mut paths = Vec::new();
            if delete_left {
                if let Some(lp) = item.left {
                    paths.push(lp);
                }
            }
            if delete_right {
                if let Some(rp) = item.right {
                    paths.push(rp);
                }
            }
            if !paths.is_empty() {
                entry_targets.push(paths);
            }
        }
        if entry_targets.is_empty() {
            return;
        }
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("contra-dir-delete".into())
            .spawn(move || {
                let mut errors = Vec::new();
                let mut deleted_sides = 0usize;
                let mut deleted_entries = 0usize;
                for paths in &entry_targets {
                    let mut entry_had_delete = false;
                    for target in paths {
                        match delete_entry(target) {
                            Ok(()) => {
                                deleted_sides += 1;
                                entry_had_delete = true;
                            }
                            Err(err) => errors.push(err),
                        }
                    }
                    if entry_had_delete {
                        deleted_entries += 1;
                    }
                }
                let status_message = if !errors.is_empty() {
                    if deleted_sides > 0 {
                        format!(
                            "Deleted {deleted_entries} entry/entries ({deleted_sides} side(s)); errors: {}",
                            errors.join("; ")
                        )
                    } else {
                        errors.join("; ")
                    }
                } else if let Some(rel) = single_rel {
                    format!("Deleted {} ({deleted_sides} side(s)).", rel.display())
                } else {
                    format!("Deleted {deleted_entries} file(s) ({deleted_sides} side(s)).")
                };
                // Always rescan so partial deletions stay in sync with disk.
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
                self.clear_pending_expands();
                self.cancel_delta_scans();
                self.action_rx = Some(("Deleting...", rx));
            }
            Err(err) => {
                self.set_status_message(format!("Failed to start delete thread: {err}"));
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
        self.clear_pending_expands();
        self.cancel_delta_scans();
        self.cancelled = false;
        let expanded = if self.has_completed_initial_scan {
            self.expanded.clone()
        } else {
            HashSet::new()
        };
        self.scan = Some(spawn_dir_scan_with_expanded(
            ctx.clone(),
            self.left_root.clone(),
            self.right_root.clone(),
            self.options.clone(),
            expanded,
        ));
    }

    fn rebuild_flat(&mut self) {
        self.flat_rows = flatten_tree(&self.nodes, &self.expanded, &self.filter);
        self.flat_gen = self.flat_gen.wrapping_add(1);
        self.multi_menu_cache = None;
        let rows = &self.flat_rows;
        self.list
            .restore_selection(rows.len(), |i| (rows[i].rel_path.as_path(), rows[i].is_dir));
    }

    fn recompute_counts(&mut self) {
        let mut counts = DirCounts::default();
        tally_counts(&self.nodes, &mut counts);
        self.counts = counts;
    }

    fn clear_pending_expands(&mut self) {
        self.pending_expands.clear();
        for task in self.expand_rxs.drain(..) {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn cancel_pending_expand(&mut self, rel: &Path) {
        if self.pending_expands.remove(rel) {
            self.expand_rxs.retain(|task| {
                if task.rel_path == rel {
                    task.cancel.store(true, Ordering::Relaxed);
                    false
                } else {
                    true
                }
            });
        }
    }

    fn start_lazy_expand(&mut self, ctx: &egui::Context, rel: PathBuf, is_left: bool) {
        if !self.pending_expands.insert(rel.clone()) {
            return;
        }
        let Some(pool) = shared_dir_expand_pool() else {
            self.pending_expands.remove(&rel);
            self.set_status_message("Failed to initialize directory expand thread pool.");
            return;
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let notifier = crate::RepaintNotifier::from_ctx(ctx.clone());
        let left_root = self.left_root.clone();
        let right_root = self.right_root.clone();
        let filters = Arc::clone(&self.options.file_filters);
        let worker_rel = rel.clone();
        pool.spawn(move || {
            let Some(result) = read_one_side_children_cancellable(
                &worker_rel,
                is_left,
                &left_root,
                &right_root,
                &filters,
                &worker_cancel,
                None,
            ) else {
                return;
            };
            if worker_cancel.load(Ordering::Relaxed) {
                return;
            }
            let _ = tx.send(DirExpandResult {
                rel_path: worker_rel,
                result,
            });
            notifier.request_repaint();
        });
        self.expand_rxs.push(PendingDirExpand {
            rel_path: rel,
            cancel,
            rx,
        });
    }

    fn poll_expands(&mut self, ctx: &egui::Context) {
        // Hold lazy-expand results while a copy/delete action is running so we do
        // not mutate `self.nodes` mid-operation; a subsequent rescan discards them.
        if self.action_rx.is_some() || self.expand_rxs.is_empty() {
            return;
        }
        let mut completed = Vec::new();
        let mut disconnected = Vec::new();
        let pending = &mut self.pending_expands;
        self.expand_rxs.retain(|task| match task.rx.try_recv() {
            Ok(item) => {
                pending.remove(&task.rel_path);
                completed.push(item);
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => {
                pending.remove(&task.rel_path);
                if !task.cancel.load(Ordering::Relaxed) {
                    disconnected.push(task.rel_path.clone());
                }
                false
            }
        });
        let mut any_disconnected = false;
        for rel in disconnected {
            self.expanded.remove(&rel);
            self.set_status_message(format!(
                "Folder expand worker terminated unexpectedly for {}.",
                rel.display()
            ));
            any_disconnected = true;
        }
        let mut any_applied = false;
        for item in completed {
            if apply_one_side_children(&mut self.nodes, &item.rel_path, item.result) {
                any_applied = true;
            }
        }
        if any_applied {
            retain_valid_expanded(&self.nodes, &mut self.expanded);
            self.restart_pending_lazy_expands(ctx);
            self.recompute_counts();
            self.rebuild_flat();
            if self.scan.is_none() {
                self.schedule_missing_line_deltas(ctx);
            }
        } else if any_disconnected {
            self.rebuild_flat();
        }
    }

    fn restart_pending_lazy_expands(&mut self, ctx: &egui::Context) -> bool {
        let mut to_expand: Vec<(PathBuf, bool)> = self
            .expanded
            .iter()
            .filter(|p| !self.pending_expands.contains(*p))
            .filter_map(|p| lazy_one_side_side(&self.nodes, p).map(|is_left| (p.clone(), is_left)))
            .collect();
        if to_expand.is_empty() {
            return false;
        }
        to_expand.sort_by_key(|(p, _)| p.components().count());
        for (rel, is_left) in to_expand {
            self.start_lazy_expand(ctx, rel, is_left);
        }
        true
    }

    fn cancel_delta_scans(&mut self) {
        for handle in self.delta_scans.drain(..) {
            handle.cancel();
        }
        // Retain only already-computed paths in `delta_scheduled` so entries
        // cancelled mid-flight can be rescheduled if a scan/action cancels or fails.
        self.delta_scheduled
            .retain(|p| self.line_deltas.contains_key(p));
    }

    fn reset_line_deltas(&mut self) {
        self.cancel_delta_scans();
        self.line_deltas.clear();
        self.delta_scheduled.clear();
    }

    fn schedule_missing_line_deltas(&mut self, ctx: &egui::Context) {
        let tasks = collect_dir_delta_tasks(&self.nodes, &mut self.delta_scheduled);
        if !tasks.is_empty() {
            self.delta_scans.push(spawn_dir_line_deltas(
                ctx.clone(),
                self.left_root.clone(),
                self.right_root.clone(),
                tasks,
            ));
        }
    }

    fn poll_line_deltas(&mut self) {
        let line_deltas = &mut self.line_deltas;
        self.delta_scans.retain(|handle| loop {
            match handle.rx.try_recv() {
                Ok(LineDeltaMsg::Batch(items)) => {
                    for (rel_path, delta) in items {
                        line_deltas.insert(rel_path, delta);
                    }
                }
                Ok(LineDeltaMsg::Finished) | Err(TryRecvError::Disconnected) => return false,
                Err(TryRecvError::Empty) => return true,
            }
        });
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        self.poll_action(ctx);
        self.poll_line_deltas();
        self.poll_expands(ctx);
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
                    // folder state when a scan is cancelled mid-flight, re-queue any
                    // still-lazy expanded folders whose workers were cancelled at scan
                    // start, and resume paused line-delta computation.
                    if self.restart_pending_lazy_expands(ctx) {
                        self.rebuild_flat();
                    }
                    self.schedule_missing_line_deltas(ctx);
                    return;
                }
                self.scan_error = None;
                self.clear_pending_expands();
                self.nodes = result.nodes;
                self.counts = result.counts;
                if !self.has_completed_initial_scan {
                    self.has_completed_initial_scan = true;
                    self.expanded.clear();
                    collect_changed_dir_paths(&self.nodes, &mut self.expanded);
                } else {
                    // The background scan already populated directories that were
                    // expanded when it started; prune removed directories (retaining
                    // descendants under still-lazy folders expanded mid-scan) and
                    // asynchronously load the remaining lazy folders.
                    retain_valid_expanded(&self.nodes, &mut self.expanded);
                    self.restart_pending_lazy_expands(ctx);
                }
                self.rebuild_flat();
                self.reset_line_deltas();
                self.schedule_missing_line_deltas(ctx);
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
            }
            Err(TryRecvError::Disconnected) => {
                self.scan = None;
                self.cancel_delta_scans();
                if self.restart_pending_lazy_expands(ctx) {
                    self.rebuild_flat();
                }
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
        let (can_copy_left, can_copy_right, can_delete) = if busy {
            (false, false, false)
        } else {
            self.selected_action_capabilities()
        };

        let selected_text = self
            .list
            .has_multi_selection()
            .then(|| format!("{} selected", self.list.selected_files().len()));
        let summary_text = (self.action_rx.is_none() && self.scan.is_none()).then(|| {
            let prefix = if self.cancelled { "Cancelled: " } else { "" };
            let err_part = if self.counts.errors > 0 {
                format!(", {} err", self.counts.errors)
            } else {
                String::new()
            };
            format!(
                "{prefix}{} mod, {} left, {} right, {} same{err_part} ({:.1} ms)",
                self.counts.modified,
                self.counts.left_only,
                self.counts.right_only,
                self.counts.same,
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
            if let Some((label, _)) = &self.action_rx {
                // Use a non-animated status label so software-GL sessions repaint
                // only on throttled progress updates or completion.
                ui.label(RichText::new(*label).color(palette.status_modified));
            } else if let Some(handle) = &self.scan {
                if ui
                    .button("Cancel")
                    .on_hover_text("Cancel the running directory scan (Escape)")
                    .clicked()
                {
                    handle.cancel.store(true, Ordering::Relaxed);
                }
                let count = handle.scanned.load(Ordering::Relaxed);
                ui.label(
                    RichText::new(format!("Scanning ({count} entries)..."))
                        .color(palette.status_modified),
                );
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
                .on_hover_text("Copy selected entry/files from right to left (Alt+Left)")
                .on_disabled_hover_text("Select an entry present on the right side to copy left")
                .clicked()
            {
                out.copy_to_left = true;
            }
            if ui
                .add_enabled(can_copy_right, Button::new("Copy ->"))
                .on_hover_text("Copy selected entry/files from left to right (Alt+Right)")
                .on_disabled_hover_text("Select an entry present on the left side to copy right")
                .clicked()
            {
                out.copy_to_right = true;
            }
            if ui
                .add_enabled(can_delete, Button::new("Delete"))
                .on_hover_text("Delete selected entry/files from disk (Delete)")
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
            // Stay open while several filters are toggled; menus close on any click by default.
            let menu_config = egui::containers::menu::MenuConfig::default()
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
            let filter_menu = egui::containers::menu::MenuButton::new(filter_label).config(menu_config);
            let (filter_button, _) = filter_menu.ui(ui, |ui| {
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
            });
            filter_button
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
                self.clear_pending_expands();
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

            trailing_drawn_inline = trailing.try_show_inline(ui);
        });
        if !trailing_drawn_inline {
            trailing.show_wrapped_row(ui);
        }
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
        &mut self,
        ui: &mut Ui,
        row_pos: usize,
        palette: &Palette,
        tree_font: &TreeFontMetrics,
        arrow_w: f32,
        row_h: f32,
        open_context_menu: bool,
        clicked_row: &mut Option<TreeRowClick>,
        row_action: &mut Option<DirRowAction>,
    ) -> crate::context_menu::ContextMenuOutcome {
        let row = &self.flat_rows[row_pos];
        let width = ui.available_width();
        let row_key = (&row.rel_path, row.is_dir);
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
        let color = status_color(&row.status, palette);
        let indent = row.depth as f32 * arrow_w + 8.0;
        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(row_key)
                .max_rect(rect)
                .layout(Layout::right_to_left(Align::Center)),
        );
        row_ui.add_space(8.0);
        let status_text = if row.is_dir && self.pending_expands.contains(&row.rel_path) {
            "Loading...".to_owned()
        } else {
            match &row.status {
                EntryStatus::Error(msg) => format!("Error: {msg}"),
                other => other.label().to_owned(),
            }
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
                let delta = self.line_deltas.get(&row.rel_path).copied();
                render_file_name_with_delta(ui, &row.name, color, delta, palette, tree_font);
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
                *row_action = Some(DirRowAction::ToggleDir(row.rel_path.clone()));
            } else {
                *row_action = Some(DirRowAction::OpenDiff(row_pos));
            }
        }

        // Compute disk existence and action eligibility lazily only while the context
        // menu is actually open so normal repaint frames avoid per-row stat syscalls.
        let open_at =
            open_context_menu.then(|| crate::context_menu::row_menu_anchor(ui, rect, indent + 24.0));
        let owner_id = resp.id;
        crate::context_menu::show_context_menu(ui, &resp, open_at, |menu| {
            self.show_row_context_menu(menu, row_pos, owner_id, row_action);
        })
    }

    fn show_row_context_menu(
        &mut self,
        menu: &mut crate::context_menu::ContextMenuUi<'_>,
        row_pos: usize,
        owner_id: Id,
        row_action: &mut Option<DirRowAction>,
    ) {
        if self.list.is_multi_context_menu(row_pos) {
            self.show_multi_context_menu(menu, owner_id, row_action);
        } else {
            self.multi_menu_cache = None;
            self.show_single_context_menu(menu, row_pos, row_action);
        }
    }

    fn build_multi_menu_snapshot(&self, key: (Id, u64, u64)) -> MultiMenuSnapshot {
        let selected_rows = self.selected_file_row_indices();
        let mut openable_count = 0usize;
        let mut external_files = 0usize;
        let mut external_sides = 0usize;
        let mut left_present_rows = Vec::new();
        let mut right_present_rows = Vec::new();
        let mut copy_left_count = 0usize;
        let mut copy_right_count = 0usize;
        let mut delete_count = 0usize;

        for &i in &selected_rows {
            let row = &self.flat_rows[i];
            let left_ok = checked_child_path(&self.left_root, &row.rel_path)
                .ok()
                .is_some_and(|p| is_openable_regular_file(&p));
            let right_ok = checked_child_path(&self.right_root, &row.rel_path)
                .ok()
                .is_some_and(|p| is_openable_regular_file(&p));
            let can_open_diff = !row.is_dir
                && match row.status {
                    EntryStatus::Error(_) | EntryStatus::TypeMismatch => false,
                    EntryStatus::LeftOnly => left_ok,
                    EntryStatus::RightOnly => right_ok,
                    EntryStatus::Same | EntryStatus::Modified => left_ok && right_ok,
                };
            if can_open_diff {
                openable_count += 1;
            }
            if left_ok || right_ok {
                external_files += 1;
                external_sides += usize::from(left_ok) + usize::from(right_ok);
            }
            let (has_left, has_right) = self.row_side_presence(row);
            if has_left {
                left_present_rows.push(i);
            }
            if has_right {
                right_present_rows.push(i);
            }
            if row_can_copy_left_in_batch(row, true) {
                copy_left_count += 1;
            }
            if row_can_copy_right_in_batch(row, true) {
                copy_right_count += 1;
            }
            if row_can_delete(row) {
                delete_count += 1;
            }
        }

        let left_dirs = unique_existing_dirs_for_rows(
            &self.left_root,
            selected_rows
                .iter()
                .map(|&i| (self.flat_rows[i].rel_path.as_path(), self.flat_rows[i].is_dir)),
        );
        let right_dirs = unique_existing_dirs_for_rows(
            &self.right_root,
            selected_rows
                .iter()
                .map(|&i| (self.flat_rows[i].rel_path.as_path(), self.flat_rows[i].is_dir)),
        );

        MultiMenuSnapshot {
            key,
            selected_rows,
            openable_count,
            external_files,
            external_sides,
            left_dirs,
            right_dirs,
            left_present_rows,
            right_present_rows,
            copy_left_count,
            copy_right_count,
            delete_count,
        }
    }

    fn show_multi_context_menu(
        &mut self,
        menu: &mut crate::context_menu::ContextMenuUi<'_>,
        owner_id: Id,
        row_action: &mut Option<DirRowAction>,
    ) {
        let busy = self.action_rx.is_some();
        let cache_key = (owner_id, self.list.selection_gen(), self.flat_gen);
        if self.multi_menu_cache.as_ref().is_none_or(|c| c.key != cache_key) {
            self.multi_menu_cache = Some(self.build_multi_menu_snapshot(cache_key));
        }
        let snap = self
            .multi_menu_cache
            .as_ref()
            .expect("multi-menu snapshot initialized");
        let flat_rows = &self.flat_rows;
        let left_root = &self.left_root;
        let right_root = &self.right_root;
        let count = snap.selected_rows.len();

        add_dir_menu_item_lazy(
            menu,
            snap.openable_count > 0,
            &format_file_count_label("Open in Background", snap.openable_count),
            Some("Enter"),
            None,
            Some("Only matching regular files can be opened in file diff"),
            || DirRowAction::OpenBackground(snap.selected_rows.clone()),
            row_action,
        );
        let external_label = if snap.external_sides > snap.external_files {
            format!("Open in External Editor ({} files)", snap.external_sides)
        } else {
            format_file_count_label("Open in External Editor", snap.external_files)
        };
        add_dir_menu_item_lazy(
            menu,
            snap.external_files > 0,
            &external_label,
            Some("Shift+Ctrl+O"),
            None,
            Some("Selected files do not exist as regular files on disk"),
            || DirRowAction::OpenExternal(snap.selected_rows.clone()),
            row_action,
        );
        add_open_side_dir_menu_items_from_dirs(
            menu,
            [&snap.left_dirs, &snap.right_dirs],
            true,
            row_action,
        );

        menu.separator();
        let left_count = snap.left_present_rows.len();
        let right_count = snap.right_present_rows.len();
        let has_any_real = left_count > 0 || right_count > 0;
        let copy_names_label = if has_any_real {
            format!("Copy Filenames ({count})")
        } else {
            "Copy Filenames".to_owned()
        };
        let copy_rel_label = if has_any_real {
            format!("Copy Relative Paths ({count})")
        } else {
            "Copy Relative Paths".to_owned()
        };
        add_dir_menu_item_lazy(
            menu,
            has_any_real,
            &copy_names_label,
            None,
            None,
            None,
            || DirRowAction::CopyText {
                label: format!("{count} filenames"),
                text: snap
                    .selected_rows
                    .iter()
                    .map(|&i| flat_rows[i].name.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            },
            row_action,
        );
        add_dir_menu_item_lazy(
            menu,
            has_any_real,
            &copy_rel_label,
            None,
            None,
            None,
            || DirRowAction::CopyText {
                label: format!("{count} relative paths"),
                text: snap
                    .selected_rows
                    .iter()
                    .map(|&i| flat_rows[i].rel_path.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            },
            row_action,
        );
        let left_copy_label = match left_count {
            0 => "Copy Left Full Paths".to_owned(),
            1 => "Copy Left Full Path (1)".to_owned(),
            n => format!("Copy Left Full Paths ({n})"),
        };
        add_dir_menu_item_lazy(
            menu,
            left_count > 0,
            &left_copy_label,
            None,
            None,
            Some("None of the selected files exist on the left side"),
            || {
                let label = if left_count == 1 {
                    "left full path".to_owned()
                } else {
                    format!("{left_count} left full paths")
                };
                DirRowAction::CopyText {
                    label,
                    text: join_full_paths_for_copy(left_root, flat_rows, &snap.left_present_rows),
                }
            },
            row_action,
        );
        let right_copy_label = match right_count {
            0 => "Copy Right Full Paths".to_owned(),
            1 => "Copy Right Full Path (1)".to_owned(),
            n => format!("Copy Right Full Paths ({n})"),
        };
        add_dir_menu_item_lazy(
            menu,
            right_count > 0,
            &right_copy_label,
            None,
            None,
            Some("None of the selected files exist on the right side"),
            || {
                let label = if right_count == 1 {
                    "right full path".to_owned()
                } else {
                    format!("{right_count} right full paths")
                };
                DirRowAction::CopyText {
                    label,
                    text: join_full_paths_for_copy(
                        right_root,
                        flat_rows,
                        &snap.right_present_rows,
                    ),
                }
            },
            row_action,
        );

        menu.separator();
        let copy_left_label = if snap.copy_left_count > 0 {
            format!("Copy <- ({})", snap.copy_left_count)
        } else {
            "Copy <-".to_owned()
        };
        let copy_right_label = if snap.copy_right_count > 0 {
            format!("Copy -> ({})", snap.copy_right_count)
        } else {
            "Copy ->".to_owned()
        };
        let delete_label = if snap.delete_count > 0 {
            format!("Delete ({})...", snap.delete_count)
        } else {
            "Delete...".to_owned()
        };
        add_dir_menu_item_lazy(
            menu,
            !busy && snap.copy_left_count > 0,
            &copy_left_label,
            Some("Alt+Left"),
            Some("Copy selected files from right to left (Alt+Left)"),
            Some(if busy {
                "A directory copy/delete operation is already in progress"
            } else {
                "None of the selected files exist on the right side"
            }),
            || DirRowAction::CopyToLeft(snap.selected_rows.clone()),
            row_action,
        );
        add_dir_menu_item_lazy(
            menu,
            !busy && snap.copy_right_count > 0,
            &copy_right_label,
            Some("Alt+Right"),
            Some("Copy selected files from left to right (Alt+Right)"),
            Some(if busy {
                "A directory copy/delete operation is already in progress"
            } else {
                "None of the selected files exist on the left side"
            }),
            || DirRowAction::CopyToRight(snap.selected_rows.clone()),
            row_action,
        );
        add_dir_menu_item_lazy(
            menu,
            !busy && snap.delete_count > 0,
            &delete_label,
            Some("Delete"),
            Some("Delete selected files from disk (Delete)"),
            Some(if busy {
                "A directory copy/delete operation is already in progress"
            } else {
                "Cannot delete error entries"
            }),
            || DirRowAction::DeleteRows(snap.selected_rows.clone()),
            row_action,
        );
    }

    fn show_single_context_menu(
        &self,
        menu: &mut crate::context_menu::ContextMenuUi<'_>,
        row_pos: usize,
        row_action: &mut Option<DirRowAction>,
    ) {
        let busy = self.action_rx.is_some();
        let Some(row) = self.flat_rows.get(row_pos) else {
            return;
        };
        let is_error = matches!(row.status, EntryStatus::Error(_));
        let (has_left, has_right) = self.row_side_presence(row);
        let has_real_entry = has_left || has_right;

        if row.is_dir {
            let label = if row.expanded { "Collapse" } else { "Expand" };
            add_dir_menu_item(
                menu,
                true,
                label,
                Some("Enter"),
                None,
                None,
                DirRowAction::ToggleDir(row.rel_path.clone()),
                row_action,
            );
        } else {
            let can_open = self.row_can_open_diff(row);
            add_dir_menu_item(
                menu,
                can_open,
                "Open Diff",
                Some("Enter"),
                None,
                Some("Only matching regular files can be opened in file diff"),
                DirRowAction::OpenDiff(row_pos),
                row_action,
            );
            add_dir_menu_item(
                menu,
                can_open,
                "Open in Background",
                Some("Shift+Enter"),
                None,
                Some("Only matching regular files can be opened in file diff"),
                DirRowAction::OpenBackground(vec![row_pos]),
                row_action,
            );
            let left_file = checked_child_path(&self.left_root, &row.rel_path)
                .ok()
                .filter(|p| is_openable_regular_file(p));
            let right_file = checked_child_path(&self.right_root, &row.rel_path)
                .ok()
                .filter(|p| is_openable_regular_file(p));
            let any_exists = left_file.is_some() || right_file.is_some();
            if crate::markdown_view::is_markdown_path(&row.rel_path) && any_exists {
                match (left_file, right_file) {
                    (Some(left), Some(right)) => {
                        add_dir_menu_item(
                            menu,
                            true,
                            "Preview Left Markdown",
                            None,
                            None,
                            None,
                            DirRowAction::OpenMarkdown(left),
                            row_action,
                        );
                        add_dir_menu_item(
                            menu,
                            true,
                            "Preview Right Markdown",
                            None,
                            None,
                            None,
                            DirRowAction::OpenMarkdown(right),
                            row_action,
                        );
                    }
                    (Some(path), None) | (None, Some(path)) => {
                        add_dir_menu_item(
                            menu,
                            true,
                            "Preview Markdown",
                            None,
                            None,
                            None,
                            DirRowAction::OpenMarkdown(path),
                            row_action,
                        );
                    }
                    (None, None) => {}
                }
            }
            add_dir_menu_item(
                menu,
                any_exists,
                "Open in External Editor",
                Some("Shift+Ctrl+O"),
                None,
                Some("Entry does not exist on disk"),
                DirRowAction::OpenExternal(vec![row_pos]),
                row_action,
            );
        }
        let left_dir: Vec<PathBuf> =
            existing_dir_for_row(&self.left_root, &row.rel_path, row.is_dir)
                .into_iter()
                .collect();
        let right_dir: Vec<PathBuf> =
            existing_dir_for_row(&self.right_root, &row.rel_path, row.is_dir)
                .into_iter()
                .collect();
        add_open_side_dir_menu_items_from_dirs(menu, [&left_dir, &right_dir], false, row_action);

        menu.separator();
        add_dir_menu_item(
            menu,
            has_real_entry,
            "Copy Filename",
            None,
            None,
            None,
            DirRowAction::CopyText {
                label: "filename".into(),
                text: row.name.clone(),
            },
            row_action,
        );
        add_dir_menu_item(
            menu,
            has_real_entry,
            "Copy Relative Path",
            None,
            None,
            None,
            DirRowAction::CopyText {
                label: "relative path".into(),
                text: row.rel_path.display().to_string(),
            },
            row_action,
        );
        add_dir_menu_item(
            menu,
            has_left,
            "Copy Left Full Path",
            None,
            None,
            Some("Entry does not exist on the left side"),
            DirRowAction::CopyText {
                label: "left full path".into(),
                text: crate::tree_list::full_path_for_copy(&self.left_root, &row.rel_path),
            },
            row_action,
        );
        add_dir_menu_item(
            menu,
            has_right,
            "Copy Right Full Path",
            None,
            None,
            Some("Entry does not exist on the right side"),
            DirRowAction::CopyText {
                label: "right full path".into(),
                text: crate::tree_list::full_path_for_copy(&self.right_root, &row.rel_path),
            },
            row_action,
        );

        menu.separator();
        let copy_left_disabled_tip = if busy {
            "A directory copy/delete operation is already in progress"
        } else if is_error {
            "Cannot copy an error entry"
        } else {
            "Entry does not exist on the right side"
        };
        add_dir_menu_item(
            menu,
            !busy && row_can_copy_left(row),
            "Copy <-",
            Some("Alt+Left"),
            Some("Copy entry from right to left (Alt+Left)"),
            Some(copy_left_disabled_tip),
            DirRowAction::CopyToLeft(vec![row_pos]),
            row_action,
        );

        let copy_right_disabled_tip = if busy {
            "A directory copy/delete operation is already in progress"
        } else if is_error {
            "Cannot copy an error entry"
        } else {
            "Entry does not exist on the left side"
        };
        add_dir_menu_item(
            menu,
            !busy && row_can_copy_right(row),
            "Copy ->",
            Some("Alt+Right"),
            Some("Copy entry from left to right (Alt+Right)"),
            Some(copy_right_disabled_tip),
            DirRowAction::CopyToRight(vec![row_pos]),
            row_action,
        );

        let delete_disabled_tip = if busy {
            "A directory copy/delete operation is already in progress"
        } else {
            "Cannot delete an error entry"
        };
        add_dir_menu_item(
            menu,
            !busy && row_can_delete(row),
            "Delete...",
            Some("Delete"),
            Some("Delete entry from disk (Delete)"),
            Some(delete_disabled_tip),
            DirRowAction::DeleteRows(vec![row_pos]),
            row_action,
        );
    }

    fn apply_row_action(
        &mut self,
        ctx: &egui::Context,
        action: Option<DirRowAction>,
        external_editor: &ExternalEditorConfig,
    ) -> Option<TreeOpenBatch<DirOpenAction>> {
        match action {
            Some(DirRowAction::ToggleDir(rel)) => {
                let lazy_side = lazy_one_side_side(&self.nodes, &rel);
                if !self.filter.query.trim().is_empty() && lazy_side.is_none() {
                    // Directories are auto-expanded by the active text filter, so
                    // ignore toggles on non-lazy folders rather than mutating `expanded`.
                    return None;
                }
                if self.expanded.remove(&rel) {
                    self.cancel_pending_expand(&rel);
                } else {
                    self.expanded.insert(rel.clone());
                    if let Some(is_left) = lazy_side {
                        self.start_lazy_expand(ctx, rel, is_left);
                    }
                }
                self.rebuild_flat();
                None
            }
            Some(DirRowAction::OpenDiff(idx)) => self
                .flat_rows
                .get(idx)
                .cloned()
                .and_then(|row| self.action_for_row(&row))
                .map(|item| TreeOpenBatch {
                    items: vec![item],
                    background: false,
                }),
            Some(DirRowAction::OpenBackground(indices)) => self.open_rows_background(&indices),
            Some(DirRowAction::OpenExternal(indices)) => {
                self.open_rows_external(&indices, external_editor);
                None
            }
            Some(DirRowAction::OpenMarkdown(path)) => {
                self.pending_open_markdown = Some(path);
                None
            }
            Some(DirRowAction::OpenDirectories { dirs, missing_msg }) => {
                self.set_status_message(open_directories_with_system_default(&dirs, missing_msg));
                None
            }
            Some(DirRowAction::CopyText { label, text }) => {
                ctx.copy_text(text.clone());
                self.set_status_message(if text.contains('\n') {
                    format!("Copied {label}.")
                } else {
                    format!("Copied {label}: {text}")
                });
                None
            }
            Some(DirRowAction::CopyToLeft(indices)) => {
                self.request_copy_rows(ctx, &indices, false);
                None
            }
            Some(DirRowAction::CopyToRight(indices)) => {
                self.request_copy_rows(ctx, &indices, true);
                None
            }
            Some(DirRowAction::DeleteRows(indices)) => {
                self.request_delete_rows(&indices);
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
    ) -> Option<TreeOpenBatch<DirOpenAction>> {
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
            self.multi_menu_cache = None;
        }
        let prefs_before = self.prefs();
        let popup_open =
            egui::Popup::is_any_open(ui.ctx()) || self.list.is_context_menu_open();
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
        let nav_scroll_y = {
            let rows = &self.flat_rows;
            self.list.handle_keyboard_nav(
                ui,
                !keys_active,
                rows.len(),
                row_stride,
                |i| (rows[i].rel_path.as_path(), rows[i].is_dir),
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
        if keys_active {
            if let Some(row) = self.list.selected_row.and_then(|i| self.flat_rows.get(i)) {
                let can_toggle = row.is_dir
                    && (self.filter.query.trim().is_empty()
                        || lazy_one_side_side(&self.nodes, &row.rel_path).is_some());
                if can_toggle {
                    const DIR_ARROWS: &[(Modifiers, Key, bool)] = &[
                        (Modifiers::NONE, Key::ArrowRight, true),
                        (Modifiers::NONE, Key::ArrowLeft, false),
                    ];
                    if let Some(want_expand) =
                        ui.input_mut(|i| crate::consume_exact_binding(i, DIR_ARROWS))
                    {
                        if want_expand != row.expanded {
                            row_action = Some(DirRowAction::ToggleDir(row.rel_path.clone()));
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
        if !self.list.is_context_menu_open() {
            self.multi_menu_cache = None;
        }
        self.list.sync_viewport(
            scroll_out.state.offset.y,
            scroll_out.inner_rect.height(),
            row_stride,
        );

        if let Some(click) = clicked_row {
            let rows = &self.flat_rows;
            self.list
                .handle_click(click, rows.len(), |i| (rows[i].rel_path.as_path(), rows[i].is_dir));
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
                    row_action = Some(DirRowAction::OpenBackground(selected_files));
                } else if !is_shift && selected_files.len() == 1 {
                    row_action = Some(DirRowAction::OpenDiff(selected_files[0]));
                } else if !is_shift {
                    if let Some(row) = self.list.selected_row.and_then(|i| self.flat_rows.get(i)) {
                        if row.is_dir {
                            row_action = Some(DirRowAction::ToggleDir(row.rel_path.clone()));
                        }
                    }
                }
            }
        }

        let batch = self.apply_row_action(ui.ctx(), row_action, external_editor);
        self.show_toast(ui, toast_anchor_rect, palette);
        batch
    }

    fn action_for_row(&mut self, row: &FlatDirRow) -> Option<DirOpenAction> {
        if row.is_dir {
            return None;
        }
        if let EntryStatus::Error(err) = &row.status {
            self.set_status_message(format!("Cannot open '{}': {err}", row.name));
            return None;
        }
        if row.status == EntryStatus::TypeMismatch {
            self.set_status_message(format!(
                "Cannot open '{}': left and right entry types do not match.",
                row.name
            ));
            return None;
        }
        let (left, right) = self.row_open_paths(row);
        for path in left.iter().chain(right.iter()) {
            if !is_openable_regular_file(path) {
                self.set_status_message(format!(
                    "Cannot open '{}': only regular files can be opened in file diff.",
                    row.name
                ));
                return None;
            }
        }
        Some(DirOpenAction {
            left,
            right,
            left_root: Some(self.left_root.clone()),
            right_root: Some(self.right_root.clone()),
            rel_path: row.rel_path.clone(),
        })
    }
}

impl Drop for DirDiffTab {
    fn drop(&mut self) {
        if let Some(handle) = &self.scan {
            handle.cancel.store(true, Ordering::Relaxed);
        }
        self.clear_pending_expands();
        self.cancel_delta_scans();
    }
}

fn join_full_paths_for_copy(root: &Path, flat_rows: &[FlatDirRow], indices: &[usize]) -> String {
    let cwd = root
        .is_relative()
        .then(|| std::env::current_dir().ok())
        .flatten();
    indices
        .iter()
        .map(|&i| {
            crate::tree_list::full_path_for_copy_with_cwd(
                root,
                &flat_rows[i].rel_path,
                cwd.as_deref(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn add_open_side_dir_menu_items_from_dirs(
    menu: &mut crate::context_menu::ContextMenuUi<'_>,
    side_dirs: [&[PathBuf]; 2],
    multi: bool,
    row_action: &mut Option<DirRowAction>,
) {
    const SIDE_META: [(&str, &str, &str, &str, &str, &str); 2] = [
        (
            "Open Left Directory",
            "Open Left Directories",
            "Directory does not exist on the left side",
            "Directory does not exist on the left side.",
            "None of the selected directories exist on the left side",
            "None of the selected directories exist on the left side.",
        ),
        (
            "Open Right Directory",
            "Open Right Directories",
            "Directory does not exist on the right side",
            "Directory does not exist on the right side.",
            "None of the selected directories exist on the right side",
            "None of the selected directories exist on the right side.",
        ),
    ];
    for (dirs, (singular, plural, single_tip, single_msg, multi_tip, multi_msg)) in
        side_dirs.into_iter().zip(SIDE_META)
    {
        let label = if multi {
            format_dir_count_label(singular, plural, dirs.len())
        } else {
            singular.to_owned()
        };
        let disabled_tip = if multi { multi_tip } else { single_tip };
        let missing_msg = if multi && dirs.len() > 1 {
            multi_msg
        } else {
            single_msg
        };
        add_dir_menu_item_lazy(
            menu,
            !dirs.is_empty(),
            &label,
            None,
            None,
            Some(disabled_tip),
            || DirRowAction::OpenDirectories {
                dirs: dirs.to_vec(),
                missing_msg,
            },
            row_action,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn add_dir_menu_item(
    menu: &mut crate::context_menu::ContextMenuUi<'_>,
    enabled: bool,
    label: &str,
    shortcut: Option<&str>,
    hover: Option<&str>,
    disabled_tip: Option<&str>,
    action: DirRowAction,
    row_action: &mut Option<DirRowAction>,
) {
    add_dir_menu_item_lazy(
        menu,
        enabled,
        label,
        shortcut,
        hover,
        disabled_tip,
        || action,
        row_action,
    );
}

#[allow(clippy::too_many_arguments)]
fn add_dir_menu_item_lazy(
    menu: &mut crate::context_menu::ContextMenuUi<'_>,
    enabled: bool,
    label: &str,
    shortcut: Option<&str>,
    hover: Option<&str>,
    disabled_tip: Option<&str>,
    make_action: impl FnOnce() -> DirRowAction,
    row_action: &mut Option<DirRowAction>,
) {
    let mut btn = Button::new(label);
    if let Some(sc) = shortcut {
        btn = btn.shortcut_text(sc);
    }
    if menu.add_button(enabled, btn, hover, disabled_tip) {
        *row_action = Some(make_action());
    }
}

fn row_can_copy_left(row: &FlatDirRow) -> bool {
    !matches!(row.status, EntryStatus::LeftOnly | EntryStatus::Error(_))
}

fn row_can_copy_right(row: &FlatDirRow) -> bool {
    !matches!(row.status, EntryStatus::RightOnly | EntryStatus::Error(_))
}

fn row_can_copy_left_in_batch(row: &FlatDirRow, is_multi: bool) -> bool {
    row_can_copy_left(row) && !(is_multi && matches!(row.status, EntryStatus::Same))
}

fn row_can_copy_right_in_batch(row: &FlatDirRow, is_multi: bool) -> bool {
    row_can_copy_right(row) && !(is_multi && matches!(row.status, EntryStatus::Same))
}

fn row_can_delete(row: &FlatDirRow) -> bool {
    !matches!(row.status, EntryStatus::Error(_))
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
    use crate::dir_diff::populate_one_side_children;

    fn wait_for_scan(ctx: &egui::Context, tab: &mut DirDiffTab) {
        for _ in 0..80 {
            tab.poll_scan(ctx);
            if tab.action_rx.is_none() && tab.scan.is_none() && tab.pending_expands.is_empty() {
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
        tab.set_selected_row(Some(left_only_idx));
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
        tab.set_selected_row(Some(type_idx));
        tab.request_copy(&ctx, true);
        assert!(tab.has_modal_open());
        match &tab.pending_confirm {
            Some(DirConfirmAction::CopyOverwrite { items, .. }) => {
                assert_eq!(items.len(), 1);
                assert!(!items[0].src_is_dir);
                assert!(items[0].dst_is_dir);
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
        tab.set_selected_row(Some(mod_idx));
        tab.request_delete();
        match &tab.pending_confirm {
            Some(DirConfirmAction::Delete { items, .. }) => {
                assert_eq!(items.len(), 1);
                assert!(items[0].left.is_some());
                assert!(items[0].right.is_some());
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
        tab.set_selected_row(Some(0));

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
    ) -> (egui::FullOutput, Option<TreeOpenBatch<DirOpenAction>>) {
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

    fn click_dir_tab_with_mods(
        ctx: &egui::Context,
        tab: &mut DirDiffTab,
        prefs: &mut DirDiffSettings,
        file_filters: &mut [FileFilterRule],
        pos: egui::Pos2,
        button: egui::PointerButton,
        modifiers: Modifiers,
    ) -> (egui::FullOutput, Option<TreeOpenBatch<DirOpenAction>>) {
        use crate::tree_list::test_support::pointer_button_input_with_mods;
        let _ = pump_dir_tab(
            ctx,
            tab,
            prefs,
            file_filters,
            true,
            pointer_button_input_with_mods(pos, button, true, modifiers),
        );
        pump_dir_tab(
            ctx,
            tab,
            prefs,
            file_filters,
            true,
            pointer_button_input_with_mods(pos, button, false, modifiers),
        )
    }

    fn click_dir_tab(
        ctx: &egui::Context,
        tab: &mut DirDiffTab,
        prefs: &mut DirDiffSettings,
        file_filters: &mut [FileFilterRule],
        pos: egui::Pos2,
        button: egui::PointerButton,
    ) -> (egui::FullOutput, Option<TreeOpenBatch<DirOpenAction>>) {
        click_dir_tab_with_mods(
            ctx,
            tab,
            prefs,
            file_filters,
            pos,
            button,
            Modifiers::NONE,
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
        let batch = opened.unwrap();
        assert!(!batch.background);
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].rel_path, PathBuf::from("both.txt"));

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
        // [0: Open Diff, 1: Open in Background, 2: Open in External Editor,
        //  3: Open Left Directory, 4: Open Right Directory, 5: Copy Filename,
        //  6: Copy Relative Path, 7: Copy Left Full Path, 8: Copy ->, 9: Delete...]
        // (Copy Right Full Path & Copy <- disabled).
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
        for _ in 0..7 {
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
        let batch = opened.expect("Enter after ArrowDown should open the newly selected row");
        assert!(!batch.background);
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].rel_path, PathBuf::from("z_other.txt"));
    }

    #[test]
    fn multi_select_background_open_and_batch_copy_delete_confirmations() {
        use crate::tree_list::test_support::{copied_texts, find_text_center, key_input};

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::create_dir_all(left.path().join("sub")).unwrap();
        fs::create_dir_all(right.path().join("sub")).unwrap();
        fs::write(left.path().join("sub/a.txt"), "left-a").unwrap();
        fs::write(right.path().join("sub/a.txt"), "right-a").unwrap();
        fs::write(left.path().join("sub/b_left.txt"), "left-b").unwrap();
        fs::write(left.path().join("c_left.txt"), "left-c").unwrap();
        fs::write(left.path().join("d_mod.txt"), "left-d").unwrap();
        fs::write(right.path().join("d_mod.txt"), "right-d").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut prefs = DirDiffSettings::default();
        let mut file_filters = Vec::new();
        let mut tab = DirDiffTab::new(
            &ctx,
            101,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &file_filters,
        );
        wait_for_scan(&ctx, &mut tab);

        // Flat rows include `sub/` (dir) and the 4 files.
        let dir_idx = tab.flat_rows.iter().position(|r| r.is_dir).unwrap();
        let a_idx = tab.flat_rows.iter().position(|r| r.name == "a.txt").unwrap();

        // Shift+Enter on a single selected file opens it in the background.
        tab.set_selected_row(Some(a_idx));
        let (_, batch) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::Enter, Modifiers::SHIFT),
        );
        let batch = batch.expect("Shift+Enter should open single file in background");
        assert!(batch.background);
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].rel_path, PathBuf::from("sub/a.txt"));

        // Context menu "Open in Background" opens a single file in background.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let a_pos = find_text_center(&frame.shapes, &|t| t == "a.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            a_pos,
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
        let bg_pos = find_text_center(&menu_out.shapes, &|t| t == "Open in Background")
            .expect("Open in Background context item should be visible");
        let (_, bg_batch) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            bg_pos,
            egui::PointerButton::Primary,
        );
        let bg_batch = bg_batch.expect("Open in Background should return background batch");
        assert!(bg_batch.background);
        assert_eq!(bg_batch.items.len(), 1);
        assert_eq!(bg_batch.items[0].rel_path, PathBuf::from("sub/a.txt"));

        // Ctrl+A selects all 4 files and excludes the `sub/` directory.
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::A, Modifiers::COMMAND),
        );
        assert_eq!(tab.list.selected_file_count(), 4);
        assert!(!tab.list.is_file_selected(dir_idx));

        // Enter on multi-selected files opens all 4 in background.
        let (_, all_batch) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::Enter, Modifiers::NONE),
        );
        let all_batch = all_batch.expect("Enter on multi-select should open background tabs");
        assert!(all_batch.background);
        assert_eq!(all_batch.items.len(), 4);

        // Right-clicking a selected file preserves multi-selection, shows eligible counts on
        // every multi-select item (4 on left, 2 on right), and copies all filenames.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        assert!(
            find_text_center(&frame.shapes, &|t| t == "4 selected").is_some(),
            "toolbar should display multi-selection count"
        );
        let d_pos = find_text_center(&frame.shapes, &|t| t == "d_mod.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            d_pos,
            egui::PointerButton::Secondary,
        );
        assert_eq!(tab.list.selected_file_count(), 4);
        let (menu_out, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        for expected in [
            "Open in Background (4 files)",
            "Open in External Editor (6 files)",
            "Open Left Directories (2)",
            "Open Right Directories (2)",
            "Copy Filenames (4)",
            "Copy Relative Paths (4)",
            "Copy Left Full Paths (4)",
            "Copy Right Full Paths (2)",
            "Copy <- (2)",
            "Copy -> (4)",
            "Delete (4)...",
        ] {
            assert!(
                find_text_center(&menu_out.shapes, &|t| t == expected).is_some(),
                "expected multi-select dir menu item {expected:?}"
            );
        }
        let copy_names_pos = find_text_center(&menu_out.shapes, &|t| t == "Copy Filenames (4)")
            .expect("Copy Filenames (4) should be visible");
        let (copy_out, _) = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            copy_names_pos,
            egui::PointerButton::Primary,
        );
        assert_eq!(
            copied_texts(&copy_out),
            vec!["a.txt\nb_left.txt\nc_left.txt\nd_mod.txt".to_owned()]
        );

        // Batch Copy -> when destinations exist opens CopyOverwrite confirmation.
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::ArrowRight, Modifiers::ALT),
        );
        match &tab.pending_confirm {
            Some(DirConfirmAction::CopyOverwrite {
                to_right,
                items,
                focus_cancel,
            }) => {
                assert!(*to_right);
                assert!(*focus_cancel);
                assert_eq!(items.len(), 4);
                assert_eq!(items.iter().filter(|it| it.dst_exists).count(), 2);
            }
            _ => panic!("expected batch CopyOverwrite confirmation"),
        }
        tab.pending_confirm = None;

        // Batch Delete opens Delete confirmation for all 4 selected files.
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::Delete, Modifiers::NONE),
        );
        match &tab.pending_confirm {
            Some(DirConfirmAction::Delete {
                items,
                focus_cancel,
            }) => {
                assert!(*focus_cancel);
                assert_eq!(items.len(), 4);
            }
            _ => panic!("expected batch Delete confirmation"),
        }
        tab.pending_confirm = None;

        // Selecting only the two LeftOnly files (via Click + Ctrl+Click) and copying right
        // executes immediately without overwrite confirmation and copies both files.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let b_pos = find_text_center(&frame.shapes, &|t| t == "b_left.txt").unwrap();
        let c_pos = find_text_center(&frame.shapes, &|t| t == "c_left.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            b_pos,
            egui::PointerButton::Primary,
        );
        let _ = click_dir_tab_with_mods(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            c_pos,
            egui::PointerButton::Primary,
            Modifiers::COMMAND,
        );
        assert_eq!(tab.list.selected_file_count(), 2);
        tab.request_copy(&ctx, true);
        assert!(!tab.has_modal_open());
        wait_for_scan(&ctx, &mut tab);
        assert_eq!(
            fs::read_to_string(right.path().join("sub/b_left.txt")).unwrap(),
            "left-b"
        );
        assert_eq!(
            fs::read_to_string(right.path().join("c_left.txt")).unwrap(),
            "left-c"
        );

        // Deselecting the focused file via Ctrl+Click prevents Shift+Ctrl+O from acting on it.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let a_pos = find_text_center(&frame.shapes, &|t| t == "a.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            a_pos,
            egui::PointerButton::Primary,
        );
        let _ = click_dir_tab_with_mods(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            a_pos,
            egui::PointerButton::Primary,
            Modifiers::COMMAND,
        );
        assert_eq!(tab.list.selected_file_count(), 0);
        tab.status_message = None;
        tab.open_selected_external(&ExternalEditorConfig {
            use_default_system_editor: false,
            command: "/nonexistent/editor".into(),
        });
        assert!(
            tab.status_message.is_none(),
            "Shift+Ctrl+O must not act on an explicitly deselected file"
        );
    }

    #[test]
    fn batch_type_mismatch_modals_warn_about_directories_and_skip_error_rows() {
        use crate::tree_list::test_support::find_text_center;

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("a.txt"), "l-a").unwrap();
        fs::write(right.path().join("a.txt"), "r-a").unwrap();
        // TypeMismatch: regular file on left vs directory on right.
        fs::write(left.path().join("mismatch"), "file-on-left").unwrap();
        fs::create_dir_all(right.path().join("mismatch")).unwrap();
        fs::write(right.path().join("mismatch/inner.txt"), "secret").unwrap();
        fs::write(left.path().join("err.txt"), "err-file").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut tab = DirDiffTab::new(
            &ctx,
            102,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);

        // Simulate an EntryStatus::Error row for `err.txt` (e.g. unreadable regular file).
        let err_idx = tab
            .flat_rows
            .iter()
            .position(|r| r.name == "err.txt")
            .unwrap();
        tab.flat_rows[err_idx].status = EntryStatus::Error("permission denied".into());
        let a_idx = tab.flat_rows.iter().position(|r| r.name == "a.txt").unwrap();
        let mm_idx = tab
            .flat_rows
            .iter()
            .position(|r| r.name == "mismatch")
            .unwrap();

        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);

        let render_modal = |tab: &mut DirDiffTab| {
            // Run two frames so `egui::Window` finishes its initial sizing pass before painting.
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                tab.show_modal(ctx, &palette);
            });
            ctx.run(egui::RawInput::default(), |ctx| {
                tab.show_modal(ctx, &palette);
            })
        };

        // Batch Copy -> skips the Error row and warns about recursive directory deletion.
        tab.request_copy_rows(&ctx, &[a_idx, mm_idx, err_idx], true);
        match &tab.pending_confirm {
            Some(DirConfirmAction::CopyOverwrite { items, .. }) => {
                assert_eq!(items.len(), 2, "Error row must be excluded from batch copy");
            }
            _ => panic!("expected batch CopyOverwrite confirmation"),
        }
        let copy_out = render_modal(&mut tab);
        assert!(
            find_text_center(&copy_out.shapes, &|t| t.contains("directory contents")).is_some(),
            "batch overwrite modal must warn when a destination is a directory"
        );
        assert!(
            find_text_center(&copy_out.shapes, &|t| t.contains("mismatch (directory)")).is_some(),
            "batch overwrite preview must annotate directory entries"
        );
        tab.pending_confirm = None;

        // Batch Delete skips the Error row and warns about recursive directory deletion.
        tab.request_delete_rows(&[a_idx, mm_idx, err_idx]);
        match &tab.pending_confirm {
            Some(DirConfirmAction::Delete { items, .. }) => {
                assert_eq!(items.len(), 2, "Error row must be excluded from batch delete");
            }
            _ => panic!("expected batch Delete confirmation"),
        }
        let del_out = render_modal(&mut tab);
        assert!(
            find_text_center(&del_out.shapes, &|t| t.contains("directory contents")).is_some(),
            "batch delete modal must warn when any selected entry is a directory"
        );
        assert!(
            find_text_center(&del_out.shapes, &|t| t.contains("mismatch (directory)")).is_some(),
            "batch delete preview must annotate directory entries"
        );
    }

    #[test]
    fn context_menu_open_left_and_right_directory_handles_files_dirs_and_multi_select() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use crate::tree_list::test_support::{find_text_center, key_input};

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let left_shared = left.path().join("shared");
        let right_shared = right.path().join("shared");
        let left_only_dir = left.path().join("left_only");
        fs::create_dir_all(&left_shared).unwrap();
        fs::create_dir_all(&right_shared).unwrap();
        fs::create_dir_all(&left_only_dir).unwrap();
        fs::write(left_shared.join("a.txt"), "la").unwrap();
        fs::write(right_shared.join("a.txt"), "ra").unwrap();
        fs::write(left_shared.join("b.txt"), "lb").unwrap();
        fs::write(right_shared.join("b.txt"), "rb").unwrap();
        fs::write(left_only_dir.join("x.txt"), "lx").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut prefs = DirDiffSettings::default();
        let mut file_filters = Vec::new();
        let mut tab = DirDiffTab::new(
            &ctx,
            103,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &file_filters,
        );
        wait_for_scan(&ctx, &mut tab);

        // Expand `left_only` so both the one-sided directory and its child file are visible.
        let left_only_rel = PathBuf::from("left_only");
        populate_one_side_children(
            &mut tab.nodes,
            &left_only_rel,
            &tab.left_root,
            &tab.right_root,
            &tab.options.file_filters,
        );
        tab.expanded.insert(left_only_rel);
        tab.rebuild_flat();

        let opened: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
        let opened_rec = Rc::clone(&opened);
        let _guard = crate::external_editor::install_system_default_test_hook(move |p| {
            opened_rec.borrow_mut().push(p.to_path_buf());
            Ok(())
        });

        // 1. Directory row `shared/` opens left/shared or right/shared.
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let shared_pos = find_text_center(&frame.shapes, &|t| t == "shared/").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            shared_pos,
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
        let open_left = find_text_center(&menu_out.shapes, &|t| t == "Open Left Directory")
            .expect("directory row should show Open Left Directory");
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_left,
            egui::PointerButton::Primary,
        );
        assert_eq!(*opened.borrow(), vec![left_shared.clone()]);

        opened.borrow_mut().clear();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            shared_pos,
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
        let open_right = find_text_center(&menu_out.shapes, &|t| t == "Open Right Directory")
            .expect("directory row should show Open Right Directory");
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_right,
            egui::PointerButton::Primary,
        );
        assert_eq!(*opened.borrow(), vec![right_shared.clone()]);

        // 2. One-sided directory `left_only/`: Open Left Directory works, Open Right Directory is disabled.
        opened.borrow_mut().clear();
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let left_only_pos = find_text_center(&frame.shapes, &|t| t == "left_only/").unwrap();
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
        let open_right = find_text_center(&menu_out.shapes, &|t| t == "Open Right Directory")
            .expect("disabled Open Right Directory should be rendered");
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_right,
            egui::PointerButton::Primary,
        );
        assert!(opened.borrow().is_empty());
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::Escape, Modifiers::NONE),
        );
        assert!(!tab.list.is_context_menu_open());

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
        let open_left = find_text_center(&menu_out.shapes, &|t| t == "Open Left Directory").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_left,
            egui::PointerButton::Primary,
        );
        assert_eq!(*opened.borrow(), vec![left_only_dir.clone()]);

        // 3. File row `left_only/x.txt`: Open Left Directory opens `left/left_only`, Open Right Directory is disabled.
        opened.borrow_mut().clear();
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let x_pos = find_text_center(&frame.shapes, &|t| t == "x.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            x_pos,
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
        let open_right = find_text_center(&menu_out.shapes, &|t| t == "Open Right Directory")
            .expect("disabled Open Right Directory should be rendered for one-sided file");
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_right,
            egui::PointerButton::Primary,
        );
        assert!(opened.borrow().is_empty());
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::Escape, Modifiers::NONE),
        );
        assert!(!tab.list.is_context_menu_open());

        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            x_pos,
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
        let open_left = find_text_center(&menu_out.shapes, &|t| t == "Open Left Directory").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_left,
            egui::PointerButton::Primary,
        );
        assert_eq!(*opened.borrow(), vec![left_only_dir.clone()]);

        // 4. Multi-select all 3 files (`left_only/x.txt`, `shared/a.txt`, `shared/b.txt`):
        // Left has 2 unique existing dirs (`left_only`, `shared`); Right has 1 (`shared`).
        opened.borrow_mut().clear();
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            key_input(Key::A, Modifiers::COMMAND),
        );
        assert_eq!(tab.list.selected_file_count(), 3);
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let a_pos = find_text_center(&frame.shapes, &|t| t == "a.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            a_pos,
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
        let open_left_multi =
            find_text_center(&menu_out.shapes, &|t| t == "Open Left Directories (2)")
                .expect("multi-select should show Open Left Directories (2)");
        assert!(
            find_text_center(&menu_out.shapes, &|t| t == "Open Right Directory").is_some(),
            "multi-select with 1 existing right dir should show singular Open Right Directory"
        );
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_left_multi,
            egui::PointerButton::Primary,
        );
        assert_eq!(*opened.borrow(), vec![left_only_dir, left_shared]);

        opened.borrow_mut().clear();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            a_pos,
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
        let open_right_single =
            find_text_center(&menu_out.shapes, &|t| t == "Open Right Directory").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            open_right_single,
            egui::PointerButton::Primary,
        );
        assert_eq!(*opened.borrow(), vec![right_shared]);
    }

    #[test]
    fn async_line_deltas_render_inline_and_update_on_lazy_expand_and_swap() {
        use crate::tree_list::test_support::{find_text_center, find_text_rect};

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("same.txt"), "same\n").unwrap();
        fs::write(right.path().join("same.txt"), "same\n").unwrap();
        fs::write(left.path().join("mod.txt"), "a\nb\nc\n").unwrap();
        fs::write(right.path().join("mod.txt"), "a\nb1\nb2\nc\n").unwrap();
        fs::write(left.path().join("bin.dat"), b"\x00\x01").unwrap();
        fs::write(right.path().join("bin.dat"), b"\x00\x02").unwrap();
        fs::create_dir_all(left.path().join("only_left")).unwrap();
        fs::write(left.path().join("only_left/item.txt"), "l1\nl2\n").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut prefs = DirDiffSettings {
            show_same: true,
            ..DirDiffSettings::default()
        };
        let mut file_filters = Vec::new();
        let mut tab = DirDiffTab::new(
            &ctx,
            104,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &file_filters,
        );
        wait_for_scan(&ctx, &mut tab);

        let wait_deltas = |tab: &mut DirDiffTab,
                           prefs: &mut DirDiffSettings,
                           filters: &mut Vec<FileFilterRule>| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !tab.pending_expands.is_empty() || !tab.delta_scans.is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for dir line deltas"
                );
                let _ = pump_dir_tab(&ctx, tab, prefs, filters, true, egui::RawInput::default());
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        wait_deltas(&mut tab, &mut prefs, &mut file_filters);

        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        let mod_rect = find_text_rect(&frame.shapes, &|t| t == "mod.txt")
            .expect("mod.txt label should be rendered");
        let delta_rect = find_text_rect(&frame.shapes, &|t| t == "(+2, -1)")
            .expect("inline (+2, -1) delta should be rendered");
        assert!(
            delta_rect.min.x >= mod_rect.max.x && (delta_rect.center().y - mod_rect.center().y).abs() < 4.0,
            "delta {delta_rect:?} should appear inline to the right of filename {mod_rect:?}"
        );
        assert!(
            find_text_center(&frame.shapes, &|t| t == "(binary)").is_some(),
            "binary file should display (binary) inline"
        );
        assert!(
            !tab.line_deltas.contains_key(std::path::Path::new("same.txt")),
            "Same file must not have a line delta"
        );

        // Verify green added and red removed colors in the painted delta galley.
        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let mut saw_colored_delta = false;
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
                    saw_colored_delta = true;
                }
            }
        }
        assert!(saw_colored_delta);

        // Expanding lazy one-sided dir triggers async line delta for `only_left/item.txt`.
        let only_left_pos = find_text_center(&frame.shapes, &|t| t == "only_left/").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            only_left_pos,
            egui::PointerButton::Primary,
        );
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            crate::tree_list::test_support::key_input(Key::Enter, Modifiers::NONE),
        );
        wait_deltas(&mut tab, &mut prefs, &mut file_filters);
        let (expanded_frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        assert!(
            find_text_center(&expanded_frame.shapes, &|t| t == "(+0, -2)").is_some(),
            "expanded LeftOnly file should show (+0, -2)"
        );

        // Swapping roots reverses (+2, -1) into (+1, -2).
        tab.swap_roots(&ctx);
        wait_for_scan(&ctx, &mut tab);
        wait_deltas(&mut tab, &mut prefs, &mut file_filters);
        let (swapped_frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut file_filters,
            true,
            egui::RawInput::default(),
        );
        assert!(
            find_text_center(&swapped_frame.shapes, &|t| t == "(+1, -2)").is_some(),
            "swapping left and right roots should recompute delta as (+1, -2)"
        );
    }

    #[test]
    fn filters_menu_stays_open_while_toggling_several_filters() {
        use crate::tree_list::test_support::find_text_center;

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("a.txt"), "left").unwrap();
        fs::write(right.path().join("a.txt"), "right").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut prefs = DirDiffSettings::default();
        let mut filters: Vec<FileFilterRule> = ["Objects", "Backups"]
            .into_iter()
            .zip(["*.o", "*.bak"])
            .map(|(name, pattern)| FileFilterRule {
                active: false,
                name: name.into(),
                pattern: pattern.into(),
            })
            .collect();
        let mut tab = DirDiffTab::new(
            &ctx,
            90,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &filters,
        );
        wait_for_scan(&ctx, &mut tab);

        // Locate each label on a fresh frame, since toggling a filter rescans the tree
        // and changes the button's count.
        let mut click_label = |label: &str| {
            let idle = egui::RawInput::default();
            let _ = pump_dir_tab(&ctx, &mut tab, &mut prefs, &mut filters, true, idle.clone());
            let (frame, _) = pump_dir_tab(&ctx, &mut tab, &mut prefs, &mut filters, true, idle);
            let pos = find_text_center(&frame.shapes, &|t| t == label)
                .unwrap_or_else(|| panic!("{label:?} should be visible"));
            let primary = egui::PointerButton::Primary;
            let _ = click_dir_tab(&ctx, &mut tab, &mut prefs, &mut filters, pos, primary);
            wait_for_scan(&ctx, &mut tab);
            filters.iter().map(|rule| rule.active).collect::<Vec<_>>()
        };

        assert_eq!(click_label("Filters"), [false, false]);
        assert_eq!(click_label("Objects"), [true, false]);
        assert_eq!(click_label("Backups"), [true, true], "menu should still be open");
    }

    #[test]
    fn right_click_context_menu_does_not_steal_focus_back_to_tree() {
        use crate::tree_list::test_support::find_text_center;

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("a.txt"), "l").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut prefs = DirDiffSettings::default();
        let mut filters = Vec::new();
        let mut tab = DirDiffTab::new(
            &ctx,
            105,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &filters,
        );
        wait_for_scan(&ctx, &mut tab);

        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            true,
            egui::RawInput::default(),
        );
        let pos = find_text_center(&frame.shapes, &|t| t == "a.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            pos,
            egui::PointerButton::Secondary,
        );
        assert!(tab.list.is_context_menu_open());
        let tree_focus_id = tab.id.with("tree_focus");
        assert!(!ctx.memory(|m| m.has_focus(tree_focus_id)));
    }

    #[test]
    fn multi_context_menu_caches_snapshot_until_closed() {
        use crate::tree_list::test_support::{find_text_center, key_input};

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("a.txt"), "la").unwrap();
        fs::write(left.path().join("b.txt"), "lb").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut prefs = DirDiffSettings::default();
        let mut filters = Vec::new();
        let mut tab = DirDiffTab::new(
            &ctx,
            106,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &filters,
        );
        wait_for_scan(&ctx, &mut tab);

        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            true,
            key_input(Key::A, Modifiers::COMMAND),
        );
        let (frame, _) = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            true,
            egui::RawInput::default(),
        );
        let pos = find_text_center(&frame.shapes, &|t| t == "a.txt").unwrap();
        let _ = click_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            pos,
            egui::PointerButton::Secondary,
        );
        let initial_key = tab
            .multi_menu_cache
            .as_ref()
            .expect("multi-menu snapshot should be cached while open")
            .key;
        assert_eq!(tab.multi_menu_cache.as_ref().unwrap().openable_count, 2);

        // Removing a file on disk while the menu stays open keeps the cached snapshot
        // active instead of re-statting every selected file on subsequent frames.
        fs::remove_file(left.path().join("b.txt")).unwrap();
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            true,
            egui::RawInput::default(),
        );
        let cached = tab.multi_menu_cache.as_ref().unwrap();
        assert_eq!(cached.key, initial_key);
        assert_eq!(cached.openable_count, 2);

        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            true,
            key_input(Key::Escape, Modifiers::NONE),
        );
        assert!(!tab.list.is_context_menu_open());
        assert!(tab.multi_menu_cache.is_none());
    }

    #[test]
    fn active_scan_and_action_do_not_request_zero_delay_repaint() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut prefs = DirDiffSettings::default();
        let mut filters = Vec::new();
        let mut tab = DirDiffTab::new(
            &ctx,
            107,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &filters,
        );
        wait_for_scan(&ctx, &mut tab);

        let (_scan_tx, scan_rx) = mpsc::channel();
        tab.scan = Some(DirScanHandle {
            rx: scan_rx,
            scanned: Arc::new(std::sync::atomic::AtomicUsize::new(3)),
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        let mut last = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            true,
            egui::RawInput::default(),
        )
        .0;
        for _ in 0..3 {
            last = pump_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut filters,
                true,
                egui::RawInput::default(),
            )
            .0;
        }
        assert!(
            !last
                .viewport_output
                .values()
                .any(|v| v.repaint_delay.is_zero()),
            "scanning toolbar should rely on throttled repaint instead of spinning every frame"
        );

        tab.scan = None;
        let _action_tx = tab.start_test_in_flight_action();
        for _ in 0..3 {
            last = pump_dir_tab(
                &ctx,
                &mut tab,
                &mut prefs,
                &mut filters,
                true,
                egui::RawInput::default(),
            )
            .0;
        }
        assert!(
            !last
                .viewport_output
                .values()
                .any(|v| v.repaint_delay.is_zero()),
            "in-flight action indicator should not request immediate per-frame repaints"
        );
    }

    #[test]
    fn async_lazy_expand_updates_counts_and_drops_stale_results_on_swap() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::create_dir_all(left.path().join("only_left")).unwrap();
        fs::write(left.path().join("only_left/one.txt"), "1").unwrap();
        fs::write(left.path().join("only_left/two.txt"), "2").unwrap();

        let ctx = egui::Context::default();
        let mut tab = DirDiffTab::new(
            &ctx,
            108,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);
        assert_eq!(tab.counts.left_only, 1);

        let (tx, rx) = mpsc::channel();
        tab.pending_expands.insert(PathBuf::from("only_left"));
        tab.expand_rxs.push(PendingDirExpand {
            rel_path: PathBuf::from("only_left"),
            cancel: Arc::new(AtomicBool::new(false)),
            rx,
        });
        tab.swap_roots(&ctx);
        assert_eq!(tab.counts.same, 0);
        assert_eq!(tab.counts.modified, 0);
        assert_eq!(tab.counts.left_only, 0);
        assert_eq!(tab.counts.right_only, 0);
        assert_eq!(tab.counts.errors, 0);
        assert!(tab.pending_expands.is_empty());
        assert!(tab.expand_rxs.is_empty());
        assert!(tx
            .send(DirExpandResult {
                rel_path: PathBuf::from("only_left"),
                result: Ok(Vec::new()),
            })
            .is_err());

        wait_for_scan(&ctx, &mut tab);
        assert_eq!(tab.counts.right_only, 1);

        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let _ = tab.apply_row_action(
            &ctx,
            Some(DirRowAction::ToggleDir(PathBuf::from("only_left"))),
            &ext,
        );
        assert!(tab.pending_expands.contains(Path::new("only_left")));
        wait_for_scan(&ctx, &mut tab);
        assert_eq!(tab.counts.right_only, 2);
        assert!(tab
            .flat_rows
            .iter()
            .any(|r| r.rel_path == Path::new("only_left/one.txt")));
    }

    #[test]
    fn copy_cancelling_in_flight_scan_reschedules_scan_even_on_failure() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let src = left.path().join("a.txt");
        let dst = right.path().join("a.txt");
        fs::write(&src, "from_left").unwrap();
        fs::write(&dst, "already_there").unwrap();

        let ctx = egui::Context::default();
        let mut tab = DirDiffTab::new(
            &ctx,
            109,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &DirDiffSettings::default(),
            &[],
        );
        wait_for_scan(&ctx, &mut tab);

        let (_scan_tx, scan_rx) = mpsc::channel();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tab.scan = Some(DirScanHandle {
            rx: scan_rx,
            scanned: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            cancel: Arc::clone(&cancel),
        });
        tab.execute_copy_items(
            &ctx,
            true,
            vec![DirCopyItem {
                rel_path: PathBuf::from("a.txt"),
                src,
                dst: dst.clone(),
                src_is_dir: false,
                dst_exists: false,
                dst_is_dir: false,
            }],
        );
        assert!(cancel.load(Ordering::Relaxed));
        assert!(tab.pending_rescan);
        assert!(tab.scan.is_none());

        for _ in 0..200 {
            tab.poll_action(&ctx);
            if !tab.is_mutating() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!tab.is_mutating());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "already_there");
        assert!(tab
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("Destination changed on disk")));
        assert!(tab.scan.is_some());
        wait_for_scan(&ctx, &mut tab);
    }

    #[test]
    fn filter_active_ignores_non_lazy_dir_toggle_and_keeps_lazy_expand_working() {
        use crate::tree_list::test_support::key_input;

        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::create_dir_all(left.path().join("sub")).unwrap();
        fs::create_dir_all(right.path().join("sub")).unwrap();
        fs::write(left.path().join("sub/needle.txt"), "l").unwrap();
        fs::write(right.path().join("sub/needle.txt"), "r").unwrap();
        fs::create_dir_all(left.path().join("lazy_needle")).unwrap();
        fs::write(left.path().join("lazy_needle/child.txt"), "c").unwrap();

        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let mut prefs = DirDiffSettings::default();
        let mut filters = Vec::new();
        let mut tab = DirDiffTab::new(
            &ctx,
            110,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &filters,
        );
        wait_for_scan(&ctx, &mut tab);

        tab.expanded.clear();
        tab.filter.query = "needle".into();
        tab.rebuild_flat();

        let sub_idx = tab
            .flat_rows
            .iter()
            .position(|r| r.rel_path == Path::new("sub"))
            .unwrap();
        assert!(tab.flat_rows[sub_idx].expanded);
        tab.set_selected_row(Some(sub_idx));
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            true,
            key_input(Key::ArrowLeft, Modifiers::NONE),
        );
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let _ = tab.apply_row_action(
            &ctx,
            Some(DirRowAction::ToggleDir(PathBuf::from("sub"))),
            &ext,
        );
        assert!(!tab.expanded.contains(Path::new("sub")));

        let lazy_idx = tab
            .flat_rows
            .iter()
            .position(|r| r.rel_path == Path::new("lazy_needle"))
            .unwrap();
        tab.set_selected_row(Some(lazy_idx));
        let _ = pump_dir_tab(
            &ctx,
            &mut tab,
            &mut prefs,
            &mut filters,
            true,
            key_input(Key::ArrowRight, Modifiers::NONE),
        );
        assert!(tab.expanded.contains(Path::new("lazy_needle")));
        wait_for_scan(&ctx, &mut tab);
        assert!(lazy_one_side_side(&tab.nodes, Path::new("lazy_needle")).is_none());
    }

    #[test]
    fn retain_valid_expanded_keeps_nested_paths_under_unloaded_lazy_ancestors() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::create_dir_all(left.path().join("a/b/c")).unwrap();
        fs::create_dir_all(left.path().join("loaded")).unwrap();
        let mut nodes = crate::dir_diff::compare_dirs_sync(
            left.path(),
            right.path(),
            DirCompareOptions::default(),
        );
        crate::dir_diff::populate_one_side_children(
            &mut nodes,
            Path::new("loaded"),
            left.path(),
            right.path(),
            &CompiledFileFilters::default(),
        );
        let mut expanded: HashSet<PathBuf> = [
            PathBuf::from("a"),
            PathBuf::from("a/b"),
            PathBuf::from("a/b/c"),
            PathBuf::from("loaded"),
            PathBuf::from("loaded/gone"),
            PathBuf::from("missing"),
        ]
        .into_iter()
        .collect();
        retain_valid_expanded(&nodes, &mut expanded);
        assert!(expanded.contains(Path::new("a")));
        assert!(expanded.contains(Path::new("a/b")));
        assert!(expanded.contains(Path::new("a/b/c")));
        assert!(expanded.contains(Path::new("loaded")));
        assert!(!expanded.contains(Path::new("loaded/gone")));
        assert!(!expanded.contains(Path::new("missing")));

        // Verify `reset_line_deltas` called after `restart_pending_lazy_expands` in
        // `poll_scan` does not cancel or drop the freshly queued lazy expand.
        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let prefs = DirDiffSettings::default();
        let filters = Vec::new();
        let mut tab = DirDiffTab::new(
            &ctx,
            111,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &filters,
        );
        wait_for_scan(&ctx, &mut tab);
        tab.expanded.insert(PathBuf::from("a"));
        tab.restart_pending_lazy_expands(&ctx);
        tab.reset_line_deltas();
        assert!(tab.pending_expands.contains(Path::new("a")));
        assert!(tab
            .expand_rxs
            .iter()
            .any(|p| p.rel_path == Path::new("a") && !p.cancel.load(Ordering::Relaxed)));
    }

    #[test]
    fn dir_toolbar_summary_wraps_and_toast_never_overlaps_controls() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(left.path().join("a.txt"), "one\n").unwrap();
        fs::write(right.path().join("a.txt"), "two\n").unwrap();
        fs::write(left.path().join("b.txt"), "three\n").unwrap();
        fs::write(right.path().join("b.txt"), "four\n").unwrap();

        let ctx = egui::Context::default();
        let prefs = DirDiffSettings::default();
        let mut filters = Vec::new();
        let palette = Palette::for_theme(crate::theme::ThemeId::Light);
        let mut tab = DirDiffTab::new(
            &ctx,
            112,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            &prefs,
            &filters,
        );
        wait_for_scan(&ctx, &mut tab);
        tab.elapsed_ms = 2.4;
        let _ = tab.open_rows_background(&[0, 1]);
        assert_eq!(
            tab.status_message.as_deref(),
            Some("Opened 2 tabs in background.")
        );
        // Select both files so the trailing strip also shows "2 selected".
        tab.set_selected_row(Some(0));
        let rows = &tab.flat_rows;
        tab.list.handle_click(
            TreeRowClick {
                row: 1,
                secondary: false,
                modifiers: Modifiers::COMMAND,
            },
            rows.len(),
            |i| (rows[i].rel_path.as_path(), rows[i].is_dir),
        );

        let mut saw_inline = false;
        let mut saw_wrapped = false;
        for width_i in (360..=1700).step_by(40) {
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
                        let _ = tab.show_toolbar(ui, &palette, &mut filters, false);
                        tab.show_toast(ui, anchor, &palette);
                    });
                },
            );
            let texts = crate::status_ui::collect_rendered_text_rects(&out.shapes);
            crate::status_ui::assert_no_text_overlap_or_overflow(&texts, width, "dir_toolbar");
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
                .find(|(t, _)| t.contains("mod,") && t.contains("same"))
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
