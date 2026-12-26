use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui::{self, Key, Modifiers, Ui};
use rayon::prelude::*;

/// Maximum number of external editor or system file-manager processes launched
/// in a single batch action to prevent accidental process/window floods.
pub const MAX_BATCH_EXTERNAL_LAUNCHES: usize = 16;

fn shared_delta_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let workers = std::thread::available_parallelism()
            .map_or(4, |n| (n.get() / 2).clamp(2, 16));
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|idx| format!("contra-delta-{idx}"))
            .build()
            .ok()
    })
    .as_ref()
}

/// Runs `f` over every item in `items` on a shared bounded Rayon worker pool
/// (sized to leave CPU headroom for the UI thread and software OpenGL),
/// executing inline when `items.len() <= 1` and falling back sequentially if
/// pool creation fails.
pub fn run_bounded_par_for_each<T, F>(items: &[T], _thread_prefix: &'static str, f: F)
where
    T: Sync,
    F: Fn(&T) + Sync,
{
    if items.is_empty() {
        return;
    }
    if items.len() == 1 {
        f(&items[0]);
        return;
    }
    match shared_delta_pool() {
        Some(pool) => pool.install(|| {
            items.par_iter().for_each(&f);
        }),
        None => {
            for item in items {
                f(item);
            }
        }
    }
}

/// Per-file line change summary shown inline on tree view rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileLineDelta {
    /// Text file line counts (`added` lines inserted, `removed` lines deleted).
    Lines { added: usize, removed: usize },
    /// Binary file (NUL byte / non-text content reported by git or binary probe).
    Binary,
}

/// Batched message emitted by background tree line-delta scanners.
#[derive(Debug)]
pub enum LineDeltaMsg {
    Batch(Vec<(PathBuf, FileLineDelta)>),
    Finished,
}

const DELTA_BATCH_LIMIT: usize = 64;
const DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(60);

struct DeltaBatchState {
    pending: Vec<(PathBuf, FileLineDelta)>,
    sent_first: bool,
    last_flush: Instant,
}

/// Thread-safe batching and repaint-throttling sender for async tree line deltas.
pub struct LineDeltaBatcher {
    tx: Sender<LineDeltaMsg>,
    ctx: egui::Context,
    flush_interval: Duration,
    state: Mutex<DeltaBatchState>,
}

impl LineDeltaBatcher {
    pub fn new(tx: Sender<LineDeltaMsg>, ctx: egui::Context) -> Self {
        Self::with_flush_interval(tx, ctx, DELTA_FLUSH_INTERVAL)
    }

    fn with_flush_interval(
        tx: Sender<LineDeltaMsg>,
        ctx: egui::Context,
        flush_interval: Duration,
    ) -> Self {
        Self {
            tx,
            ctx,
            flush_interval,
            state: Mutex::new(DeltaBatchState {
                pending: Vec::with_capacity(DELTA_BATCH_LIMIT),
                sent_first: false,
                last_flush: Instant::now(),
            }),
        }
    }

    /// Enqueues a single file delta, flushing immediately on the first update or
    /// once the batch limit / repaint throttle interval is reached. Returns `false`
    /// if the UI receiver has been dropped.
    pub fn push(&self, key: PathBuf, delta: FileLineDelta) -> bool {
        let to_send = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending.push((key, delta));
            let should_flush = !st.sent_first
                || st.pending.len() >= DELTA_BATCH_LIMIT
                || st.last_flush.elapsed() >= self.flush_interval;
            if should_flush {
                st.sent_first = true;
                st.last_flush = Instant::now();
                Some(std::mem::replace(
                    &mut st.pending,
                    Vec::with_capacity(DELTA_BATCH_LIMIT),
                ))
            } else {
                None
            }
        };
        if let Some(batch) = to_send {
            if self.tx.send(LineDeltaMsg::Batch(batch)).is_err() {
                return false;
            }
            self.ctx.request_repaint();
        }
        true
    }

    /// Flushes a bulk set of deltas immediately (e.g. from a single `git diff --numstat`).
    /// Returns `false` if the UI receiver has been dropped.
    pub fn push_many(&self, mut items: Vec<(PathBuf, FileLineDelta)>) -> bool {
        if items.is_empty() {
            return true;
        }
        let batch = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.sent_first = true;
            st.last_flush = Instant::now();
            if st.pending.is_empty() {
                items
            } else {
                let mut combined = std::mem::replace(
                    &mut st.pending,
                    Vec::with_capacity(DELTA_BATCH_LIMIT),
                );
                combined.append(&mut items);
                combined
            }
        };
        if self.tx.send(LineDeltaMsg::Batch(batch)).is_err() {
            return false;
        }
        self.ctx.request_repaint();
        true
    }

    /// Flushes any remaining pending deltas and notifies the UI that scanning finished.
    pub fn finish(&self) {
        let remaining = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut st.pending)
        };
        if !remaining.is_empty() {
            let _ = self.tx.send(LineDeltaMsg::Batch(remaining));
        }
        let _ = self.tx.send(LineDeltaMsg::Finished);
        self.ctx.request_repaint();
    }
}

/// Builds the multi-colored `LayoutJob` for an inline file change delta:
/// `(+added, -removed)` with green added and red removed counts, or muted `(binary)`.
pub fn build_line_delta_layout_job(
    delta: FileLineDelta,
    palette: &crate::theme::Palette,
    font: &egui::FontId,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let append = |job: &mut egui::text::LayoutJob, text: &str, color: egui::Color32| {
        job.append(
            text,
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color,
                ..Default::default()
            },
        );
    };
    match delta {
        FileLineDelta::Lines { added, removed } => {
            append(&mut job, "(", palette.muted);
            append(&mut job, &format!("+{added}"), palette.status_added);
            append(&mut job, ", ", palette.muted);
            append(&mut job, &format!("-{removed}"), palette.status_deleted);
            append(&mut job, ")", palette.muted);
        }
        FileLineDelta::Binary => {
            append(&mut job, "(binary)", palette.muted);
        }
    }
    job
}

/// Renders a tree file's display name with an optional inline change delta
/// immediately after it. When `delta` is present, reserves its measured width
/// first so long filenames truncate with an ellipsis instead of pushing the
/// delta past the right-aligned columns.
pub fn render_file_name_with_delta(
    ui: &mut Ui,
    name: &str,
    name_color: egui::Color32,
    delta: Option<FileLineDelta>,
    palette: &crate::theme::Palette,
    tree_font: &crate::fonts::TreeFontMetrics,
) {
    let add_truncated_name = |ui: &mut Ui| {
        ui.add(
            egui::Label::new(
                egui::RichText::new(name)
                    .font(tree_font.primary.clone())
                    .color(name_color),
            )
            .truncate(),
        );
    };
    let Some(delta) = delta else {
        add_truncated_name(ui);
        return;
    };

    let delta_galley =
        ui.fonts_mut(|f| f.layout_job(build_line_delta_layout_job(delta, palette, &tree_font.secondary)));
    let available_w = ui.available_width().max(0.0);
    let spacing = ui.spacing().item_spacing.x;
    let delta_reserve = delta_galley.size().x + spacing;
    let min_name_w = (tree_font.primary.size * 1.5).max(16.0);
    if available_w <= delta_reserve + min_name_w {
        add_truncated_name(ui);
        return;
    }

    let mut name_job = egui::text::LayoutJob::single_section(
        name.to_owned(),
        egui::TextFormat {
            font_id: tree_font.primary.clone(),
            color: name_color,
            ..Default::default()
        },
    );
    name_job.wrap = egui::text::TextWrapping::truncate_at_width((available_w - delta_reserve).max(0.0));
    let name_galley = ui.fonts_mut(|f| f.layout_job(name_job));
    ui.add(egui::Label::new(name_galley));
    ui.add(egui::Label::new(delta_galley));
}

/// Joins `root` and `rel_path` and lexically normalizes the result against `cwd`
/// when relative, allowing callers formatting multiple paths to query the
/// current working directory once instead of once per path.
pub fn full_path_for_copy_with_cwd(root: &Path, rel_path: &Path, cwd: Option<&Path>) -> String {
    let joined = root.join(rel_path);
    crate::normalize_path(&joined, cwd).display().to_string()
}

