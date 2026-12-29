use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, CentralPanel, EventFilter, Id, Key, Label, Modifiers, RichText, ScrollArea,
    TopBottomPanel, Ui,
};

use crate::fonts::{tree_font_metrics, TreeFontMetrics};
#[cfg(test)]
use crate::git_log::GitLogMutationEvent;
use crate::git_log::{
    build_all_submodules_diff_request, build_header_rows, spawn_build_diff_request,
    spawn_git_log_preview, spawn_git_log_stream_with_mode, spawn_prepare_amend,
    spawn_prepare_inject, CommitEditBlockReason, CommitEditability, DiffTarget, GitLogCommit,
    GitLogEvent, GitLogGraphLine, GitLogLocalBranchesItem, GitLogMode, GitLogMutationHandle,
    GitLogMutationOutcome,
    GitLogPreviewResult, GitLogRow, GitLogStreamHandle, GitLogTaskHandle, PreparedAmendData,
    PreparedInjectData, SubmoduleInfo,
};
use crate::git_vcs::GitDiffRequest;
use crate::settings::{MAX_GIT_LOG_PREVIEW_HEIGHT, MIN_GIT_LOG_PREVIEW_HEIGHT};
use crate::theme::{Palette, ThemeId};

mod ansi;
mod modals;

#[cfg(test)]
mod tests;

pub(crate) use ansi::{cached_preview_galley, PreviewGalleyCache};
use ansi::{paint_log_row, RowPaintState};
pub use modals::AmendEditorConfig;
use modals::{
    AmendModalState, InjectModalState, MutationModalState, MutationStatus, SubmodulePickerState,
};

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(75);

pub struct GitLogOpenDiff {
    pub request: GitDiffRequest,
}

/// Action emitted by [`GitLogTab`] when the user activates a row that opens a
/// diff tab or replaces the current tab with an Android `repo` workspace view.
pub enum GitLogAction {
    OpenDiff(GitLogOpenDiff),
    OpenRepoTop(PathBuf),
}