/// Joins `root` and `rel_path` and lexically normalizes the result against the
/// current working directory when relative, producing a clean full path string
/// for clipboard copy actions even when the entry does not exist on disk.
pub fn full_path_for_copy(root: &Path, rel_path: &Path) -> String {
    let owned_cwd = root
        .is_relative()
        .then(|| std::env::current_dir().ok())
        .flatten();
    full_path_for_copy_with_cwd(root, rel_path, owned_cwd.as_deref())
}

/// Allocates a row rectangle of `size` and interacts with it under a stable
/// semantic `id`, keeping virtualized `ScrollArea::show_rows` interactions and
/// open context menus bound to row identity across scrolling and list updates.
///
/// Individual rows are non-focusable (`Sense::CLICK`) so Tab cycles cleanly
/// across container controls rather than stepping through every visible row;
/// only a row whose own context menu is currently open opts into focusability
/// so the menu's focus lock remains intact.
pub fn allocate_row_with_id(
    ui: &mut Ui,
    size: egui::Vec2,
    id: egui::Id,
) -> (egui::Rect, egui::Response) {
    let (_, rect) = ui.allocate_space(size);
    let sense = if crate::context_menu::is_open_for(ui.ctx(), id) {
        egui::Sense::click()
    } else {
        egui::Sense::CLICK
    };
    let resp = ui.interact(rect, id, sense);
    (rect, resp)
}

/// Result of rendering a tree view's toolbar filter text box.
pub struct FilterInputOutcome {
    pub changed: bool,
    pub focused: bool,
}

/// Renders the toolbar filter text input for a tree view, focusing and selecting
/// its contents when `focus_requested` is true (e.g. via `Ctrl+F`).
pub fn show_filter_text_edit(
    ui: &mut Ui,
    id: egui::Id,
    query: &mut String,
    hint: &str,
    hover: &str,
    focus_requested: bool,
) -> FilterInputOutcome {
    let mut output = egui::TextEdit::singleline(query)
        .id(id)
        .desired_width(160.0)
        .hint_text(hint)
        .show(ui);
    let resp = output.response.on_hover_text(hover);
    if focus_requested {
        resp.request_focus();
        if !query.is_empty() {
            let len = query.chars().count();
            output
                .state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(len),
                )));
            output.state.store(ui.ctx(), resp.id);
        }
    }
    FilterInputOutcome {
        changed: resp.changed(),
        // Treat the frame that blurs the input (e.g. Escape/Enter) as still
        // filter-owned so the same keypress does not also trigger tree actions.
        focused: resp.has_focus() || resp.lost_focus() || focus_requested,
    }
}

/// Maximum number of paths shown inline in batch confirmation dialogs before
/// summarizing the remainder as `...and N more`.
pub const MAX_MODAL_PREVIEW_PATHS: usize = 8;

/// Formats a multi-select menu label with an eligible file count suffix
/// (`"<base> (1 file)"` / `"<base> (N files)"`), omitting the count when
/// `count == 0` so disabled items stay clean.
pub fn format_file_count_label(base: &str, count: usize) -> String {
    match count {
        0 => base.to_owned(),
        1 => format!("{base} (1 file)"),
        n => format!("{base} ({n} files)"),
    }
}

/// Formats a directory-opening context menu label, showing a count only when
/// multiple unique directories will be opened (`"<singular>"` vs `"<plural> (N)"`).
pub fn format_dir_count_label(singular: &str, plural: &str, count: usize) -> String {
    if count > 1 {
        format!("{plural} ({count})")
    } else {
        singular.to_owned()
    }
}

fn clean_dir_path_with_cwd(dir: PathBuf, cwd: Option<&Path>) -> PathBuf {
    let base = if dir.is_relative() {
        match cwd {
            Some(base_dir) => base_dir.join(&dir),
            None => dir,
        }
    } else {
        dir
    };
    // Strip only `.` components so relative paths become clean absolute paths
    // without collapsing `symlink/..` lexically or emitting Windows `\\?\` prefixes.
    let cleaned: PathBuf = base
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    if cleaned.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        cleaned
    }
}

fn target_dir_for_row_with_cwd(
    root: &Path,
    rel_path: &Path,
    is_dir: bool,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let child = crate::dir_diff::checked_child_path(root, rel_path).ok()?;
    let raw_dir = if is_dir {
        child
    } else {
        match child.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        }
    };
    Some(clean_dir_path_with_cwd(raw_dir, cwd))
}

/// Resolves the target directory on disk for a single tree row under `root`:
/// directory rows map to themselves (`root/rel_path`) and file rows map to their
/// containing directory. Returns `None` if `rel_path` is unsafe or the directory
/// does not exist on disk.
pub fn existing_dir_for_row(root: &Path, rel_path: &Path, is_dir: bool) -> Option<PathBuf> {
    let cwd = root
        .is_relative()
        .then(|| std::env::current_dir().ok())
        .flatten();
    target_dir_for_row_with_cwd(root, rel_path, is_dir, cwd.as_deref()).filter(|dir| dir.is_dir())
}