enum RowTrigger {
    Select(usize),
    Activate(usize),
    ToggleBase(usize),
    CopyBranchName(usize, String),
    CopyCommitHash(usize),
    CopyShortHash(usize),
    Inject(usize),
    AmendMessage(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CommitEditActionState {
    pub(super) can_inject: bool,
    pub(super) inject_disabled_tip: Option<&'static str>,
    pub(super) can_amend: bool,
    pub(super) amend_disabled_tip: Option<&'static str>,
}


struct PendingAmendPrepare {
    generation: u64,
    commit_hash: String,
    theme_id: ThemeId,
    handle: GitLogTaskHandle<Result<PreparedAmendData, String>>,
}

struct PendingDiffOpen {
    generation: u64,
    handle: GitLogTaskHandle<Result<GitDiffRequest, String>>,
}

pub struct GitLogTab {
    id: Id,
    title: String,
    repo_root: PathBuf,
    subdir: Option<PathBuf>,
    mode: GitLogMode,
    show_local_branches: bool,
    rows: Vec<GitLogRow>,
    header_count: usize,
    graph_connector_seq: usize,
    separator_seq: usize,
    upstream_bases: HashSet<String>,
    commit_editability: CommitEditability,
    submodules: Vec<SubmoduleInfo>,
    commit_count: usize,
    elapsed_ms: f32,
    selected_row: Option<usize>,
    selected_key: Option<String>,
    user_selected: bool,
    pending_restore_key: Option<String>,
    base_target: Option<DiffTarget>,
    base_row_key: Option<String>,
    error: Option<String>,
    status_message: Option<String>,
    status_toast: crate::status_ui::StatusToastTracker,
    load_handle: Option<GitLogStreamHandle>,
    mutation_generation: u64,
    mutation_modal: Option<MutationModalState>,
    last_mutation_poll_pass: Option<(egui::ViewportId, u64)>,
    preview_generation: u64,
    preview_loaded_key: Option<String>,
    preview_debounce: Option<(String, Instant)>,
    preview_text: String,
    preview_galley_cache: PreviewGalleyCache,
    preview_handle: Option<GitLogTaskHandle<GitLogPreviewResult>>,
    inject_prep_rx: Option<GitLogTaskHandle<Result<PreparedInjectData, String>>>,
    amend_prep_generation: u64,
    pending_amend_prepare: Option<PendingAmendPrepare>,
    diff_open_generation: u64,
    pending_diff_open: Option<PendingDiffOpen>,
    ready_open_diff: Option<GitLogOpenDiff>,
    scroll_y: f32,
    pending_scroll_to: Option<f32>,
    pending_scroll_to_selected: bool,
    viewport_h: f32,
    last_row_stride: Option<f32>,
    submodule_picker: Option<SubmodulePickerState>,
    inject_modal: Option<InjectModalState>,
    amend_modal: Option<AmendModalState>,
    /// Preserves an applied `AmendModalState` while its `MutationModalState` runs so
    /// hook rejections, rebase failures, or user cancellations restore the user's draft.
    stashed_amend_modal: Option<(u64, AmendModalState)>,
    repo_changed: bool,
    open_context_menu_id: Option<Id>,
    pending_keyboard_menu: crate::context_menu::PendingKeyboardMenu,
    non_list_had_focus: bool,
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
        let load_handle = spawn_git_log_stream_with_mode(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            repo_root.clone(),
            subdir.clone(),
            GitLogMode::Standard,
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
            mode: GitLogMode::Standard,
            show_local_branches: false,
            rows: Vec::new(),
            header_count: 0,
            graph_connector_seq: 0,
            separator_seq: 0,
            upstream_bases: HashSet::new(),
            commit_editability: CommitEditability::Loading,
            submodules: Vec::new(),
            commit_count: 0,
            elapsed_ms: 0.0,
            selected_row: None,
            selected_key: None,
            user_selected: false,
            pending_restore_key: None,
            base_target: None,
            base_row_key: None,
            error: None,
            status_message: None,
            status_toast: crate::status_ui::StatusToastTracker::default(),
            load_handle: Some(load_handle),
            mutation_generation: 0,
            mutation_modal: None,
            last_mutation_poll_pass: None,
            preview_generation: 0,
            preview_loaded_key: None,
            preview_debounce: None,
            preview_text: String::new(),
            preview_galley_cache: None,
            preview_handle: None,
            inject_prep_rx: None,
            amend_prep_generation: 0,
            pending_amend_prepare: None,
            diff_open_generation: 0,
            pending_diff_open: None,
            ready_open_diff: None,
            scroll_y: 0.0,
            pending_scroll_to: None,
            pending_scroll_to_selected: false,
            viewport_h: 300.0,
            last_row_stride: None,
            submodule_picker: None,
            inject_modal: None,
            amend_modal: None,
            stashed_amend_modal: None,
            repo_changed: false,
            open_context_menu_id: None,
            pending_keyboard_menu: crate::context_menu::PendingKeyboardMenu::default(),
            non_list_had_focus: false,
        }
    }

    fn is_context_menu_open(&self) -> bool {
        self.open_context_menu_id.is_some()
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn with_custom_title(mut self, title: String) -> Self {
        self.title = title;
        self
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn subdir(&self) -> Option<&Path> {
        self.subdir.as_deref()
    }

    pub fn has_modal_open(&self) -> bool {
        self.submodule_picker.is_some()
            || self.inject_modal.is_some()
            || self.amend_modal.is_some()
            || self.mutation_modal.is_some()
    }

    /// Returns `true` when the Amend Commit Message editor (or a stashed draft
    /// awaiting failure/cancellation review) has unsaved edits.
    pub fn has_unsaved_changes(&self) -> bool {
        self.amend_modal
            .as_ref()
            .is_some_and(|modal| modal.editor.buf.is_dirty())
            || self
                .stashed_amend_modal
                .as_ref()
                .is_some_and(|(_, modal)| modal.editor.buf.is_dirty())
    }

    pub fn has_active_ime_preedit(&self) -> bool {
        self.amend_modal
            .as_ref()
            .is_some_and(|modal| modal.editor.has_ime_preedit())
    }

    /// Forces an immediate reload check if an Amend Commit Message draft is open
    /// in an external editor, so unsaved-close checks reflect just-saved edits.
    pub fn sync_external_amend_file(&mut self) {
        if let Some(modal) = &mut self.amend_modal {
            modal.sync_from_external_file(true);
        }
        if let Some((_, modal)) = &mut self.stashed_amend_modal {
            modal.sync_from_external_file(true);
        }
    }

    #[cfg(test)]
    pub(crate) fn open_test_amend_modal(&mut self, make_dirty: bool) {
        let commit = GitLogCommit {
            full_hash: "1234567890abcdef1234567890abcdef12345678".into(),
            short_hash: "1234567".into(),
            date: "2026-12-18".into(),
            author_email: "dev@example.com".into(),
            branches: Vec::new(),
            is_upstream_base: false,
            subject: "Initial commit".into(),
            graph_display: None,
            occurrence: 0,
        };
        let mut modal = AmendModalState::new(commit, "Initial commit\n", ThemeId::Dark);
        if make_dirty {
            modal.editor.replace_content("Edited commit message\n");
        }
        self.amend_modal = Some(modal);
    }

    #[cfg(test)]
    pub(crate) fn start_test_in_flight_mutation(&mut self) -> std::sync::mpsc::Sender<GitLogMutationEvent> {
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
        self.start_mutation(
            "Rebasing...".into(),
            "Running git rebase...".into(),
            GitLogMutationHandle::from_parts(rx, cancel),
        );
        tx
    }

    pub fn is_mutating(&self) -> bool {
        self.mutation_modal
            .as_ref()
            .is_some_and(|modal| modal.status.is_in_flight())
    }

    pub fn notify_close_blocked_by_mutation(&mut self) {
        const NOTICE: &str =
            "[Wait for the Git operation to finish or click Cancel before closing.]\n";
        if let Some(modal) = &mut self.mutation_modal {
            if !modal.log.ends_with(NOTICE) {
                modal.append_output(&format!("\n{NOTICE}"));
            }
        }
        self.set_status_message(
            "Wait for the Git operation to finish (or cancel it) before closing.",
        );
    }

    fn set_status_message(&mut self, msg: impl Into<String>) {
        self.status_message = Some(msg.into());
        self.status_toast.bump();
    }

    fn show_toast(&mut self, ui: &Ui, anchor_rect: egui::Rect, palette: &Palette) {
        let persist = self.inject_prep_rx.is_some()
            || self.pending_amend_prepare.is_some()
            || self.pending_diff_open.is_some();
        crate::status_ui::show_status_toast(
            ui,
            self.id,
            anchor_rect,
            &mut self.status_message,
            &mut self.status_toast,
            palette,
            persist,
        );
    }

    fn clear_pending_edit_preps(&mut self) {
        let had_prep = self.inject_prep_rx.is_some() || self.pending_amend_prepare.is_some();
        self.inject_prep_rx = None;
        self.pending_amend_prepare = None;
        if had_prep
            && matches!(
                self.status_message.as_deref(),
                Some("Checking uncommitted changes..." | "Checking commit for amend...")
            )
        {
            self.status_message = None;
        }
    }

    fn clear_pending_tasks(&mut self) {
        self.clear_pending_edit_preps();
        self.pending_diff_open = None;
        self.ready_open_diff = None;
    }

    fn start_mutation(
        &mut self,
        title: String,
        activity_label: String,
        handle: GitLogMutationHandle,
    ) {
        self.clear_pending_tasks();
        self.last_mutation_poll_pass = None;
        self.mutation_generation = self.mutation_generation.wrapping_add(1);
        self.mutation_modal = Some(MutationModalState::new(
            self.mutation_generation,
            title,
            activity_label,
            handle,
        ));
    }

    pub fn take_repo_changed(&mut self) -> bool {
        std::mem::take(&mut self.repo_changed)
    }

    fn clear_base_target(&mut self) {
        self.base_target = None;
        self.base_row_key = None;
    }

    fn switch_mode(&mut self, ctx: &egui::Context, next_mode: GitLogMode) {
        let prev_mode = self.mode;
        self.mode = next_mode;
        // Clear per-row occurrence pinning when changing modes so `[BASE]`
        // still highlights the matching commit in views without duplicates.
        self.base_row_key = None;
        if prev_mode == GitLogMode::LocalBranches && next_mode != GitLogMode::LocalBranches {
            if let Some(key) = &mut self.selected_key {
                if let Some(base) = strip_commit_occurrence_suffix(key) {
                    *key = base.to_owned();
                }
            }
            if let Some(key) = &mut self.pending_restore_key {
                if let Some(base) = strip_commit_occurrence_suffix(key) {
                    *key = base.to_owned();
                }
            }
        }
        // Reset vertical scroll (and queue an explicit ScrollArea offset of 0)
        // so switching away from a commit absent in the target mode lands at the
        // top even when the first batch arrives before an empty frame renders; if
        // the selected commit is present, `pending_scroll_to_selected` overrides it.
        self.scroll_y = 0.0;
        self.refresh(ctx);
        self.pending_scroll_to = Some(0.0);
    }

    fn toggle_mode(&mut self, ctx: &egui::Context) {
        if self.is_mutating() {
            return;
        }
        let next = if self.mode == GitLogMode::Graph {
            if self.show_local_branches {
                GitLogMode::LocalBranches
            } else {
                GitLogMode::Standard
            }
        } else {
            GitLogMode::Graph
        };
        self.switch_mode(ctx, next);
    }

    fn toggle_local_branches(&mut self, ctx: &egui::Context) {
        if self.is_mutating() || self.mode == GitLogMode::Graph {
            return;
        }
        self.show_local_branches = !self.show_local_branches;
        let next = if self.show_local_branches {
            GitLogMode::LocalBranches
        } else {
            GitLogMode::Standard
        };
        self.switch_mode(ctx, next);
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        self.load_handle = None;
        // Never promote a provisional `[Open repo]` fallback into a restore
        // target across refreshes or mode switches; clear the provisional key
        // and preserve any still-unresolved `pending_restore_key` so follow-up
        // refreshes before rows arrive neither lock onto `[Open repo]` nor wipe
        // an in-flight restore target.
        if self.selected_is_provisional_android_repo() {
            self.selected_key = self.pending_restore_key.clone();
        } else if self.selected_row.is_some() {
            self.pending_restore_key = self.selected_key.clone();
        }
        let old_header_count = self.header_count;
        self.rows.clear();
        self.header_count = 0;
        self.graph_connector_seq = 0;
        self.separator_seq = 0;
        // Strip the outgoing header height before clearing `header_count` so
        // `GitLogEvent::Meta` re-adding the same headers does not shift `scroll_y` down.
        if old_header_count > 0 && self.scroll_y > 0.0 {
            if let Some(stride) = self.last_row_stride {
                self.scroll_y = (self.scroll_y - old_header_count as f32 * stride).max(0.0);
            }
        }
        self.upstream_bases.clear();
        self.commit_editability = CommitEditability::Loading;
        self.submodules.clear();
        self.commit_count = 0;
        self.selected_row = None;
        self.user_selected = false;
        self.error = None;
        self.status_message = None;
        self.preview_loaded_key = None;
        self.preview_debounce = None;
        self.preview_text.clear();
        self.preview_galley_cache = None;
        self.preview_handle = None;
        self.clear_pending_tasks();
        self.pending_scroll_to = None;
        self.pending_scroll_to_selected = false;
        self.pending_keyboard_menu.clear();
        self.load_handle = Some(spawn_git_log_stream_with_mode(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.repo_root.clone(),
            self.subdir.clone(),
            self.mode,
        ));
    }

    fn switch_repo(&mut self, ctx: &egui::Context, new_root: PathBuf) {
        if self.is_mutating() {
            return;
        }
        self.load_handle = None;
        self.repo_root = new_root;
        self.subdir = None;
        self.title = format_tab_title(&self.repo_root, None);
        self.rows.clear();
        self.header_count = 0;
        self.graph_connector_seq = 0;
        self.separator_seq = 0;
        self.upstream_bases.clear();
        self.commit_editability = CommitEditability::Loading;
        self.submodules.clear();
        self.commit_count = 0;
        self.selected_row = None;
        self.selected_key = None;
        self.user_selected = false;
        self.pending_restore_key = None;
        self.clear_base_target();
        self.error = None;
        self.status_message = None;
        self.preview_loaded_key = None;
        self.preview_debounce = None;
        self.preview_text.clear();
        self.preview_galley_cache = None;
        self.preview_handle = None;
        self.clear_pending_tasks();
        self.scroll_y = 0.0;
        self.pending_scroll_to = None;
        self.pending_scroll_to_selected = false;
        self.submodule_picker = None;
        self.inject_modal = None;
        self.amend_modal = None;
        self.stashed_amend_modal = None;
        self.mutation_modal = None;
        self.last_mutation_poll_pass = None;
        self.repo_changed = true;
        self.pending_keyboard_menu.clear();
        self.load_handle = Some(spawn_git_log_stream_with_mode(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.repo_root.clone(),
            None,
            self.mode,
        ));
    }

    fn apply_local_branches_replace(
        &mut self,
        items: Vec<GitLogLocalBranchesItem>,
        is_final: bool,
    ) {
        let prev_selected_row = self.selected_row;
        let prev_selected_key = self.selected_key.clone();
        let prev_in_headers = prev_selected_row.is_some_and(|i| i < self.header_count);

        self.rows.truncate(self.header_count);
        self.separator_seq = 0;
        let mut new_commit_count = 0usize;
        for item in items {
            match item {
                GitLogLocalBranchesItem::Commit(mut commit) => {
                    if self.upstream_bases.contains(&commit.full_hash) {
                        commit.is_upstream_base = true;
                    }
                    self.rows.push(GitLogRow::Commit(Box::new(commit)));
                    new_commit_count += 1;
                }
                GitLogLocalBranchesItem::Separator => {
                    let line_index = self.separator_seq;
                    self.separator_seq += 1;
                    self.rows.push(GitLogRow::Separator { line_index });
                }
            }
        }
        self.commit_count = new_commit_count;

        if let Some(restore_key) = self.pending_restore_key.clone() {
            let tail = &self.rows[self.header_count..];
            let matched = tail
                .iter()
                .position(|r| r.is_selectable() && r.stable_key() == restore_key)
                .or_else(|| {
                    // Only fall back from `commit:<hash>#<occ>` to occurrence 0 on
                    // the final replacement so a `HEAD`-only preview cannot
                    // prematurely pin a different duplicate occurrence.
                    is_final
                        .then(|| strip_commit_occurrence_suffix(&restore_key))
                        .flatten()
                        .and_then(|base| {
                            tail.iter()
                                .position(|r| r.is_selectable() && r.stable_key() == base)
                        })
                });
            if let Some(rel) = matched {
                self.pending_restore_key = None;
                self.user_selected = true;
                self.set_selected_row(Some(self.header_count + rel));
                self.pending_scroll_to_selected = true;
                return;
            }
        }

        if prev_in_headers && !self.selected_is_provisional_android_repo() {
            return;
        }

        if self.user_selected {
            if let Some(key) = prev_selected_key {
                if let Some(pos) = self
                    .rows
                    .iter()
                    .position(|r| r.is_selectable() && r.stable_key() == key)
                {
                    if prev_selected_row != Some(pos) {
                        self.set_selected_row(Some(pos));
                        self.pending_scroll_to_selected = true;
                    }
                    return;
                }
            }
        }

        // Before an explicit user selection, keep focus synced with the default
        // selectable row so replacing a `HEAD` preview never leaves a stale index
        // or key pointing at a different row. If a previously user-selected row
        // vanished, scroll the fallback row into view as well.
        let first = self.default_selectable_row();
        self.set_selected_row(first);
        if self.user_selected && first.is_some() && prev_selected_row != first {
            self.pending_scroll_to_selected = true;
        }
    }

    fn first_selectable_row(&self) -> Option<usize> {
        self.rows.iter().position(GitLogRow::is_selectable)
    }

    /// Returns the row selected by default before explicit user interaction:
    /// skips `[Open repo]` when another selectable row exists so `Enter` right
    /// after opening Git log still opens `[Local changes]` or the latest commit,
    /// while pressing `Up` reaches `[Open repo]`.
    fn default_selectable_row(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| r.is_selectable() && !matches!(r, GitLogRow::AndroidRepo(_)))
            .or_else(|| self.first_selectable_row())
    }

    /// Returns `true` when selection only landed on `[Open repo]` as an empty-list
    /// fallback before any user interaction (e.g. `Meta` arrived ahead of commits).
    fn selected_is_provisional_android_repo(&self) -> bool {
        !self.user_selected
            && self
                .selected_row
                .and_then(|i| self.rows.get(i))
                .is_some_and(|r| matches!(r, GitLogRow::AndroidRepo(_)))
    }

    fn set_selected_row(&mut self, row: Option<usize>) {
        self.selected_row =
            row.filter(|&i| self.rows.get(i).is_some_and(GitLogRow::is_selectable));
        self.selected_key = self
            .selected_row
            .and_then(|i| self.rows.get(i))
            .map(GitLogRow::stable_key);
        self.pending_keyboard_menu.clear();
    }

    fn apply_post_batch_selection(&mut self, start_idx: usize) {
        if let Some(restore_key) = self.pending_restore_key.clone() {
            if let Some(rel) = self.rows[start_idx..]
                .iter()
                .position(|r| r.is_selectable() && r.stable_key() == restore_key)
            {
                self.pending_restore_key = None;
                self.user_selected = true;
                self.set_selected_row(Some(start_idx + rel));
                self.pending_scroll_to_selected = true;
            } else if self.selected_row.is_none() || self.selected_is_provisional_android_repo() {
                let first = self.default_selectable_row();
                self.set_selected_row(first);
            }
        } else if self.selected_row.is_none() || self.selected_is_provisional_android_repo() {
            let first = self.default_selectable_row();
            self.set_selected_row(first);
        }
    }

    /// Drains the bounded mutation output buffer and outcome immediately (without
    /// per-pass deduplication) so close checks observe completed outcomes promptly.
    pub(crate) fn poll_mutation(&mut self, ctx: &egui::Context) {
        self.poll_mutation_inner(ctx, false);
    }

    /// Polls at most once per egui pass during rendering so showing both the tab
    /// body and its modal does not drain the mutation buffer twice in one pass.
    pub(super) fn poll_mutation_for_frame(&mut self, ctx: &egui::Context) {
        self.poll_mutation_inner(ctx, true);
    }

    fn poll_mutation_inner(&mut self, ctx: &egui::Context, skip_if_polled_this_pass: bool) {
        enum PollOutcome {
            None,
            Succeeded(String),
            SucceededWithWarnings(String),
            FinishedOpen,
        }

        if self.mutation_modal.is_none() {
            return;
        }
        let pass_key = (ctx.viewport_id(), ctx.cumulative_pass_nr());
        if skip_if_polled_this_pass && self.last_mutation_poll_pass == Some(pass_key) {
            return;
        }
        self.last_mutation_poll_pass = Some(pass_key);

        let mut outcome = PollOutcome::None;
        if let Some(modal) = &mut self.mutation_modal {
            if let Some(handle) = modal.handle.take() {
                handle.clear_repaint_pending();
                let mut drain = handle.drain_pending();
                let keep_handle = match drain.outcome {
                    Some(GitLogMutationOutcome::Succeeded {
                        summary,
                        has_warnings: false,
                    }) => {
                        outcome = PollOutcome::Succeeded(summary);
                        false
                    }
                    Some(GitLogMutationOutcome::Succeeded {
                        summary,
                        has_warnings: true,
                    }) => {
                        modal.status = MutationStatus::SucceededWithWarnings(summary.clone());
                        modal.scroll_to_bottom = true;
                        outcome = PollOutcome::SucceededWithWarnings(summary);
                        false
                    }
                    Some(GitLogMutationOutcome::Cancelled(msg)) => {
                        modal.status = MutationStatus::Cancelled(msg);
                        modal.scroll_to_bottom = true;
                        outcome = PollOutcome::FinishedOpen;
                        false
                    }
                    Some(GitLogMutationOutcome::Failed(err)) => {
                        modal.status = MutationStatus::Failed(err);
                        modal.scroll_to_bottom = true;
                        outcome = PollOutcome::FinishedOpen;
                        false
                    }
                    None if drain.disconnected => {
                        let err = "Git operation worker terminated unexpectedly.".to_owned();
                        drain.chunks.push(format!("{err}\n"));
                        modal.status = MutationStatus::Failed(err);
                        modal.scroll_to_bottom = true;
                        outcome = PollOutcome::FinishedOpen;
                        false
                    }
                    None => true,
                };
                if !matches!(outcome, PollOutcome::Succeeded(_)) {
                    if drain.dropped_earlier {
                        modal.replace_with_truncated_batch(&drain.chunks);
                    } else if !drain.chunks.is_empty() {
                        modal.append_batch(&drain.chunks);
                    }
                }
                if keep_handle {
                    modal.handle = Some(handle);
                }
            }
        }

        match outcome {
            PollOutcome::None => {}
            PollOutcome::Succeeded(msg) => {
                self.stashed_amend_modal = None;
                self.mutation_modal = None;
                self.refresh(ctx);
                self.set_status_message(msg);
                ctx.request_repaint();
            }
            PollOutcome::SucceededWithWarnings(msg) => {
                self.stashed_amend_modal = None;
                self.refresh(ctx);
                self.set_status_message(msg);
                ctx.request_repaint();
            }
            PollOutcome::FinishedOpen => {
                self.refresh(ctx);
                ctx.request_repaint();
            }
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        self.poll_mutation_for_frame(ctx);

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
                GitLogEvent::Editability(editability) => {
                    self.commit_editability = editability;
                }
                GitLogEvent::Meta {
                    android_repo,
                    main_dirty,
                    parent_repo,
                    submodules,
                } => {
                    let new_headers =
                        build_header_rows(android_repo, main_dirty, parent_repo, &submodules);
                    let old_header_count = self.header_count;
                    let new_header_count = new_headers.len();
                    self.rows.splice(0..old_header_count, new_headers);
                    self.header_count = new_header_count;
                    self.submodules = submodules;
                    self.pending_keyboard_menu.clear();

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
                    // while pending_restore_key is still unresolved (or before any user selection),
                    // keep provisional/initial focus on the default row (skipping [Open repo] when
                    // another selectable row exists); otherwise keep the user's selected row stable
                    // across header insertion.
                    if let Some(restore_key) = self.pending_restore_key.clone() {
                        if let Some(pos) = self.rows[..new_header_count]
                            .iter()
                            .position(|r| r.is_selectable() && r.stable_key() == restore_key)
                        {
                            self.pending_restore_key = None;
                            self.user_selected = true;
                            self.set_selected_row(Some(pos));
                            self.pending_scroll_to_selected = true;
                        } else {
                            let first = self.default_selectable_row();
                            self.set_selected_row(first);
                        }
                    } else if !self.user_selected {
                        let first = self.default_selectable_row();
                        self.set_selected_row(first);
                    } else if let Some(idx) = self.selected_row {
                        if idx >= old_header_count {
                            let shifted = idx - old_header_count + new_header_count;
                            self.set_selected_row(Some(shifted));
                        } else if let Some(key) = self.selected_key.clone() {
                            let restored = self
                                .rows
                                .iter()
                                .position(|r| r.is_selectable() && r.stable_key() == key)
                                .or_else(|| self.default_selectable_row());
                            self.set_selected_row(restored);
                        }
                    } else {
                        let first = self.default_selectable_row();
                        self.set_selected_row(first);
                    }
                }
                GitLogEvent::CommitsBatch(batch) => {
                    let start_idx = self.rows.len();
                    for mut commit in batch {
                        if self.upstream_bases.contains(&commit.full_hash) {
                            commit.is_upstream_base = true;
                        }
                        self.rows.push(GitLogRow::Commit(Box::new(commit)));
                        self.commit_count += 1;
                    }
                    self.apply_post_batch_selection(start_idx);
                }
                GitLogEvent::GraphBatch(batch) => {
                    let start_idx = self.rows.len();
                    for line in batch {
                        match line {
                            GitLogGraphLine::Commit(mut commit) => {
                                if self.upstream_bases.contains(&commit.full_hash) {
                                    commit.is_upstream_base = true;
                                }
                                self.rows.push(GitLogRow::Commit(Box::new(commit)));
                                self.commit_count += 1;
                            }
                            GitLogGraphLine::Connector(ansi_text) => {
                                let line_index = self.graph_connector_seq;
                                self.graph_connector_seq += 1;
                                self.rows.push(GitLogRow::GraphConnector {
                                    line_index,
                                    ansi_text,
                                });
                            }
                        }
                    }
                    self.apply_post_batch_selection(start_idx);
                }
                GitLogEvent::LocalBranchesReplace { items, is_final } => {
                    self.apply_local_branches_replace(items, is_final);
                }
                GitLogEvent::Error(err) => {
                    self.error = Some(err);
                    self.pending_restore_key = None;
                    finished = true;
                }
                GitLogEvent::Done { elapsed_ms } => {
                    self.elapsed_ms = elapsed_ms;
                    if self.pending_restore_key.take().is_some() && self.scroll_y > 0.0 {
                        self.pending_scroll_to.get_or_insert(self.scroll_y);
                    }
                    finished = true;
                    if let Some(base) = &self.base_target {
                        let still_exists = self
                            .rows
                            .iter()
                            .any(|r| r.diff_target().as_ref() == Some(base));
                        if !still_exists {
                            self.clear_base_target();
                        } else if let Some(key) = &self.base_row_key {
                            let key_exists = self.rows.iter().any(|r| r.stable_key() == *key);
                            if !key_exists {
                                self.base_row_key = None;
                            }
                        }
                    }
                }
            }
        }

        if finished {
            self.load_handle = None;
            if self.commit_editability == CommitEditability::Loading {
                self.commit_editability = CommitEditability::Unknown;
            }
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
                    self.preview_text = "Preview worker terminated unexpectedly.".into();
                    self.preview_galley_cache = None;
                }
            }
        }

        if let Some(handle) = &self.inject_prep_rx {
            match handle.rx.try_recv() {
                Ok(Ok(prepared)) => {
                    self.inject_prep_rx = None;
                    if !self.has_modal_open() {
                        self.pending_amend_prepare = None;
                        self.pending_diff_open = None;
                        self.ready_open_diff = None;
                        self.status_message = None;
                        self.inject_modal = Some(InjectModalState::new(prepared));
                    }
                    ctx.request_repaint();
                }
                Ok(Err(err)) => {
                    self.inject_prep_rx = None;
                    self.set_status_message(err);
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.inject_prep_rx = None;
                    self.set_status_message("Failed to inspect uncommitted files.");
                }
            }
        }

        if let Some(pending) = &self.pending_amend_prepare {
            let generation = pending.generation;
            let theme_id = pending.theme_id;
            match pending.handle.rx.try_recv() {
                Ok(Ok(prepared)) => {
                    self.pending_amend_prepare = None;
                    if generation == self.amend_prep_generation && !self.has_modal_open() {
                        self.inject_prep_rx = None;
                        self.pending_diff_open = None;
                        self.ready_open_diff = None;
                        self.status_message = None;
                        self.amend_modal = Some(AmendModalState::new(
                            prepared.commit,
                            &prepared.message,
                            theme_id,
                        ));
                    }
                    ctx.request_repaint();
                }
                Ok(Err(err)) => {
                    self.pending_amend_prepare = None;
                    if generation == self.amend_prep_generation && !err.is_empty() {
                        self.set_status_message(err);
                    }
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.pending_amend_prepare = None;
                    if generation == self.amend_prep_generation {
                        self.set_status_message("Failed to inspect commit for amend.");
                        ctx.request_repaint();
                    }
                }
            }
        }