/// Collects unique existing directories (preserving first-seen order) for `rows`
/// under `root`, mapping directory rows to themselves and file rows to their
/// containing directory. Deduplicates candidate paths before checking `is_dir()`.
pub fn unique_existing_dirs_for_rows<'a>(
    root: &Path,
    rows: impl IntoIterator<Item = (&'a Path, bool)>,
) -> Vec<PathBuf> {
    let cwd = root
        .is_relative()
        .then(|| std::env::current_dir().ok())
        .flatten();
    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    for (rel_path, is_dir) in rows {
        if let Some(dir) = target_dir_for_row_with_cwd(root, rel_path, is_dir, cwd.as_deref()) {
            if seen.insert(dir.clone()) && dir.is_dir() {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Opens each existing directory in `dirs` using the operating system's default
/// application and returns a user-facing status message summarizing the outcome.
pub fn open_directories_with_system_default(dirs: &[PathBuf], none_exist_msg: &str) -> String {
    let existing_count = dirs.iter().filter(|d| d.is_dir()).count();
    if existing_count > MAX_BATCH_EXTERNAL_LAUNCHES {
        return format!(
            "Refusing to open {existing_count} directories at once (limit: {MAX_BATCH_EXTERNAL_LAUNCHES}); narrow your selection."
        );
    }
    let mut opened: Vec<&Path> = Vec::new();
    let mut missing = 0usize;
    let mut errors = Vec::new();
    for dir in dirs {
        if !dir.is_dir() {
            missing += 1;
            continue;
        }
        match crate::external_editor::open_with_system_default(dir) {
            Ok(()) => opened.push(dir.as_path()),
            Err(err) => errors.push(err),
        }
    }
    let noun = if opened.len() == 1 {
        "directory"
    } else {
        "directories"
    };
    if !errors.is_empty() {
        if !opened.is_empty() {
            format!(
                "Opened {} {noun}; errors: {}",
                opened.len(),
                errors.join("; ")
            )
        } else {
            errors.join("; ")
        }
    } else if opened.is_empty() {
        none_exist_msg.to_owned()
    } else if opened.len() == 1 && missing == 0 {
        format!("Opened directory: {}", opened[0].display())
    } else if missing > 0 {
        format!(
            "Opened {} {noun} (skipped {missing} missing from disk).",
            opened.len()
        )
    } else {
        format!("Opened {} directories.", opened.len())
    }
}

/// Renders a bounded preview list of paths inside a confirmation dialog.
pub fn show_modal_path_preview<I, S>(ui: &mut Ui, paths: I, total: usize, palette: &crate::theme::Palette)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    ui.add_space(4.0);
    for line in paths.into_iter().take(MAX_MODAL_PREVIEW_PATHS) {
        ui.label(
            egui::RichText::new(format!("  {}", line.as_ref()))
                .small()
                .color(palette.muted),
        );
    }
    if total > MAX_MODAL_PREVIEW_PATHS {
        ui.label(
            egui::RichText::new(format!("  ...and {} more", total - MAX_MODAL_PREVIEW_PATHS))
                .small()
                .color(palette.muted),
        );
    }
}

/// Returns the modifier state attached to the most recent pointer-button event
/// for `button` in this frame, falling back to `InputState::modifiers`.
pub fn pointer_click_modifiers(ui: &Ui, button: egui::PointerButton) -> Modifiers {
    ui.input(|i| {
        i.events
            .iter()
            .rev()
            .find_map(|event| match *event {
                egui::Event::PointerButton {
                    button: ev_btn,
                    modifiers,
                    ..
                } if ev_btn == button => Some(modifiers),
                _ => None,
            })
            .unwrap_or(i.modifiers)
    })
}

/// Batch of diff tabs requested by a tree view, either activating a single
/// opened tab (`background == false`) or creating deferred background tabs
/// without leaving the tree view (`background == true`).
pub struct TreeOpenBatch<T> {
    pub items: Vec<T>,
    pub background: bool,
}

/// Pointer click on a tree row captured during `ScrollArea::show_rows`.
#[derive(Clone, Copy, Debug)]
pub struct TreeRowClick {
    pub row: usize,
    pub secondary: bool,
    pub modifiers: Modifiers,
}

/// Paints selection fill and/or keyboard focus outline for a tree row.
/// Selected file rows fill with `palette.selection_bg`; a focused row that is
/// not selected (a directory row or an unselected file reached via `Ctrl+Arrow`
/// or `Ctrl+Click`) gets a subtle tint and crisp 1px focus border so
/// directories never appear selected while keyboard focus stays clearly visible.
pub fn paint_row_background(
    ui: &Ui,
    rect: egui::Rect,
    is_selected: bool,
    is_focused: bool,
    has_multi_selection: bool,
    hovered: bool,
    palette: &crate::theme::Palette,
) {
    if is_selected {
        ui.painter().rect_filled(rect, 0.0, palette.selection_bg);
        if is_focused && has_multi_selection {
            let stroke = egui::Stroke::new(1.0_f32, ui.visuals().selection.stroke.color);
            ui.painter()
                .rect_stroke(rect, 0.0, stroke, egui::StrokeKind::Inside);
        }
    } else if is_focused {
        ui.painter().rect_filled(rect, 0.0, palette.active_line_tint);
        let stroke = egui::Stroke::new(1.0_f32, ui.visuals().selection.stroke.color);
        ui.painter()
            .rect_stroke(rect, 0.0, stroke, egui::StrokeKind::Inside);
    } else if hovered {
        ui.painter().rect_filled(rect, 0.0, palette.active_line_tint);
    }
}

/// Stable selection key distinguishing files from directories that share the same
/// tree-relative path (e.g. a symlink or type-changed entry in a Git diff).
pub type TreeRowKey = (PathBuf, bool);

/// Shared focus, file-only multi-selection, scroll, and keyboard-navigation
/// state for virtualized tree views (`DirDiffTab` and `GitVcsTab`).
pub struct TreeListState {
    /// Focused/caret row index in the current flat row list (may be a file or directory).
    pub selected_row: Option<usize>,
    /// Stable key of `selected_row` across filter and rescan rebuilds.
    pub selected_key: Option<TreeRowKey>,
    /// Caller-defined tag paired with `selected_key` to distinguish rows sharing a
    /// path and `is_dir` flag (e.g. a staged deletion and an untracked file).
    selected_key_tag: u8,
    anchor_row: Option<usize>,
    anchor_key: Option<TreeRowKey>,
    /// Caller-defined tag paired with `anchor_key`.
    anchor_key_tag: u8,
    /// Currently visible selected file row indices (strictly `!is_dir`, in display order).
    selected_rows: BTreeSet<usize>,
    /// Stable `(path, tag)` keys of selected file rows across filter and rescan rebuilds.
    selected_keys: HashSet<SelectedKey>,
    /// Monotonic counter incremented whenever the visible selected file set is updated.
    selection_gen: u64,
    pub scroll_y: f32,
    pub viewport_h: f32,
    pub last_row_stride: Option<f32>,
    pub open_context_menu_id: Option<egui::Id>,
    pub pending_keyboard_menu: crate::context_menu::PendingKeyboardMenu,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedKey(PathBuf, u8);

/// Borrowed lookup key allowing zero-allocation membership checks in `HashSet<SelectedKey>`.
trait TaggedPathKey {
    fn parts(&self) -> (&Path, u8);
}

impl TaggedPathKey for SelectedKey {
    fn parts(&self) -> (&Path, u8) {
        (&self.0, self.1)
    }
}

struct SelectedKeyRef<'a>(&'a Path, u8);

impl TaggedPathKey for SelectedKeyRef<'_> {
    fn parts(&self) -> (&Path, u8) {
        (self.0, self.1)
    }
}

impl<'a> std::borrow::Borrow<dyn TaggedPathKey + 'a> for SelectedKey {
    fn borrow(&self) -> &(dyn TaggedPathKey + 'a) {
        self
    }
}

impl PartialEq for dyn TaggedPathKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl Eq for dyn TaggedPathKey + '_ {}

impl std::hash::Hash for dyn TaggedPathKey + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

impl std::hash::Hash for SelectedKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

impl Default for TreeListState {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeListState {
    pub fn new() -> Self {
        Self {
            selected_row: None,
            selected_key: None,
            selected_key_tag: 0,
            anchor_row: None,
            anchor_key: None,
            anchor_key_tag: 0,
            selected_rows: BTreeSet::new(),
            selected_keys: HashSet::new(),
            selection_gen: 0,
            scroll_y: 0.0,
            viewport_h: 400.0,
            last_row_stride: None,
            open_context_menu_id: None,
            pending_keyboard_menu: crate::context_menu::PendingKeyboardMenu::default(),
        }
    }

    pub fn is_context_menu_open(&self) -> bool {
        self.open_context_menu_id.is_some()
    }

    pub fn selected_files(&self) -> &BTreeSet<usize> {
        &self.selected_rows
    }

    pub fn selection_gen(&self) -> u64 {
        self.selection_gen
    }

    fn bump_selection_gen(&mut self) {
        self.selection_gen = self.selection_gen.wrapping_add(1);
    }

    #[cfg(test)]
    pub fn selected_file_count(&self) -> usize {
        self.selected_rows.len()
    }

    pub fn has_multi_selection(&self) -> bool {
        self.selected_rows.len() > 1
    }

    pub fn is_file_selected(&self, row: usize) -> bool {
        self.selected_rows.contains(&row)
    }

    pub fn is_focused(&self, row: usize) -> bool {
        self.selected_row == Some(row)
    }

    /// Returns `true` when a context menu opened on `row` should act on the
    /// multi-file selection rather than on `row` alone.
    pub fn is_multi_context_menu(&self, row: usize) -> bool {
        self.selected_rows.len() > 1 && self.selected_rows.contains(&row)
    }

    pub fn clear_selection(&mut self) {
        self.selected_row = None;
        self.selected_key = None;
        self.selected_key_tag = 0;
        self.anchor_row = None;
        self.anchor_key = None;
        self.anchor_key_tag = 0;
        self.selected_rows.clear();
        self.selected_keys.clear();
        self.bump_selection_gen();
        self.pending_keyboard_menu.clear();
    }

    /// Queues a keyboard-triggered (`F10`) context menu for the focused row
    /// (falling back to the first selected file if focus moved off the
    /// multi-selection via `Ctrl+Arrow`) and returns any scroll offset needed
    /// to bring that row into view.
    pub fn request_keyboard_context_menu(&mut self, len: usize, row_stride: f32) -> Option<f32> {
        let focused = self.selected_row.filter(|&i| i < len);
        let idx = if self.selected_rows.is_empty() {
            focused?
        } else if let Some(f) = focused.filter(|i| self.selected_rows.contains(i)) {
            f
        } else {
            *self.selected_rows.iter().find(|&&i| i < len)?
        };
        self.pending_keyboard_menu.request(idx);
        crate::scroll_row_into_view(idx, self.scroll_y, self.viewport_h, row_stride)
    }

    pub fn scroll_for_pending_keyboard_menu(&self, row_stride: f32) -> Option<f32> {
        let idx = self.pending_keyboard_menu.row_idx()?;
        crate::scroll_row_into_view(idx, self.scroll_y, self.viewport_h, row_stride)
    }

    #[cfg(test)]
    pub fn set_selected_row(
        &mut self,
        row: Option<usize>,
        len: usize,
        key_of: impl FnOnce(usize) -> TreeRowKey,
    ) {
        self.set_selected_row_tagged(row, len, |i| {
            let (path, is_dir) = key_of(i);
            (path, is_dir, 0)
        });
    }

    pub fn set_selected_row_tagged(
        &mut self,
        row: Option<usize>,
        len: usize,
        key_of: impl FnOnce(usize) -> (PathBuf, bool, u8),
    ) {
        match row.filter(|&i| i < len) {
            Some(idx) => {
                let (path, is_dir, tag) = key_of(idx);
                self.set_single_selection_key(idx, (path, is_dir), tag);
            }
            None => self.clear_selection(),
        }
    }

    fn set_single_selection_key(&mut self, idx: usize, key: TreeRowKey, tag: u8) {
        self.selected_rows.clear();
        self.selected_keys.clear();
        self.selected_row = Some(idx);
        self.selected_key = Some(key.clone());
        self.selected_key_tag = tag;
        self.anchor_row = Some(idx);
        self.anchor_key = Some(key.clone());
        self.anchor_key_tag = tag;
        if !key.1 {
            self.selected_rows.insert(idx);
            self.selected_keys.insert(SelectedKey(key.0, tag));
        }
        self.bump_selection_gen();
        self.pending_keyboard_menu.clear();
    }

    fn select_single_row<'a>(
        &mut self,
        idx: usize,
        row_info: &impl Fn(usize) -> (&'a Path, bool, u8),
    ) {
        let (path, is_dir, tag) = row_info(idx);
        self.set_single_selection_key(idx, (path.to_path_buf(), is_dir), tag);
    }

    /// Returns `true` when files are selected in `selected_keys` but currently
    /// hidden by a filter or collapsed folder.
    pub fn has_hidden_selected_files(&self) -> bool {
        self.selected_rows.is_empty() && !self.selected_keys.is_empty()
    }

    /// Prunes hidden entries from `selected_keys` before additive selection edits
    /// so filtered or collapsed selections cannot silently merge into new actions.
    fn prune_hidden_selected_keys<'a>(
        &mut self,
        len: usize,
        row_info: &impl Fn(usize) -> (&'a Path, bool, u8),
    ) {
        if self.selected_keys.len() == self.selected_rows.len() {
            return;
        }
        let visible_keys: HashSet<SelectedKey> = self
            .selected_rows
            .iter()
            .filter(|&&idx| idx < len)
            .filter_map(|&idx| {
                let (p, is_dir, tag) = row_info(idx);
                (!is_dir).then(|| SelectedKey(p.to_path_buf(), tag))
            })
            .collect();
        self.selected_keys = visible_keys;
    }

    /// Toggles membership of file row `idx` in the multi-selection set and
    /// updates focus/anchor to it. Directories are ignored.
    fn toggle_file_row<'a>(
        &mut self,
        idx: usize,
        len: usize,
        row_info: &impl Fn(usize) -> (&'a Path, bool, u8),
    ) {
        let (path, is_dir, tag) = row_info(idx);
        if is_dir {
            return;
        }
        let path_owned = path.to_path_buf();
        self.prune_hidden_selected_keys(len, row_info);
        if !self.selected_rows.remove(&idx) {
            self.selected_rows.insert(idx);
            self.selected_keys.insert(SelectedKey(path_owned.clone(), tag));
        } else {
            self.selected_keys
                .remove(&SelectedKeyRef(&path_owned, tag) as &dyn TaggedPathKey);
        }
        let key = (path_owned, false);
        self.selected_row = Some(idx);
        self.selected_key = Some(key.clone());
        self.selected_key_tag = tag;
        self.anchor_row = Some(idx);
        self.anchor_key = Some(key);
        self.anchor_key_tag = tag;
        self.bump_selection_gen();
        self.pending_keyboard_menu.clear();
    }

    fn select_file_range<'a>(
        &mut self,
        target: usize,
        len: usize,
        preserve_existing: bool,
        row_info: &impl Fn(usize) -> (&'a Path, bool, u8),
    ) {
        let start = self
            .anchor_row
            .or(self.selected_row)
            .unwrap_or(target)
            .min(len - 1);
        if self.anchor_row.is_none() {
            let (apath, ais_dir, atag) = row_info(start);
            self.anchor_row = Some(start);
            self.anchor_key = Some((apath.to_path_buf(), ais_dir));
            self.anchor_key_tag = atag;
        }
        if !preserve_existing {
            self.selected_rows.clear();
            self.selected_keys.clear();
        } else {
            self.prune_hidden_selected_keys(len, row_info);
        }
        for idx in start.min(target)..=start.max(target) {
            let (path, is_dir, tag) = row_info(idx);
            if !is_dir {
                self.selected_rows.insert(idx);
                self.selected_keys.insert(SelectedKey(path.to_path_buf(), tag));
            }
        }
        let (tpath, tis_dir, ttag) = row_info(target);
        self.selected_row = Some(target);
        self.selected_key = Some((tpath.to_path_buf(), tis_dir));
        self.selected_key_tag = ttag;
        self.bump_selection_gen();
        self.pending_keyboard_menu.clear();
    }

    /// Applies Windows ListView-style primary and secondary row clicks while
    /// excluding directories from multi-selection.
    pub fn handle_click<'a>(
        &mut self,
        click: TreeRowClick,
        len: usize,
        row_info: impl Fn(usize) -> (&'a Path, bool),
    ) {
        self.handle_click_tagged(click, len, |i| {
            let (p, is_dir) = row_info(i);
            (p, is_dir, 0)
        });
    }

    /// Like [`Self::handle_click`], with a per-row tag byte distinguishing rows
    /// that share the same `(path, is_dir)` key.
    pub fn handle_click_tagged<'a>(
        &mut self,
        click: TreeRowClick,
        len: usize,
        row_info: impl Fn(usize) -> (&'a Path, bool, u8),
    ) {
        if click.row >= len {
            return;
        }
        self.pending_keyboard_menu.clear();
        if click.secondary {
            if self.selected_rows.contains(&click.row) {
                let (path, is_dir, tag) = row_info(click.row);
                self.selected_row = Some(click.row);
                self.selected_key = Some((path.to_path_buf(), is_dir));
                self.selected_key_tag = tag;
            } else {
                self.select_single_row(click.row, &row_info);
            }
            return;
        }

        let ctrl = click.modifiers.ctrl || click.modifiers.command;
        let shift = click.modifiers.shift;
        if shift {
            self.select_file_range(click.row, len, ctrl, &row_info);
        } else if ctrl {
            self.toggle_file_row(click.row, len, &row_info);
        } else {
            self.select_single_row(click.row, &row_info);
        }
    }

    /// Selects every visible file row in `0..len`, recording each row's tag byte.
    pub fn select_all_files_tagged<'a>(
        &mut self,
        len: usize,
        row_info: impl Fn(usize) -> (&'a Path, bool, u8),
    ) {
        self.selected_rows.clear();
        self.selected_keys.clear();
        self.bump_selection_gen();
        self.pending_keyboard_menu.clear();
        let mut first_file = None;
        for idx in 0..len {
            let (path, is_dir, tag) = row_info(idx);
            if !is_dir {
                if first_file.is_none() {
                    first_file = Some(idx);
                }
                self.selected_rows.insert(idx);
                self.selected_keys.insert(SelectedKey(path.to_path_buf(), tag));
            }
        }
        if let Some(first) = first_file {
            let keep_focus = self
                .selected_row
                .is_some_and(|i| i < len && self.selected_rows.contains(&i));
            if !keep_focus {
                let (fpath, _, ftag) = row_info(first);
                self.selected_row = Some(first);
                self.selected_key = Some((fpath.to_path_buf(), false));
                self.selected_key_tag = ftag;
            }
            if self.anchor_row.is_none_or(|i| i >= len) {
                let (fpath, _, ftag) = row_info(first);
                self.anchor_row = Some(first);
                self.anchor_key = Some((fpath.to_path_buf(), false));
                self.anchor_key_tag = ftag;
            }
        }
    }

    /// Re-resolves focused row, anchor row, and visible multi-selected file rows
    /// after the flat row list is rebuilt.
    pub fn restore_selection<'a>(
        &mut self,
        len: usize,
        row_info: impl Fn(usize) -> (&'a Path, bool),
    ) {
        self.restore_selection_tagged(len, |i| {
            let (p, is_dir) = row_info(i);
            (p, is_dir, 0)
        });
    }

    /// Like [`Self::restore_selection`], requiring each row's tag byte to match
    /// the stored focus, anchor, and multi-selection tags.
    pub fn restore_selection_tagged<'a>(
        &mut self,
        len: usize,
        row_info: impl Fn(usize) -> (&'a Path, bool, u8),
    ) {
        let selected_tag = self.selected_key_tag;
        self.selected_row = self.selected_key.as_ref().and_then(|target| {
            (0..len).find(|&idx| {
                let (p, is_dir, tag) = row_info(idx);
                p == target.0.as_path() && is_dir == target.1 && tag == selected_tag
            })
        });
        let anchor_tag = self.anchor_key_tag;
        self.anchor_row = self.anchor_key.as_ref().and_then(|target| {
            (0..len).find(|&idx| {
                let (p, is_dir, tag) = row_info(idx);
                p == target.0.as_path() && is_dir == target.1 && tag == anchor_tag
            })
        });
        self.selected_rows.clear();
        if !self.selected_keys.is_empty() {
            for idx in 0..len {
                let (path, is_dir, tag) = row_info(idx);
                if !is_dir
                    && self
                        .selected_keys
                        .contains(&SelectedKeyRef(path, tag) as &dyn TaggedPathKey)
                {
                    self.selected_rows.insert(idx);
                }
            }
        }
        self.bump_selection_gen();
        self.pending_keyboard_menu.clear();
    }

    /// Steps selection forward (`delta >= 0`) or backward (`delta < 0`) across rows
    /// matching `is_match`, wrapping at list boundaries, and returns any needed scroll offset.
    pub fn step_matching(
        &mut self,
        delta: i32,
        len: usize,
        row_stride: f32,
        is_match: impl Fn(usize) -> bool,
        key_of: impl FnOnce(usize) -> TreeRowKey,
    ) -> Option<f32> {
        self.step_matching_tagged(delta, len, row_stride, is_match, |i| {
            let (path, is_dir) = key_of(i);
            (path, is_dir, 0)
        })
    }

    /// Like [`Self::step_matching`], recording a per-row tag byte for the chosen row.
    pub fn step_matching_tagged(
        &mut self,
        delta: i32,
        len: usize,
        row_stride: f32,
        is_match: impl Fn(usize) -> bool,
        key_of: impl FnOnce(usize) -> (PathBuf, bool, u8),
    ) -> Option<f32> {
        let matching: Vec<usize> = (0..len).filter(|&i| is_match(i)).collect();
        if matching.is_empty() {
            return None;
        }
        let target = match (self.selected_row, delta >= 0) {
            (Some(cur), true) => *matching.iter().find(|&&i| i > cur).unwrap_or(&matching[0]),
            (Some(cur), false) => *matching
                .iter()
                .rev()
                .find(|&&i| i < cur)
                .unwrap_or(matching.last().unwrap()),
            (None, true) => matching[0],
            (None, false) => *matching.last().unwrap(),
        };
        self.set_selected_row_tagged(Some(target), len, key_of);
        crate::scroll_row_into_view(target, self.scroll_y, self.viewport_h, row_stride)
    }

    pub fn rescale_scroll(&mut self, row_stride: f32, spacing_y: f32, len: usize) -> Option<f32> {
        crate::rescale_list_scroll(
            &mut self.scroll_y,
            &mut self.last_row_stride,
            row_stride,
            spacing_y,
            len,
            self.viewport_h,
        )
    }

    /// Handles Windows ListView-style keyboard navigation and multi-selection:
    /// - `Ctrl+A`: select all visible files (skipping directories)
    /// - `Up`/`Down`/`PageUp`/`PageDown`/`Home`/`End`: move focus and single-select
    /// - `Shift` + navigation: extend contiguous file-only selection from anchor
    /// - `Ctrl` + `Up`/`Down`/`Home`/`End`: move focus caret without changing selection
    /// - `Ctrl+Shift` + `Up`/`Down`/`Home`/`End`: add range into existing selection
    /// - `Ctrl+Space` / `Space`: toggle or select the focused file row
    pub fn handle_keyboard_nav<'a>(
        &mut self,
        ui: &Ui,
        filter_focused: bool,
        len: usize,
        row_stride: f32,
        row_info: impl Fn(usize) -> (&'a Path, bool),
    ) -> Option<f32> {
        self.handle_keyboard_nav_tagged(ui, filter_focused, len, row_stride, |i| {
            let (p, is_dir) = row_info(i);
            (p, is_dir, 0)
        })
    }

    /// Like [`Self::handle_keyboard_nav`], with a per-row tag byte distinguishing
    /// rows that share the same `(path, is_dir)` key.
    pub fn handle_keyboard_nav_tagged<'a>(
        &mut self,
        ui: &Ui,
        filter_focused: bool,
        len: usize,
        row_stride: f32,
        row_info: impl Fn(usize) -> (&'a Path, bool, u8),
    ) -> Option<f32> {
        if len == 0 || filter_focused || !ui.is_enabled() {
            return None;
        }

        const SELECT_ALL: &[(Modifiers, Key, ())] = &[(Modifiers::COMMAND, Key::A, ())];
        if ui.input_mut(|i| crate::consume_exact_binding(i, SELECT_ALL).is_some()) {
            self.select_all_files_tagged(len, &row_info);
            return None;
        }

        const SPACE_BINDINGS: &[(Modifiers, Key, bool)] = &[
            (Modifiers::COMMAND, Key::Space, true),
            (Modifiers::CTRL, Key::Space, true),
            (Modifiers::NONE, Key::Space, false),
        ];
        if let Some(toggle) = ui.input_mut(|i| crate::consume_exact_binding(i, SPACE_BINDINGS)) {
            if let Some(idx) = self.selected_row.filter(|&i| i < len) {
                let (_, is_dir, _) = row_info(idx);
                if toggle {
                    self.toggle_file_row(idx, len, &row_info);
                } else if !is_dir && !self.selected_rows.contains(&idx) {
                    self.select_single_row(idx, &row_info);
                }
            }
            return None;
        }

        let page = (self.viewport_h / row_stride).floor().max(1.0) as usize;
        let last = len - 1;
        // Consume handled navigation events and apply all queued steps in order
        // so key repeats within a single frame are not dropped and cannot leak
        // into egui's spatial widget focus traversal.
        let mut nav_steps: Vec<(Key, bool, bool)> = Vec::new();
        ui.input_mut(|i| {
            i.events.retain(|event| {
                let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = *event
                else {
                    return true;
                };
                if modifiers.alt {
                    return true;
                }
                let ctrl = modifiers.ctrl || modifiers.command;
                let shift = modifiers.shift;
                let handled = matches!(key, Key::ArrowDown | Key::ArrowUp | Key::Home | Key::End)
                    || (!ctrl && matches!(key, Key::PageDown | Key::PageUp));
                if handled {
                    nav_steps.push((key, ctrl, shift));
                    false
                } else {
                    true
                }
            });
        });
        if nav_steps.is_empty() {
            return None;
        }
        let mut last_target = None;
        for (key, ctrl, shift) in nav_steps {
            let cur = self.selected_row;
            let next = match key {
                Key::ArrowDown => cur.map_or(0, |c| (c + 1).min(last)),
                Key::ArrowUp => cur.map_or(last, |c| c.saturating_sub(1)),
                Key::PageDown => cur.map_or(page.min(last), |c| (c + page).min(last)),
                Key::PageUp => cur.map_or(0, |c| c.saturating_sub(page)),
                Key::Home => 0,
                Key::End => last,
                _ => continue,
            };
            if shift {
                self.select_file_range(next, len, ctrl, &row_info);
            } else if ctrl {
                let (path, is_dir, tag) = row_info(next);
                self.selected_row = Some(next);
                self.selected_key = Some((path.to_path_buf(), is_dir));
                self.selected_key_tag = tag;
                self.pending_keyboard_menu.clear();
            } else {
                self.select_single_row(next, &row_info);
            }
            last_target = Some(next);
        }
        last_target.and_then(|next| {
            crate::scroll_row_into_view(next, self.scroll_y, self.viewport_h, row_stride)
        })
    }

    pub fn sync_viewport(&mut self, offset_y: f32, inner_height: f32, min_viewport_h: f32) {
        self.scroll_y = offset_y.max(0.0);
        self.viewport_h = inner_height.max(min_viewport_h);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use eframe::egui::{self, Modifiers, PointerButton, Pos2, RawInput};

    pub(crate) fn find_text_rect(
        shapes: &[egui::epaint::ClippedShape],
        predicate: &dyn Fn(&str) -> bool,
    ) -> Option<egui::Rect> {
        fn visit(
            shape: &egui::epaint::Shape,
            predicate: &dyn Fn(&str) -> bool,
        ) -> Option<egui::Rect> {
            match shape {
                egui::epaint::Shape::Text(t) if predicate(t.galley.text()) => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()))
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| visit(s, predicate)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| visit(&c.shape, predicate))
    }

    pub(crate) fn find_text_center(
        shapes: &[egui::epaint::ClippedShape],
        predicate: &dyn Fn(&str) -> bool,
    ) -> Option<Pos2> {
        find_text_rect(shapes, predicate).map(|r| r.center())
    }

    pub(crate) fn copied_texts(out: &egui::FullOutput) -> Vec<String> {
        out.platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn pointer_button_input_with_mods(
        pos: Pos2,
        button: PointerButton,
        pressed: bool,
        modifiers: Modifiers,
    ) -> RawInput {
        RawInput {
            modifiers,
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                },
            ],
            ..Default::default()
        }
    }

    pub(crate) fn pointer_button_input(
        pos: Pos2,
        button: PointerButton,
        pressed: bool,
    ) -> RawInput {
        pointer_button_input_with_mods(pos, button, pressed, Modifiers::NONE)
    }

    pub(crate) fn key_input(key: egui::Key, modifiers: Modifiers) -> RawInput {
        RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        }
    }

    /// Simulates a primary-button drag across `rect` followed by `Event::Copy` and
    /// returns any `OutputCommand::CopyText` payloads emitted by egui.
    pub(crate) fn drag_across_rect_and_copy(
        rect: egui::Rect,
        mut pump: impl FnMut(RawInput) -> egui::FullOutput,
    ) -> Vec<String> {
        let start = egui::pos2(rect.left() + 2.0, rect.center().y);
        let end = egui::pos2(rect.right() - 2.0, rect.center().y);
        let _ = pump(pointer_button_input(start, PointerButton::Primary, true));
        let _ = pump(RawInput {
            events: vec![egui::Event::PointerMoved(end)],
            ..Default::default()
        });
        let _ = pump(pointer_button_input(end, PointerButton::Primary, false));
        let copy_out = pump(RawInput {
            events: vec![egui::Event::Copy],
            ..Default::default()
        });
        copied_texts(&copy_out)
    }

    /// Drags the splitter above the bottom panel `panel_id` from every offset within its
    /// grab radius, and asserts that it follows the pointer each time. Then drags the
    /// horizontal scroll bar just above it and asserts that this scrolls the row containing
    /// `row_text` without moving the splitter. Finally drags the splitter to the top of the
    /// window and leaves it there, so callers can check the list's minimum height.
    ///
    /// The list above the splitter must be wider than the 400pt test window.
    pub(crate) fn assert_splitter_and_scroll_bar_draggable(
        ctx: &egui::Context,
        panel_id: egui::Id,
        row_text: &str,
        mut frame: impl FnMut(egui::RawInput) -> egui::FullOutput,
    ) {
        use egui::{pos2, vec2, Event, PointerButton, Pos2, RawInput, Rect};

        let input = |events: Vec<Event>| RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 600.0))),
            events,
            ..Default::default()
        };
        let line_y = || {
            egui::containers::panel::PanelState::load(ctx, panel_id)
                .expect("panel should have been shown")
                .rect
                .top()
        };
        let mut drag = |from: Pos2, to: Pos2| {
            // Hover long enough for a floating scroll bar under the pointer to expand.
            for _ in 0..30 {
                frame(input(vec![Event::PointerMoved(from)]));
            }
            frame(pointer_button_input(from, PointerButton::Primary, true));
            for step in 1..=4 {
                let pos = from + (to - from) * (step as f32 / 4.0);
                frame(input(vec![Event::PointerMoved(pos)]));
            }
            frame(pointer_button_input(to, PointerButton::Primary, false));
            frame(input(vec![Event::PointerGone]))
        };

        // Lay out the panels before reading the splitter's position.
        drag(pos2(200.0, 1.0), pos2(200.0, 1.0));

        let radius = ctx.style().interaction.resize_grab_radius_side;
        for offset in -4..=4 {
            let from = pos2(60.0, line_y() + offset as f32);
            let target = if from.y > 350.0 { 320.0 } else { 380.0 };
            drag(from, pos2(60.0, target));
            assert!(
                (line_y() - target).abs() <= 1.0,
                "splitter grabbed at offset {offset} should move to {target}, but is at {}",
                line_y()
            );
        }

        let before_y = line_y();
        let bar_y = before_y - radius - 1.0;
        let row_x = |out: &egui::FullOutput| {
            find_text_center(&out.shapes, &|t| t.contains(row_text))
                .expect("row should be rendered")
                .x
        };
        let before_x = row_x(&drag(pos2(60.0, 1.0), pos2(60.0, 1.0)));
        let after_x = row_x(&drag(pos2(60.0, bar_y), pos2(160.0, bar_y)));
        assert!(
            after_x < before_x - 10.0,
            "dragging the scroll bar should scroll the list ({before_x} -> {after_x})"
        );
        assert_eq!(line_y(), before_y, "scrolling must not move the splitter");

        drag(pos2(60.0, before_y), pos2(60.0, 0.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_selection_distinguishes_file_and_dir_with_same_path() {
        let rows = [
            (PathBuf::from("foo"), true),
            (PathBuf::from("foo"), false),
        ];
        let mut state = TreeListState::new();
        state.set_selected_row(Some(1), rows.len(), |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(1));
        assert_eq!(state.selected_key, Some((PathBuf::from("foo"), false)));

        // Reversed order after rescan still restores the file row, not the directory row.
        let reversed = [
            (PathBuf::from("foo"), false),
            (PathBuf::from("foo"), true),
        ];
        state.restore_selection(reversed.len(), |i| (reversed[i].0.as_path(), reversed[i].1));
        assert_eq!(state.selected_row, Some(0));
        assert!(state.is_file_selected(0));
        assert!(!state.is_file_selected(1));
    }

    #[test]
    fn step_matching_wraps_forward_and_backward() {
        let rows = [
            (PathBuf::from("dir"), true),
            (PathBuf::from("dir/a.rs"), false),
            (PathBuf::from("b.rs"), false),
        ];
        let mut state = TreeListState::new();
        state.step_matching(1, rows.len(), 20.0, |i| !rows[i].1, |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(1));
        state.step_matching(1, rows.len(), 20.0, |i| !rows[i].1, |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(2));
        state.step_matching(1, rows.len(), 20.0, |i| !rows[i].1, |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(1));
        state.step_matching(-1, rows.len(), 20.0, |i| !rows[i].1, |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(2));
    }

    #[test]
    fn idle_keyboard_nav_preserves_hidden_selected_key() {
        let ctx = eframe::egui::Context::default();
        let rows = [
            (PathBuf::from("a.rs"), false),
            (PathBuf::from("b.rs"), false),
        ];
        let mut state = TreeListState::new();
        state.set_selected_row(Some(1), rows.len(), |i| rows[i].clone());
        // Simulate hiding row 1 via a filter: selected_row becomes None while selected_key stays set.
        state.restore_selection(1, |i| (rows[i].0.as_path(), rows[i].1));
        assert_eq!(state.selected_row, None);
        assert_eq!(state.selected_key, Some((PathBuf::from("b.rs"), false)));
        assert!(state.selected_files().is_empty());

        // An idle frame with no navigation keys must not wipe selected_key.
        let _ = ctx.run(eframe::egui::RawInput::default(), |ctx| {
            eframe::egui::CentralPanel::default().show(ctx, |ui| {
                let _ = state.handle_keyboard_nav(ui, false, 1, 20.0, |i| {
                    (rows[i].0.as_path(), rows[i].1)
                });
            });
        });
        assert_eq!(state.selected_row, None);
        assert_eq!(state.selected_key, Some((PathBuf::from("b.rs"), false)));

        // Unfiltering restores selection to row 1.
        state.restore_selection(rows.len(), |i| (rows[i].0.as_path(), rows[i].1));
        assert_eq!(state.selected_row, Some(1));
        assert!(state.is_file_selected(1));
    }

    #[test]
    fn full_path_for_copy_normalizes_absolute_and_relative_roots() {
        let temp = tempfile::tempdir().unwrap();
        let abs_root = temp.path().join("sub").join("..");
        let abs_rel = Path::new("src").join("main.rs");
        let abs = full_path_for_copy(&abs_root, &abs_rel);
        let expected_abs = crate::normalize_path(&temp.path().join(&abs_rel), None)
            .display()
            .to_string();
        assert_eq!(abs, expected_abs);

        let rel_path = Path::new("dir").join("file.txt");
        let rel = full_path_for_copy(Path::new("."), &rel_path);
        let expected_rel = crate::normalize_path(&std::env::current_dir().unwrap().join(&rel_path), None)
            .display()
            .to_string();
        assert_eq!(rel, expected_rel);

        let custom_cwd = temp.path().join("workspace");
        assert_eq!(
            full_path_for_copy_with_cwd(Path::new("sub"), &rel_path, Some(&custom_cwd)),
            crate::normalize_path(&custom_cwd.join("sub").join(&rel_path), None)
                .display()
                .to_string()
        );
        assert_eq!(
            full_path_for_copy_with_cwd(Path::new("sub"), &rel_path, None),
            crate::normalize_path(&Path::new("sub").join(&rel_path), None)
                .display()
                .to_string()
        );
    }

    #[test]
    fn multi_select_windows_listview_clicks_and_excludes_dirs() {
        let rows = [
            (PathBuf::from("dir_a"), true),
            (PathBuf::from("dir_a/a.rs"), false),
            (PathBuf::from("dir_a/b.rs"), false),
            (PathBuf::from("dir_b"), true),
            (PathBuf::from("dir_b/c.rs"), false),
            (PathBuf::from("d.rs"), false),
        ];
        let info = |i: usize| (rows[i].0.as_path(), rows[i].1);
        let mut state = TreeListState::new();

        // Plain click on a file selects it; plain click on a dir focuses it without selecting.
        state.handle_click(
            TreeRowClick {
                row: 1,
                secondary: false,
                modifiers: Modifiers::NONE,
            },
            rows.len(),
            info,
        );
        assert_eq!(state.selected_row, Some(1));
        assert_eq!(state.selected_files().iter().copied().collect::<Vec<_>>(), vec![1]);

        state.handle_click(
            TreeRowClick {
                row: 0,
                secondary: false,
                modifiers: Modifiers::NONE,
            },
            rows.len(),
            info,
        );
        assert_eq!(state.selected_row, Some(0));
        assert!(state.selected_files().is_empty());

        // Shift+Click from a directory to a file selects only file rows in the range.
        state.handle_click(
            TreeRowClick {
                row: 4,
                secondary: false,
                modifiers: Modifiers::SHIFT,
            },
            rows.len(),
            info,
        );
        assert_eq!(state.selected_row, Some(4));
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 4]
        );

        // Ctrl+Click toggles individual files and ignores directories without clearing selection.
        state.handle_click(
            TreeRowClick {
                row: 3,
                secondary: false,
                modifiers: Modifiers::COMMAND,
            },
            rows.len(),
            info,
        );
        assert_eq!(state.selected_row, Some(4));
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        state.handle_click(
            TreeRowClick {
                row: 2,
                secondary: false,
                modifiers: Modifiers::COMMAND,
            },
            rows.len(),
            info,
        );
        assert_eq!(state.selected_row, Some(2));
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 4]
        );

        // Ctrl+Shift+Click adds a range into the existing disjoint selection, skipping dirs.
        state.handle_click(
            TreeRowClick {
                row: 5,
                secondary: false,
                modifiers: Modifiers::COMMAND.plus(Modifiers::SHIFT),
            },
            rows.len(),
            info,
        );
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 4, 5]
        );

        // Right-clicking an already-selected file preserves multi-selection; right-clicking
        // a directory replaces selection with directory focus.
        state.handle_click(
            TreeRowClick {
                row: 4,
                secondary: true,
                modifiers: Modifiers::NONE,
            },
            rows.len(),
            info,
        );
        assert_eq!(state.selected_row, Some(4));
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 4, 5]
        );
        assert!(state.is_multi_context_menu(4));

        state.handle_click(
            TreeRowClick {
                row: 3,
                secondary: true,
                modifiers: Modifiers::NONE,
            },
            rows.len(),
            info,
        );
        assert_eq!(state.selected_row, Some(3));
        assert!(state.selected_files().is_empty());
        assert!(!state.is_multi_context_menu(3));
    }

    #[test]
    fn multi_select_keyboard_nav_ctrl_a_shift_ctrl_space_and_restore() {
        let ctx = eframe::egui::Context::default();
        let rows = [
            (PathBuf::from("dir"), true),
            (PathBuf::from("dir/a.rs"), false),
            (PathBuf::from("dir/b.rs"), false),
            (PathBuf::from("c.rs"), false),
        ];
        let info = |i: usize| (rows[i].0.as_path(), rows[i].1);
        let mut state = TreeListState::new();

        let send_key = |state: &mut TreeListState, key: Key, modifiers: Modifiers| {
            let input = test_support::key_input(key, modifiers);
            let _ = ctx.run(input, |ctx| {
                eframe::egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = state.handle_keyboard_nav(ui, false, rows.len(), 20.0, info);
                });
            });
        };

        // Ctrl+A selects all files (excluding directory) and focuses the first file.
        send_key(&mut state, Key::A, Modifiers::COMMAND);
        assert_eq!(state.selected_row, Some(1));
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        // Plain ArrowDown replaces selection with row 2.
        send_key(&mut state, Key::ArrowDown, Modifiers::NONE);
        assert_eq!(state.selected_row, Some(2));
        assert_eq!(state.selected_files().iter().copied().collect::<Vec<_>>(), vec![2]);

        // Shift+ArrowUp extends from anchor 2 up to dir 0 -> selects files {1, 2} only.
        send_key(&mut state, Key::ArrowUp, Modifiers::SHIFT);
        send_key(&mut state, Key::ArrowUp, Modifiers::SHIFT);
        assert_eq!(state.selected_row, Some(0));
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2]
        );

        // Ctrl+End moves focus caret to row 3 without changing selection; Ctrl+Space toggles it on.
        send_key(&mut state, Key::End, Modifiers::COMMAND);
        assert_eq!(state.selected_row, Some(3));
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2]
        );
        send_key(&mut state, Key::Space, Modifiers::COMMAND);
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        // Ctrl+Home moves caret to dir 0; Ctrl+Space on dir does not select it.
        send_key(&mut state, Key::Home, Modifiers::COMMAND);
        assert_eq!(state.selected_row, Some(0));
        send_key(&mut state, Key::Space, Modifiers::COMMAND);
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        // Filtering out `dir/b.rs` drops it from visible selected_files(), and unfiltering restores it.
        let filtered = [
            (PathBuf::from("dir"), true),
            (PathBuf::from("dir/a.rs"), false),
            (PathBuf::from("c.rs"), false),
        ];
        state.restore_selection(filtered.len(), |i| (filtered[i].0.as_path(), filtered[i].1));
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2]
        );
        state.restore_selection(rows.len(), info);
        assert_eq!(
            state.selected_files().iter().copied().collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            format_file_count_label("Open in External Editor", 0),
            "Open in External Editor"
        );
        assert_eq!(
            format_file_count_label("Open in External Editor", 1),
            "Open in External Editor (1 file)"
        );
        assert_eq!(
            format_file_count_label("Open in External Editor", 3),
            "Open in External Editor (3 files)"
        );
    }

    #[test]
    fn open_directory_helpers_resolve_deduplicate_and_report_status() {
        use std::cell::RefCell;
        use std::rc::Rc;

        assert_eq!(
            format_dir_count_label("Open Directory", "Open Directories", 0),
            "Open Directory"
        );
        assert_eq!(
            format_dir_count_label("Open Directory", "Open Directories", 1),
            "Open Directory"
        );
        assert_eq!(
            format_dir_count_label("Open Directory", "Open Directories", 3),
            "Open Directories (3)"
        );

        let root = tempfile::tempdir().unwrap();
        let sub_a = root.path().join("sub_a");
        let sub_b = root.path().join("sub_b");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();
        std::fs::write(sub_a.join("file1.rs"), "1").unwrap();

        // Directory rows map to themselves; file rows map to their parent directory.
        assert_eq!(
            existing_dir_for_row(root.path(), Path::new("sub_a"), true),
            Some(sub_a.clone())
        );
        assert_eq!(
            existing_dir_for_row(root.path(), Path::new("sub_a/file1.rs"), false),
            Some(sub_a.clone())
        );
        // Deleted files whose parent dir still exists still resolve to that parent dir.
        assert_eq!(
            existing_dir_for_row(root.path(), Path::new("sub_a/deleted.rs"), false),
            Some(sub_a.clone())
        );
        assert_eq!(
            existing_dir_for_row(root.path(), Path::new("top.rs"), false),
            Some(root.path().to_path_buf())
        );
        // Missing dirs, regular files treated as dirs, and unsafe relative paths resolve to None.
        assert_eq!(
            existing_dir_for_row(root.path(), Path::new("missing_dir"), true),
            None
        );
        assert_eq!(
            existing_dir_for_row(root.path(), Path::new("sub_a/file1.rs"), true),
            None
        );
        assert_eq!(
            existing_dir_for_row(root.path(), Path::new("missing_dir/a.rs"), false),
            None
        );
        assert_eq!(
            existing_dir_for_row(root.path(), Path::new("../escape"), false),
            None
        );
        assert_eq!(
            existing_dir_for_row(root.path(), Path::new(""), true),
            None
        );

        // Relative roots and trailing slashes clean `.` components without losing symlink-safety.
        let fake_cwd = Path::new("/workspace");
        assert_eq!(
            target_dir_for_row_with_cwd(Path::new("."), Path::new("top.rs"), false, Some(fake_cwd)),
            Some(PathBuf::from("/workspace"))
        );
        assert_eq!(
            target_dir_for_row_with_cwd(
                Path::new("./sub_a/"),
                Path::new("file1.rs"),
                false,
                Some(fake_cwd)
            ),
            Some(PathBuf::from("/workspace/sub_a"))
        );
        let root_with_trailing_slash = PathBuf::from(format!("{}/", root.path().display()));
        assert_eq!(
            existing_dir_for_row(&root_with_trailing_slash, Path::new("sub_a"), true),
            Some(sub_a.clone())
        );

        // Deduplicates in first-seen order while skipping missing directories.
        let unique = unique_existing_dirs_for_rows(
            root.path(),
            [
                (Path::new("sub_a/file1.rs"), false),
                (Path::new("sub_a/file2.rs"), false),
                (Path::new("missing/gone.rs"), false),
                (Path::new("sub_b"), true),
                (Path::new("top.rs"), false),
                (Path::new("sub_a"), true),
            ],
        );
        assert_eq!(unique, vec![sub_a.clone(), sub_b.clone(), root.path().to_path_buf()]);

        // Hooked system-default opener records calls and formats single/multi/missing/error status.
        let opened: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
        let opened_rec = Rc::clone(&opened);
        let _guard = crate::external_editor::install_system_default_test_hook(move |p| {
            opened_rec.borrow_mut().push(p.to_path_buf());
            Ok(())
        });

        let msg_single = open_directories_with_system_default(
            std::slice::from_ref(&sub_a),
            "none",
        );
        assert_eq!(msg_single, format!("Opened directory: {}", sub_a.display()));
        assert_eq!(*opened.borrow(), vec![sub_a.clone()]);

        opened.borrow_mut().clear();
        let msg_multi = open_directories_with_system_default(
            &[sub_a.clone(), sub_b.clone()],
            "none",
        );
        assert_eq!(msg_multi, "Opened 2 directories.");
        assert_eq!(*opened.borrow(), vec![sub_a.clone(), sub_b.clone()]);

        opened.borrow_mut().clear();
        let missing = root.path().join("missing_dir");
        let msg_partial = open_directories_with_system_default(
            &[sub_a.clone(), missing.clone()],
            "none",
        );
        assert_eq!(
            msg_partial,
            "Opened 1 directory (skipped 1 missing from disk)."
        );
        assert_eq!(*opened.borrow(), vec![sub_a.clone()]);

        let msg_none = open_directories_with_system_default(&[missing], "Nothing exists.");
        assert_eq!(msg_none, "Nothing exists.");
        drop(_guard);

        let _err_guard = crate::external_editor::install_system_default_test_hook(|p| {
            Err(format!("launch failed for {}", p.display()))
        });
        let msg_err = open_directories_with_system_default(std::slice::from_ref(&sub_a), "none");
        assert!(msg_err.contains("launch failed"));
        drop(_err_guard);

        let fail_target = sub_b.clone();
        let _partial_err_guard = crate::external_editor::install_system_default_test_hook(move |p| {
            if p == fail_target {
                Err("boom".into())
            } else {
                Ok(())
            }
        });
        let msg_partial_err =
            open_directories_with_system_default(&[sub_a, sub_b], "none");
        assert_eq!(msg_partial_err, "Opened 1 directory; errors: boom");
    }

    #[test]
    fn line_delta_layout_job_colors_and_batcher_streaming() {
        let palette = crate::theme::Palette::for_theme(crate::theme::ThemeId::Dark);
        let font = egui::FontId::proportional(11.0);

        let job = build_line_delta_layout_job(
            FileLineDelta::Lines {
                added: 10,
                removed: 20,
            },
            &palette,
            &font,
        );
        assert_eq!(job.text, "(+10, -20)");
        let plus_sec = job
            .sections
            .iter()
            .find(|s| &job.text[s.byte_range.clone()] == "+10")
            .expect("+10 section");
        let minus_sec = job
            .sections
            .iter()
            .find(|s| &job.text[s.byte_range.clone()] == "-20")
            .expect("-20 section");
        assert_eq!(plus_sec.format.color, palette.status_added);
        assert_eq!(minus_sec.format.color, palette.status_deleted);

        let bin_job = build_line_delta_layout_job(FileLineDelta::Binary, &palette, &font);
        assert_eq!(bin_job.text, "(binary)");
        assert_eq!(bin_job.sections[0].format.color, palette.muted);

        // Batcher flushes the first item immediately, buffers subsequent items until
        // push_many/finish() (using a large flush interval so preemption cannot flake),
        // and returns false after receiver drop.
        let ctx = egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let batcher = LineDeltaBatcher::with_flush_interval(tx, ctx.clone(), Duration::from_secs(60));
        assert!(batcher.push(
            PathBuf::from("a.rs"),
            FileLineDelta::Lines {
                added: 1,
                removed: 0,
            }
        ));
        match rx.try_recv().unwrap() {
            LineDeltaMsg::Batch(items) => assert_eq!(items.len(), 1),
            other => panic!("expected immediate first batch, got {other:?}"),
        }
        assert!(batcher.push(PathBuf::from("b.rs"), FileLineDelta::Binary));
        assert!(rx.try_recv().is_err(), "second item should stay buffered before flush interval");
        assert!(batcher.push_many(vec![(
            PathBuf::from("c.rs"),
            FileLineDelta::Lines {
                added: 0,
                removed: 4,
            }
        )]));
        match rx.try_recv().unwrap() {
            LineDeltaMsg::Batch(items) => assert_eq!(items.len(), 2),
            other => panic!("expected combined batch on push_many, got {other:?}"),
        }
        batcher.finish();
        assert!(matches!(rx.try_recv().unwrap(), LineDeltaMsg::Finished));
        drop(rx);
        assert!(!batcher.push_many(vec![(PathBuf::from("d.rs"), FileLineDelta::Binary)]));

        // Long filenames truncate cleanly before the inline delta without exceeding row width,
        // while extremely narrow viewports hide the delta to preserve the filename.
        crate::fonts::FontState::default().install(&ctx);
        let long_name = "very_long_directory_and_filename_that_must_truncate_cleanly.rs";
        let delta = FileLineDelta::Lines {
            added: 123,
            removed: 45,
        };
        let render_at_width = |width: f32| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 60.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let tree_font = crate::fonts::tree_font_metrics(ui, 13.0);
                        ui.horizontal(|ui| {
                            render_file_name_with_delta(
                                ui,
                                long_name,
                                palette.editor_text,
                                Some(delta),
                                &palette,
                                &tree_font,
                            );
                        });
                    });
                },
            )
        };
        let medium = render_at_width(240.0);
        let delta_rect = test_support::find_text_rect(&medium.shapes, &|t| t == "(+123, -45)")
            .expect("inline delta must remain visible alongside truncated long filename");
        assert!(
            delta_rect.max.x <= 240.0,
            "inline delta {delta_rect:?} must stay within the 240px row width"
        );
        assert!(
            test_support::find_text_rect(&medium.shapes, &|t| t.contains('…') || t.starts_with("very_long"))
                .is_some(),
            "truncated filename should be painted"
        );

        let tiny = render_at_width(70.0);
        assert!(
            test_support::find_text_rect(&tiny.shapes, &|t| t == "(+123, -45)").is_none(),
            "extremely narrow viewport should omit delta to prioritize filename"
        );
    }
}