        if let Some(pending) = &self.pending_diff_open {
            let generation = pending.generation;
            match pending.handle.rx.try_recv() {
                Ok(Ok(request)) => {
                    self.pending_diff_open = None;
                    if generation == self.diff_open_generation {
                        self.status_message = None;
                        self.ready_open_diff = Some(GitLogOpenDiff { request });
                    }
                    ctx.request_repaint();
                }
                Ok(Err(err)) => {
                    self.pending_diff_open = None;
                    if generation == self.diff_open_generation && !err.is_empty() {
                        self.set_status_message(err);
                    }
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.pending_diff_open = None;
                    if generation == self.diff_open_generation {
                        self.set_status_message("Failed to prepare diff request.");
                        ctx.request_repaint();
                    }
                }
            }
        }
    }

    fn ensure_preview_for_selection(&mut self, ctx: &egui::Context) {
        let Some(idx) = self.selected_row else {
            self.preview_loaded_key = None;
            self.preview_debounce = None;
            self.preview_text.clear();
            self.preview_galley_cache = None;
            self.preview_handle = None;
            return;
        };
        let Some(row) = self.rows.get(idx) else {
            return;
        };
        // Defer loading `[Open repo]` preview while the log is still streaming
        // and `[Open repo]` is only provisionally selected, so arriving commits
        // or `[Local changes]` load immediately without a flash or debounce.
        if self.load_handle.is_some() && self.selected_is_provisional_android_repo() {
            self.preview_debounce = None;
            return;
        }
        let key = row.stable_key();
        if self.preview_loaded_key.as_deref() == Some(key.as_str()) {
            self.preview_debounce = None;
            return;
        }
        // Load immediately on initial selection; debounce rapid selection changes
        // (e.g. holding ArrowDown) and cancel any superseded preview worker so only
        // the settled row runs `git show`. Clear `preview_loaded_key` when cancelling
        // an in-flight worker so bouncing back within the debounce window reloads it.
        if self.preview_loaded_key.is_some() || self.preview_debounce.is_some() {
            let now = Instant::now();
            match &self.preview_debounce {
                Some((pending_key, deadline)) if *pending_key == key => {
                    if now < *deadline {
                        ctx.request_repaint_after(*deadline - now);
                        return;
                    }
                }
                _ => {
                    if self.preview_handle.take().is_some() {
                        self.preview_loaded_key = None;
                    }
                    self.preview_debounce = Some((key, now + PREVIEW_DEBOUNCE));
                    ctx.request_repaint_after(PREVIEW_DEBOUNCE);
                    return;
                }
            }
        }
        self.preview_debounce = None;
        self.preview_loaded_key = Some(key);
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview_text = "Loading preview...".into();
        self.preview_galley_cache = None;
        self.preview_handle = None;
        self.preview_handle = Some(spawn_git_log_preview(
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
        self.pending_restore_key = None;
        self.user_selected = true;
        let Some(target) = row.diff_target() else {
            self.set_status_message(
                "Base selection is only available on commits and [Local changes].",
            );
            return;
        };
        let row_key = row.stable_key();
        if self.base_target.as_ref() == Some(&target) {
            self.clear_base_target();
            self.set_status_message("Cleared base commit.");
        } else {
            let label = target.short_label().to_owned();
            self.base_target = Some(target);
            self.base_row_key = Some(row_key);
            self.set_status_message(format!(
                "Base set to {label}. Select another commit and press Enter for inclusive diff."
            ));
        }
    }

    fn activate_row(&mut self, ctx: &egui::Context, idx: usize) -> Option<GitLogAction> {
        let row = self.rows.get(idx)?.clone();
        match row {
            GitLogRow::AndroidRepo(repo_top) => {
                if self.is_mutating() || self.has_modal_open() {
                    return None;
                }
                self.clear_pending_tasks();
                Some(GitLogAction::OpenRepoTop(repo_top))
            }
            GitLogRow::SubmodulesMenu => {
                if !self.submodules.is_empty() {
                    self.clear_pending_tasks();
                    self.submodule_picker = Some(SubmodulePickerState {
                        selected: 0,
                        request_focus: true,
                    });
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
                self.clear_pending_tasks();
                let request = build_all_submodules_diff_request(&self.repo_root);
                self.clear_base_target();
                Some(GitLogAction::OpenDiff(GitLogOpenDiff { request }))
            }
            GitLogRow::GraphConnector { .. } | GitLogRow::Separator { .. } => None,
            GitLogRow::LocalChanges | GitLogRow::Commit(_) => {
                let target = row.diff_target()?;
                let base = self.base_target.take();
                self.base_row_key = None;
                self.diff_open_generation = self.diff_open_generation.wrapping_add(1);
                self.clear_pending_tasks();
                self.pending_diff_open = Some(PendingDiffOpen {
                    generation: self.diff_open_generation,
                    handle: spawn_build_diff_request(
                        crate::RepaintNotifier::from_ctx(ctx.clone()),
                        self.repo_root.clone(),
                        base,
                        target,
                    ),
                });
                None
            }
        }
    }

    fn selected_commit(&self) -> Option<&GitLogCommit> {
        self.selected_row
            .and_then(|i| self.rows.get(i))
            .and_then(|r| match r {
                GitLogRow::Commit(c) => Some(c.as_ref()),
                _ => None,
            })
    }

    pub(super) fn commit_edit_action_state(
        &self,
        commit: Option<&GitLogCommit>,
    ) -> CommitEditActionState {
        if self.is_mutating() {
            return CommitEditActionState {
                can_inject: false,
                inject_disabled_tip: Some("A Git operation is already in progress"),
                can_amend: false,
                amend_disabled_tip: Some("A Git operation is already in progress"),
            };
        }
        let Some(commit) = commit else {
            return CommitEditActionState {
                can_inject: false,
                inject_disabled_tip: Some(
                    "Select a local commit to inject uncommitted changes into",
                ),
                can_amend: false,
                amend_disabled_tip: Some("Select a local commit to edit its commit message"),
            };
        };
        match self.commit_editability.block_reason(&commit.full_hash) {
            None => {
                let is_preparing_inject = self.inject_prep_rx.is_some();
                let is_preparing_amend = self
                    .pending_amend_prepare
                    .as_ref()
                    .is_some_and(|pending| pending.commit_hash == commit.full_hash);
                CommitEditActionState {
                    can_inject: !is_preparing_inject,
                    inject_disabled_tip: is_preparing_inject
                        .then_some("Checking uncommitted changes..."),
                    can_amend: !is_preparing_amend,
                    amend_disabled_tip: is_preparing_amend
                        .then_some("Checking commit for amend..."),
                }
            }
            Some(CommitEditBlockReason::OnRemote) => CommitEditActionState {
                can_inject: false,
                inject_disabled_tip: Some("Cannot inject into commits already pushed to remote"),
                can_amend: false,
                amend_disabled_tip: Some(
                    "Cannot amend commit message of commits already pushed to remote",
                ),
            },
            Some(CommitEditBlockReason::MergeInRebaseRange) => CommitEditActionState {
                can_inject: false,
                inject_disabled_tip: Some(
                    "Cannot inject into this commit because the rebase range contains merge commits",
                ),
                can_amend: false,
                amend_disabled_tip: Some(
                    "Cannot amend this commit message because the rebase range contains merge commits",
                ),
            },
            Some(CommitEditBlockReason::NotOnHead) => CommitEditActionState {
                can_inject: false,
                inject_disabled_tip: Some(
                    "Cannot inject into commits not on the current HEAD branch",
                ),
                can_amend: false,
                amend_disabled_tip: Some(
                    "Cannot amend commit message of commits not on the current HEAD branch",
                ),
            },
            Some(CommitEditBlockReason::Loading) => CommitEditActionState {
                can_inject: false,
                inject_disabled_tip: Some("Checking whether this commit can be edited..."),
                can_amend: false,
                amend_disabled_tip: Some("Checking whether this commit can be edited..."),
            },
            Some(CommitEditBlockReason::Unknown) => CommitEditActionState {
                can_inject: false,
                inject_disabled_tip: Some(
                    "Could not verify whether this commit can be safely modified",
                ),
                can_amend: false,
                amend_disabled_tip: Some(
                    "Could not verify whether this commit can be safely modified",
                ),
            },
        }
    }

    fn known_edit_block_message(&self, idx: usize, is_inject: bool) -> Option<&'static str> {
        let GitLogRow::Commit(commit) = self.rows.get(idx)? else {
            return None;
        };
        let reason = self.commit_editability.block_reason(&commit.full_hash)?;
        if !matches!(
            reason,
            CommitEditBlockReason::OnRemote
                | CommitEditBlockReason::MergeInRebaseRange
                | CommitEditBlockReason::NotOnHead
        ) {
            return None;
        }
        let state = self.commit_edit_action_state(Some(commit));
        if is_inject {
            state.inject_disabled_tip
        } else {
            state.amend_disabled_tip
        }
    }

    fn start_inject_for_row(&mut self, ctx: &egui::Context, idx: usize) {
        if self.mutation_modal.is_some() {
            return;
        }
        let Some(GitLogRow::Commit(commit)) = self.rows.get(idx).cloned() else {
            self.clear_pending_edit_preps();
            self.set_status_message("Select a commit to inject local changes into.");
            return;
        };
        if self.inject_prep_rx.is_some() {
            return;
        }
        self.clear_pending_tasks();
        self.set_status_message("Checking uncommitted changes...");
        self.inject_prep_rx = Some(spawn_prepare_inject(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.repo_root.clone(),
            *commit,
        ));
    }

    fn start_amend_for_row(&mut self, ctx: &egui::Context, idx: usize, theme_id: ThemeId) {
        if self.mutation_modal.is_some() {
            return;
        }
        let Some(GitLogRow::Commit(commit)) = self.rows.get(idx).cloned() else {
            self.clear_pending_edit_preps();
            self.set_status_message("Select a commit to amend its message.");
            return;
        };
        if let Some(pending) = &self.pending_amend_prepare {
            if pending.commit_hash == commit.full_hash {
                return;
            }
            // Cancel and replace an in-flight prep for a different commit so the
            // user's latest selection wins instead of opening the earlier row.
            self.pending_amend_prepare = None;
        }
        self.clear_pending_tasks();
        self.amend_prep_generation = self.amend_prep_generation.wrapping_add(1);
        self.set_status_message("Checking commit for amend...");
        self.pending_amend_prepare = Some(PendingAmendPrepare {
            generation: self.amend_prep_generation,
            commit_hash: commit.full_hash.clone(),
            theme_id,
            handle: spawn_prepare_amend(
                crate::RepaintNotifier::from_ctx(ctx.clone()),
                self.repo_root.clone(),
                *commit,
            ),
        });
    }

    /// Draws the toolbar chrome, persisted-height bottom preview panel, and commit
    /// list background without text while custom startup fonts are loading, while
    /// continuing to poll background Git log streaming.
    pub fn show_loading_chrome(&mut self, ui: &mut Ui, palette: &Palette, preview_height: f32) {
        self.poll_background(ui.ctx());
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

    pub fn show(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        tree_font_size: f32,
        font_generation: u64,
        preview_height: &mut f32,
        shortcuts_enabled: bool,
    ) -> Option<GitLogAction> {
        let toast_anchor_rect = ui.available_rect_before_wrap();
        self.poll_background(ui.ctx());
        self.ensure_preview_for_selection(ui.ctx());
        if ui.is_enabled() && shortcuts_enabled {
            crate::context_menu::lock_focus_if_open(ui.ctx(), self.open_context_menu_id);
        } else {
            self.pending_keyboard_menu.clear();
            crate::context_menu::clear_open_context_menu(ui.ctx(), &mut self.open_context_menu_id);
        }

        let popup_open =
            egui::Popup::is_any_open(ui.ctx()) || self.is_context_menu_open();
        if shortcuts_enabled && !self.has_modal_open() && !popup_open {
            if crate::refresh_shortcut_pressed(ui) {
                self.refresh(ui.ctx());
            } else if ui.is_enabled()
                && self.mode != GitLogMode::Graph
                && ui.input_mut(|i| {
                    crate::consume_exact_binding(i, &[(Modifiers::COMMAND, Key::B, ())]).is_some()
                })
            {
                self.toggle_local_branches(ui.ctx());
            } else if ui.is_enabled()
                && ui.input_mut(|i| {
                    crate::consume_exact_binding(i, &[(Modifiers::COMMAND, Key::G, ())]).is_some()
                })
            {
                self.toggle_mode(ui.ctx());
            }
        }

        self.show_toolbar(ui, palette);

        if let Some(err) = &self.error {
            self.pending_keyboard_menu.clear();
            crate::context_menu::clear_open_context_menu(ui.ctx(), &mut self.open_context_menu_id);
            ui.colored_label(palette.status_error, err);
            self.show_toast(ui, toast_anchor_rect, palette);
            return None;
        }

        let metrics = tree_font_metrics(ui, tree_font_size);

        // Resizable bottom preview pane with height persisted in Settings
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

        let trigger = self.show_commit_list(ui, palette, &metrics, shortcuts_enabled);

        let mut action = self.ready_open_diff.take().map(GitLogAction::OpenDiff);
        if let Some(trig) = trigger {
            self.pending_restore_key = None;
            self.pending_scroll_to_selected = false;
            self.user_selected = true;
            match trig {
                RowTrigger::Select(idx) => self.set_selected_row(Some(idx)),
                RowTrigger::Activate(idx) => {
                    self.set_selected_row(Some(idx));
                    action = self.activate_row(ui.ctx(), idx);
                }
                RowTrigger::ToggleBase(idx) => {
                    self.set_selected_row(Some(idx));
                    self.toggle_base_on_selected();
                }
                RowTrigger::CopyBranchName(idx, branch) => {
                    self.set_selected_row(Some(idx));
                    ui.ctx().copy_text(branch.clone());
                    self.set_status_message(format!("Copied branch name: {branch}"));
                }
                RowTrigger::CopyCommitHash(idx) => {
                    self.set_selected_row(Some(idx));
                    if let Some(GitLogRow::Commit(commit)) = self.rows.get(idx) {
                        let hash = commit.full_hash.clone();
                        ui.ctx().copy_text(hash.clone());
                        self.set_status_message(format!("Copied commit hash: {hash}"));
                    }
                }
                RowTrigger::CopyShortHash(idx) => {
                    self.set_selected_row(Some(idx));
                    if let Some(GitLogRow::Commit(commit)) = self.rows.get(idx) {
                        let hash = commit.short_hash.clone();
                        ui.ctx().copy_text(hash.clone());
                        self.set_status_message(format!("Copied short hash: {hash}"));
                    }
                }
                RowTrigger::Inject(idx) => {
                    self.set_selected_row(Some(idx));
                    action = None;
                    self.start_inject_for_row(ui.ctx(), idx);
                }
                RowTrigger::AmendMessage(idx) => {
                    self.set_selected_row(Some(idx));
                    action = None;
                    self.start_amend_for_row(ui.ctx(), idx, palette.id);
                }
            }
        }

        // Refresh preview immediately if selection changed this frame.
        self.ensure_preview_for_selection(ui.ctx());
        self.show_toast(ui, toast_anchor_rect, palette);

        action
    }

    fn show_toolbar(&mut self, ui: &mut Ui, palette: &Palette) {
        let is_loading = self.load_handle.is_some();
        let count_text = self.error.is_none().then(|| {
            if is_loading {
                format!("Loading... ({} commits)", self.commit_count)
            } else {
                format!("{} commits ({:.1} ms)", self.commit_count, self.elapsed_ms)
            }
        });
        let trailing_items: Vec<_> = count_text
            .as_deref()
            .into_iter()
            .map(|text| crate::status_ui::ToolbarStatusItem {
                text,
                color: palette.muted,
            })
            .collect();
        let trailing = crate::status_ui::ToolbarTrailing::small(&trailing_items);
        let mut trailing_drawn_inline = false;

        ui.horizontal_wrapped(|ui| {
            let is_mutating = self.is_mutating();
            let is_preparing = self.inject_prep_rx.is_some()
                || self.pending_amend_prepare.is_some()
                || self.pending_diff_open.is_some();
            let edit_state = self.commit_edit_action_state(self.selected_commit());
            if ui
                .add_enabled(!is_mutating, egui::Button::new("Refresh (F5)"))
                .on_hover_text("Reload git log (Ctrl+R / F5)")
                .clicked()
            {
                self.refresh(ui.ctx());
            }
            let mut inject_resp = ui
                .add_enabled(edit_state.can_inject, egui::Button::new("Inject (Ctrl+I)"))
                .on_hover_text("Fix up selected commit with local dirty files (Ctrl+I)");
            if let Some(tip) = edit_state.inject_disabled_tip {
                inject_resp = inject_resp.on_disabled_hover_text(tip);
            }
            if inject_resp.clicked() {
                if let Some(idx) = self.selected_row {
                    self.pending_restore_key = None;
                    self.user_selected = true;
                    self.start_inject_for_row(ui.ctx(), idx);
                }
            }
            let mut amend_resp = ui
                .add_enabled(edit_state.can_amend, egui::Button::new("Amend msg (Ctrl+M)"))
                .on_hover_text("Edit selected commit message (Ctrl+M)");
            if let Some(tip) = edit_state.amend_disabled_tip {
                amend_resp = amend_resp.on_disabled_hover_text(tip);
            }
            if amend_resp.clicked() {
                if let Some(idx) = self.selected_row {
                    self.pending_restore_key = None;
                    self.user_selected = true;
                    self.start_amend_for_row(ui.ctx(), idx, palette.id);
                }
            }
            let mut graph_mode = self.mode == GitLogMode::Graph;
            let mut show_local_branches = self.show_local_branches;
            let mut local_resp = ui
                .add_enabled(
                    !is_mutating && !graph_mode,
                    egui::Checkbox::new(&mut show_local_branches, "Show local branches (Ctrl+B)"),
                )
                .on_hover_text(
                    "Show unpushed commits grouped by local branch with their nearest remote base (Ctrl+B)",
                );
            if graph_mode && !is_mutating {
                local_resp = local_resp
                    .on_disabled_hover_text("Disable Graph mode to show grouped local branches");
            }
            if local_resp.changed() {
                self.toggle_local_branches(ui.ctx());
            }
            if ui
                .add_enabled(
                    !is_mutating,
                    egui::Checkbox::new(&mut graph_mode, "Graph (Ctrl+G)"),
                )
                .on_hover_text("Toggle git log --graph view across all local branches (Ctrl+G)")
                .changed()
            {
                self.toggle_mode(ui.ctx());
            }
            if is_loading || is_mutating || is_preparing {
                ui.spinner();
            }
            if let Some(modal) = &self.mutation_modal {
                if modal.status.is_in_flight() {
                    let label = if matches!(modal.status, MutationStatus::Cancelling) {
                        "Cancelling..."
                    } else {
                        modal.activity_label.as_str()
                    };
                    ui.label(
                        RichText::new(label)
                            .small()
                            .color(palette.status_modified),
                    );
                }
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
                    self.clear_base_target();
                }
            }

            trailing_drawn_inline = trailing.try_show_inline(ui);
        });
        if !trailing_drawn_inline {
            trailing.show_wrapped_row(ui);
        }

        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(
                    "Enter: Open diff  |  Space: Toggle base  |  Esc: Clear base",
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
            .frame(crate::list_above_splitter_frame(ui, palette.editor_bg))
            .show_inside(ui, |ui| {
                let row_height = metrics.row_height;
                let spacing_y = ui.spacing().item_spacing.y;
                let row_stride = row_height + spacing_y;
                let preserve_scroll = self.load_handle.is_some()
                    && (self.rows.is_empty() || self.pending_restore_key.is_some());
                let mut scroll_to = self.pending_scroll_to.take().or_else(|| {
                    if preserve_scroll {
                        None
                    } else {
                        crate::rescale_list_scroll(
                            &mut self.scroll_y,
                            &mut self.last_row_stride,
                            row_stride,
                            spacing_y,
                            self.rows.len(),
                            self.viewport_h,
                        )
                    }
                });
                if self.pending_scroll_to_selected {
                    self.pending_scroll_to_selected = false;
                    if let Some(idx) = self.selected_row {
                        scroll_to = crate::scroll_row_into_view(
                            idx,
                            self.scroll_y,
                            self.viewport_h,
                            row_stride,
                        )
                        .or(scroll_to)
                        .or_else(|| (self.scroll_y > 0.0).then_some(self.scroll_y));
                    }
                }

                let popup_open =
                    egui::Popup::is_any_open(ui.ctx()) || self.is_context_menu_open();
                let focused_now = ui.ctx().memory(|m| m.focused());
                let blurred_other_widget = self.non_list_had_focus && focused_now.is_none();
                let focus_on_list = focused_now.is_none_or(|id| id == list_focus_id);
                if shortcuts_enabled && !self.has_modal_open() && !popup_open {
                    // Focus the log list when no other control holds focus, locking
                    // arrows and Escape while keeping Tab unlocked so keyboard focus
                    // can move freely across toolbar buttons and other controls.
                    if focus_on_list {
                        ui.memory_mut(|m| {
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

                        let prev_sel = self.selected_row;
                        if let Some(y) = handle_log_list_keyboard_nav(
                            ui,
                            &self.rows,
                            &mut self.selected_row,
                            self.scroll_y,
                            self.viewport_h,
                            row_stride,
                        ) {
                            scroll_to = Some(y);
                        }
                        if self.selected_row != prev_sel {
                            self.pending_restore_key = None;
                            self.user_selected = true;
                            self.pending_keyboard_menu.clear();
                        }
                        self.selected_key = self
                            .selected_row
                            .and_then(|i| self.rows.get(i))
                            .map(GitLogRow::stable_key);
                    }

                    #[derive(Clone, Copy)]
                    enum LogKey {
                        Enter,
                        Space,
                        Escape,
                        Inject,
                        AmendMessage,
                        OpenContextMenu,
                    }
                    const LIST_FOCUSED_BINDINGS: &[(Modifiers, Key, LogKey)] = &[
                        (Modifiers::NONE, Key::Enter, LogKey::Enter),
                        (Modifiers::NONE, Key::Space, LogKey::Space),
                        (Modifiers::NONE, Key::Escape, LogKey::Escape),
                        (Modifiers::COMMAND, Key::I, LogKey::Inject),
                        (Modifiers::COMMAND, Key::M, LogKey::AmendMessage),
                        (Modifiers::NONE, Key::F10, LogKey::OpenContextMenu),
                    ];
                    const GLOBAL_LOG_BINDINGS: &[(Modifiers, Key, LogKey)] = &[
                        (Modifiers::COMMAND, Key::I, LogKey::Inject),
                        (Modifiers::COMMAND, Key::M, LogKey::AmendMessage),
                    ];
                    let active_bindings = if focus_on_list {
                        LIST_FOCUSED_BINDINGS
                    } else {
                        GLOBAL_LOG_BINDINGS
                    };
                    if let Some(action) =
                        ui.input_mut(|i| crate::consume_exact_binding(i, active_bindings))
                    {
                        match action {
                            LogKey::Enter => {
                                if let Some(idx) = self.selected_row {
                                    trigger = Some(RowTrigger::Activate(idx));
                                }
                            }
                            LogKey::Space => {
                                self.toggle_base_on_selected();
                            }
                            LogKey::Escape => {
                                if !blurred_other_widget {
                                    if self.base_target.is_some() {
                                        self.clear_base_target();
                                        self.set_status_message("Cleared base commit.");
                                    } else {
                                        self.status_message = None;
                                    }
                                }
                            }
                            LogKey::Inject => {
                                if let Some(idx) = self.selected_row {
                                    if let Some(tip) = self.known_edit_block_message(idx, true) {
                                        self.clear_pending_edit_preps();
                                        self.set_status_message(tip);
                                    } else {
                                        trigger = Some(RowTrigger::Inject(idx));
                                    }
                                }
                            }
                            LogKey::AmendMessage => {
                                if let Some(idx) = self.selected_row {
                                    if let Some(tip) = self.known_edit_block_message(idx, false) {
                                        self.clear_pending_edit_preps();
                                        self.set_status_message(tip);
                                    } else {
                                        trigger = Some(RowTrigger::AmendMessage(idx));
                                    }
                                }
                            }
                            LogKey::OpenContextMenu => {
                                if let Some(idx) = self.selected_row {
                                    if matches!(self.rows.get(idx), Some(GitLogRow::Commit(_))) {
                                        self.pending_keyboard_menu.request(idx);
                                    }
                                }
                            }
                        }
                    }
                }

                self.pending_keyboard_menu
                    .retain_if(|idx| matches!(self.rows.get(idx), Some(GitLogRow::Commit(_))));
                if let Some(idx) = self.pending_keyboard_menu.row_idx() {
                    if let Some(y) =
                        crate::scroll_row_into_view(idx, self.scroll_y, self.viewport_h, row_stride)
                    {
                        scroll_to = Some(y);
                    }
                }

                let mut scroll = ScrollArea::both()
                    .id_salt(self.id.with("log_scroll"))
                    .auto_shrink([false, false])
                    // egui's default minimum would make the list overflow a short pane and
                    // cover the splitter below it.
                    .min_scrolled_height(0.0);
                if let Some(y) = scroll_to {
                    scroll = scroll.vertical_scroll_offset(y);
                }
                let mut menu_tracker = crate::context_menu::RowMenuFrameTracker::default();
                let mut pending_kb_menu = self.pending_keyboard_menu;
                let out = scroll.show_rows(ui, row_height, self.rows.len(), |ui, range| {
                    for idx in range {
                        let row = &self.rows[idx];
                        let is_selected = self.selected_row == Some(idx);
                        let is_base = self.base_target.as_ref().is_some_and(|base| {
                            row.diff_target().as_ref() == Some(base)
                                && self
                                    .base_row_key
                                    .as_deref()
                                    .is_none_or(|key| row.stable_key() == key)
                        });
                        let edit_state = match row {
                            GitLogRow::Commit(commit) => {
                                Some(self.commit_edit_action_state(Some(commit)))
                            }
                            _ => None,
                        };
                        let open_context_menu = pending_kb_menu.take_if_matches(idx);
                        let painted = paint_log_row(
                            ui,
                            idx,
                            row,
                            RowPaintState {
                                is_selected,
                                is_base,
                                edit_state,
                                open_context_menu,
                            },
                            palette,
                            metrics,
                        );
                        menu_tracker.record(painted.menu_outcome);
                        if let Some(row_trig) = painted.trigger {
                            if !painted.menu_outcome.is_open() {
                                ui.memory_mut(|m| m.request_focus(list_focus_id));
                            }
                            trigger = Some(row_trig);
                        }
                    }
                });
                // Register `list_focus_id` in egui's `used_ids` every frame so it
                // acts as a Tab focus stop and preserves its arrow-key `EventFilter`.
                let list_resp = ui.interact(
                    out.inner_rect,
                    list_focus_id,
                    egui::Sense::focusable_noninteractive(),
                );
                // Schedule an immediate follow-up repaint when focus enters or leaves
                // `list_focus_id`: gaining focus activates `set_focus_lock_filter` on
                // the next pass, while wrap-around Tab (`give_to_next`) and reverse
                // Shift+Tab (`id_next_frame`) deliver focus on the following pass.
                if list_resp.gained_focus()
                    || list_resp.lost_focus()
                    || (list_resp.has_focus() && ui.input(|i| i.key_pressed(Key::Tab)))
                {
                    ui.ctx().request_repaint();
                }
                pending_kb_menu.finish_frame(ui.ctx());
                self.pending_keyboard_menu = pending_kb_menu;
                menu_tracker.finish(ui.ctx(), &mut self.open_context_menu_id);
                self.non_list_had_focus = !self.has_modal_open()
                    && !self.is_context_menu_open()
                    && ui
                        .ctx()
                        .memory(|m| m.focused().is_some_and(|id| id != list_focus_id));
                // Keep the prior scroll offset across empty or partially streamed frames
                // while a refresh is restoring the prior selection so the restored row
                // anchors near the prior viewport.
                if !preserve_scroll {
                    self.scroll_y = out.state.offset.y;
                }
                self.viewport_h = out.inner_rect.height().max(row_height);
            });
        trigger
    }

    fn show_preview_pane(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        metrics: &TreeFontMetrics,
        font_generation: u64,
    ) {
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

#[derive(Clone, Copy)]
enum LogListNav {
    Down,
    Up,
    PageDown,
    PageUp,
    Home,
    End,
}

/// Returns `"commit:<hash>"` when `key` carries a duplicate-occurrence suffix
/// (`"commit:<hash>#<occ>"`), leaving non-commit keys such as `parent:<path>`
/// or `dirty_sub:<rel_path>` untouched because file paths may contain `#`.
fn strip_commit_occurrence_suffix(key: &str) -> Option<&str> {
    if !key.starts_with("commit:") {
        return None;
    }
    key.split_once('#').map(|(base, _)| base)
}

/// Computes the next selectable row index for `nav`, skipping non-interactive
/// graph connector and separator rows while guaranteeing forward/backward
/// progress when selectable rows exist in the requested direction.
fn step_selectable_row(
    rows: &[GitLogRow],
    selected: Option<usize>,
    page: usize,
    nav: LogListNav,
) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    let selected = selected.filter(|&i| rows.get(i).is_some_and(GitLogRow::is_selectable));
    let last = rows.len() - 1;
    let first_selectable = || rows.iter().position(GitLogRow::is_selectable);
    let last_selectable = || rows.iter().rposition(GitLogRow::is_selectable);
    let next_after = |from: usize| {
        let start = from.saturating_add(1);
        rows.get(start..)
            .and_then(|tail| tail.iter().position(GitLogRow::is_selectable))
            .map(|rel| start + rel)
    };
    let prev_before = |from: usize| {
        rows.get(..from)
            .and_then(|head| head.iter().rposition(GitLogRow::is_selectable))
    };

    match nav {
        LogListNav::Down => match selected {
            Some(cur) => Some(next_after(cur).unwrap_or(cur)),
            None => first_selectable(),
        },
        LogListNav::Up => match selected {
            Some(cur) => Some(prev_before(cur).unwrap_or(cur)),
            None => last_selectable(),
        },
        LogListNav::PageDown => match selected {
            Some(cur) => {
                let target = cur.saturating_add(page).min(last);
                if rows[target].is_selectable() {
                    Some(target)
                } else {
                    Some(
                        next_after(target)
                            .or_else(|| prev_before(target).filter(|&idx| idx > cur))
                            .unwrap_or(cur),
                    )
                }
            }
            None => {
                let target = page.min(last);
                if rows[target].is_selectable() {
                    Some(target)
                } else {
                    next_after(target).or_else(|| prev_before(target))
                }
            }
        },
        LogListNav::PageUp => match selected {
            Some(cur) => {
                let target = cur.saturating_sub(page);
                if rows[target].is_selectable() {
                    Some(target)
                } else {
                    Some(
                        prev_before(target)
                            .or_else(|| next_after(target).filter(|&idx| idx < cur))
                            .unwrap_or(cur),
                    )
                }
            }
            None => first_selectable(),
        },
        LogListNav::Home => first_selectable(),
        LogListNav::End => last_selectable(),
    }
}

fn handle_log_list_keyboard_nav(
    ui: &Ui,
    rows: &[GitLogRow],
    selected: &mut Option<usize>,
    scroll_y: f32,
    viewport_h: f32,
    row_stride: f32,
) -> Option<f32> {
    if rows.is_empty() || !ui.is_enabled() {
        return None;
    }
    let nav = ui.input(|i| {
        i.events.iter().find_map(|event| {
            let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = *event
            else {
                return None;
            };
            if modifiers.ctrl || modifiers.command || modifiers.alt || modifiers.shift {
                return None;
            }
            match key {
                Key::ArrowDown => Some(LogListNav::Down),
                Key::ArrowUp => Some(LogListNav::Up),
                Key::PageDown => Some(LogListNav::PageDown),
                Key::PageUp => Some(LogListNav::PageUp),
                Key::Home => Some(LogListNav::Home),
                Key::End => Some(LogListNav::End),
                _ => None,
            }
        })
    })?;
    let page = (viewport_h / row_stride).floor().max(1.0) as usize;
    let next = step_selectable_row(rows, *selected, page, nav)?;
    *selected = Some(next);
    crate::scroll_row_into_view(next, scroll_y, viewport_h, row_stride)
}
