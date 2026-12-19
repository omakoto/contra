use std::collections::HashSet;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, pos2, text::LayoutJob, vec2, Align, CentralPanel, Color32, EventFilter, FontId, Galley,
    Id, Key, Label, Layout, Modifiers, Rect, RichText, ScrollArea, Sense, Stroke, StrokeKind,
    TextEdit, TextFormat, TopBottomPanel, Ui, Window,
};

use crate::editor_pane::{
    drain_undo_redo_shortcuts, gutter_width_for_lines, wrap_cols_for_pane_width,
    EditorContextAction, EditorContextMenuState, EditorPane, EditorViewOptions, RowDecoration,
};
use crate::external_editor::ExternalEditorConfig;
use crate::fonts::{tree_font_metrics, TreeFontMetrics};
use crate::git_log::{
    build_all_submodules_diff_request, build_diff_request_for_targets, build_header_rows,
    check_commit_on_remote, check_repo_ready_for_rewrite, create_private_temp_file,
    get_commit_message, spawn_amend_commit_message, spawn_dirty_file_preview,
    spawn_git_log_preview, spawn_git_log_stream, spawn_inject_files, spawn_prepare_inject,
    strip_commit_message_comments, DiffTarget, DirtyFileItem, GitLogCommit, GitLogEvent,
    GitLogMutationEvent, GitLogMutationHandle, GitLogMutationOutcome, GitLogPreviewResult,
    GitLogRow, GitLogStreamHandle, PreparedInjectData, SubmoduleInfo,
};
use crate::git_vcs::GitDiffRequest;
use crate::settings::{MAX_GIT_LOG_PREVIEW_HEIGHT, MIN_GIT_LOG_PREVIEW_HEIGHT};
use crate::syntax::CompiledFiletypeMappings;
use crate::text_buf::{DiskStamp, TextBuffer};
use crate::theme::{Palette, ThemeId};

const EXTERNAL_AMEND_POLL_INTERVAL: Duration = Duration::from_millis(500);
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(75);
const MAX_MUTATION_LOG_BYTES: usize = 512 * 1024;
const TRUNCATED_LOG_BANNER: &str = "[earlier output truncated]\n";
const MAX_MUTATION_EVENTS_PER_FRAME: usize = 512;
const MAX_MUTATION_BYTES_PER_FRAME: usize = 256 * 1024;

type PreviewGalleyKey = (u64, u64, ThemeId, u32, u32, u32, u32);
type PreviewGalleyCache = Option<(PreviewGalleyKey, Arc<Galley>)>;

fn cached_preview_galley(
    ui: &Ui,
    cache: &mut PreviewGalleyCache,
    generation: u64,
    font_generation: u64,
    text: &str,
    font_id: &FontId,
    palette: &Palette,
) -> Arc<Galley> {
    let (ppp_bits, row_h_bits, glyph_w_bits) = ui.fonts(|f| {
        (
            f.pixels_per_point().to_bits(),
            f.row_height(font_id).to_bits(),
            f.glyph_width(font_id, 'M').to_bits(),
        )
    });
    let key = (
        generation,
        font_generation,
        palette.id,
        font_id.size.to_bits(),
        ppp_bits,
        row_h_bits,
        glyph_w_bits,
    );
    if let Some((cached_key, galley)) = cache {
        if *cached_key == key {
            return Arc::clone(galley);
        }
    }
    let job = ansi_to_layout_job(text, font_id, palette);
    let galley = ui.fonts(|f| f.layout_job(job));
    *cache = Some((key, Arc::clone(&galley)));
    galley
}

/// Editor presentation settings forwarded from `ContraApp` to the Git log's
/// internal commit-message amend editor.
#[derive(Clone, Copy, Debug)]
pub struct AmendEditorConfig {
    pub font_size: f32,
    pub font_generation: u64,
    pub view_opts: EditorViewOptions,
    pub wrap_to_window: bool,
}

fn apply_amend_shortcut_pressed(input: &mut egui::InputState) -> bool {
    const APPLY: &[(Modifiers, Key, ())] = &[(Modifiers::COMMAND, Key::Enter, ())];
    crate::consume_exact_binding(input, APPLY).is_some()
}

pub struct GitLogOpenDiff {
    pub request: GitDiffRequest,
}

struct SubmodulePickerState {
    selected: usize,
}

struct InjectModalState {
    target_hash: String,
    target_short: String,
    target_subject: String,
    files: Vec<DirtyFileItem>,
    injectable: Vec<bool>,
    checked: Vec<bool>,
    selected_idx: usize,
    preview_generation: u64,
    preview_loaded_idx: Option<usize>,
    preview_text: String,
    preview_galley_cache: PreviewGalleyCache,
    preview_rx: Option<Receiver<GitLogPreviewResult>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExternalSyncOutcome {
    Unchanged,
    Reloaded,
    ReadError,
}

#[derive(Clone, Copy, Debug, Default)]
struct AmendShortcuts {
    cancel: bool,
    apply: bool,
    open_external: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiscardConfirmChoice {
    Discard,
    KeepEditing,
}

fn show_amend_discard_dialog(ctx: &egui::Context, id: Id) -> Option<DiscardConfirmChoice> {
    let mut choice = None;
    let mut open = true;
    Window::new("Discard changes?")
        .id(id)
        .order(egui::Order::Foreground)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label("Discard unsaved commit message edits?");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Discard").clicked() {
                    choice = Some(DiscardConfirmChoice::Discard);
                }
                if ui.button("Keep Editing").clicked() {
                    choice = Some(DiscardConfirmChoice::KeepEditing);
                }
            });
        });
    if choice.is_none() && (!open || ctx.input_mut(crate::escape_shortcut_pressed)) {
        return Some(DiscardConfirmChoice::KeepEditing);
    }
    choice
}

struct ExternalAmendFile {
    path: PathBuf,
    disk_stamp: DiskStamp,
    last_disk_bytes: Vec<u8>,
    last_read_error: Option<String>,
    last_poll: Instant,
}

impl Drop for ExternalAmendFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct AmendModalState {
    target_hash: String,
    target_short: String,
    target_subject: String,
    editor: EditorPane,
    request_focus: bool,
    editor_context_menu_open: bool,
    confirm_discard: bool,
    external_file: Option<ExternalAmendFile>,
    notice: Option<(String, bool)>,
}

impl AmendModalState {
    fn new(commit: GitLogCommit, message: &str, theme_id: ThemeId) -> Self {
        let mappings = CompiledFiletypeMappings::default();
        let mut editor = EditorPane::new(
            format!("commit-msg-{}", commit.short_hash),
            None,
            None,
            false,
            &mappings,
            theme_id,
        );
        editor.set_buffer(TextBuffer::from_str_content(message), None, &mappings);
        Self {
            target_hash: commit.full_hash,
            target_short: commit.short_hash,
            target_subject: commit.subject,
            editor,
            request_focus: true,
            editor_context_menu_open: false,
            confirm_discard: false,
            external_file: None,
            notice: None,
        }
    }

    fn clear_error_notice(&mut self) {
        if self.notice.as_ref().is_some_and(|(_, is_err)| *is_err) {
            self.notice = None;
        }
    }

    fn external_read_error(&self) -> Option<&str> {
        self.external_file
            .as_ref()
            .and_then(|ext| ext.last_read_error.as_deref())
    }

    /// Syncs any pending external-editor save and, when edits are dirty, opens
    /// the discard confirmation dialog and surrenders focus from the background
    /// editor. Returns `true` when the close attempt was intercepted.
    fn prompt_discard_if_dirty(&mut self, ctx: &egui::Context) -> bool {
        self.sync_from_external_file(true);
        if !self.editor.buf.is_dirty() {
            return false;
        }
        self.confirm_discard = true;
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        ctx.request_repaint();
        true
    }

    /// Reloads external editor saves back into the internal `EditorPane` when the
    /// temp file's on-disk stamp has changed. Opens the file once and stats the
    /// open descriptor before reading to avoid missing a concurrent save.
    fn sync_from_external_file(&mut self, force: bool) -> ExternalSyncOutcome {
        let Some(ext) = &mut self.external_file else {
            return ExternalSyncOutcome::Unchanged;
        };
        if !force && ext.last_poll.elapsed() < EXTERNAL_AMEND_POLL_INTERVAL {
            return ExternalSyncOutcome::Unchanged;
        }
        ext.last_poll = Instant::now();
        let stamp_changed = ext.disk_stamp.differs_from_path(&ext.path);
        if !force && !stamp_changed {
            return ExternalSyncOutcome::Unchanged;
        }
        let mut file = match std::fs::File::open(&ext.path) {
            Ok(file) => file,
            // Leave `disk_stamp` untouched if an external editor is mid-atomic-rename
            // so the next poll retries cleanly once the replacement file appears.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return ExternalSyncOutcome::Unchanged;
            }
            Err(err) => {
                ext.disk_stamp = DiskStamp::from_path(&ext.path);
                let msg = format!("Failed to read external editor file: {err}");
                ext.last_read_error = Some(msg.clone());
                self.notice = Some((msg, true));
                return ExternalSyncOutcome::ReadError;
            }
        };
        let stamped = match file.metadata() {
            Ok(meta) => DiskStamp::from_metadata(&meta),
            Err(err) => {
                let msg = format!("Failed to read external editor file metadata: {err}");
                ext.last_read_error = Some(msg.clone());
                self.notice = Some((msg, true));
                return ExternalSyncOutcome::ReadError;
            }
        };
        let mut raw_bytes = Vec::new();
        match file.read_to_end(&mut raw_bytes) {
            Ok(_) => {
                ext.disk_stamp = stamped;
                if !stamp_changed && raw_bytes == ext.last_disk_bytes {
                    return ExternalSyncOutcome::Unchanged;
                }
                ext.last_disk_bytes = raw_bytes;
                match std::str::from_utf8(&ext.last_disk_bytes) {
                    Ok(contents) => {
                        ext.last_read_error = None;
                        if self.editor.replace_content(contents) {
                            self.notice =
                                Some(("Reloaded changes from external editor.".into(), false));
                            ExternalSyncOutcome::Reloaded
                        } else {
                            ExternalSyncOutcome::Unchanged
                        }
                    }
                    Err(err) => {
                        let msg = format!("Failed to read external editor file: {err}");
                        ext.last_read_error = Some(msg.clone());
                        self.notice = Some((msg, true));
                        ExternalSyncOutcome::ReadError
                    }
                }
            }
            Err(err) => {
                // Record the failed file's stamp so periodic polling does not re-emit
                // the same error every 500 ms until the external file changes again.
                ext.disk_stamp = stamped;
                let msg = format!("Failed to read external editor file: {err}");
                ext.last_read_error = Some(msg.clone());
                self.notice = Some((msg, true));
                ExternalSyncOutcome::ReadError
            }
        }
    }

    /// Ensures the private temporary file holds `content` without downgrading its
    /// owner-only permissions or following symlinks, recreating it if deleted.
    /// Returns `(path, created_new)`.
    fn write_external_temp_file(&mut self, content: &str) -> Result<(PathBuf, bool), String> {
        if let Some(ext) = &mut self.external_file {
            let link_meta = std::fs::symlink_metadata(&ext.path).ok();
            if let Some(lmeta) = link_meta.filter(|m| m.file_type().is_file()) {
                match std::fs::OpenOptions::new().write(true).open(&ext.path) {
                    Ok(mut file) => {
                        let fd_ok = file.metadata().is_ok_and(|fmeta| {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                                fmeta.file_type().is_file()
                                    && fmeta.dev() == lmeta.dev()
                                    && fmeta.ino() == lmeta.ino()
                                    && (fmeta.permissions().mode() & 0o077) == 0
                            }
                            #[cfg(not(unix))]
                            {
                                let _ = &lmeta;
                                fmeta.file_type().is_file()
                            }
                        });
                        if fd_ok {
                            file.set_len(0)
                                .and_then(|()| file.write_all(content.as_bytes()))
                                .map_err(|err| {
                                    format!("Failed to update external editor file: {err}")
                                })?;
                            if let Ok(meta) = file.metadata() {
                                ext.disk_stamp = DiskStamp::from_metadata(&meta);
                            } else {
                                ext.disk_stamp = DiskStamp::from_path(&ext.path);
                            }
                            ext.last_disk_bytes = content.as_bytes().to_vec();
                            ext.last_read_error = None;
                            ext.last_poll = Instant::now();
                            return Ok((ext.path.clone(), false));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(format!("Failed to update external editor file: {err}"));
                    }
                }
            }
            self.external_file = None;
        }

        let path = create_private_temp_file(
            &format!("contra-commit-msg-{}", self.target_short),
            content,
        )?;
        let disk_stamp = DiskStamp::from_path(&path);
        self.external_file = Some(ExternalAmendFile {
            path: path.clone(),
            disk_stamp,
            last_disk_bytes: content.as_bytes().to_vec(),
            last_read_error: None,
            last_poll: Instant::now(),
        });
        Ok((path, true))
    }

    /// Writes the current editor contents to a private temporary file (reusing
    /// an existing one if still present) and launches the configured external editor.
    fn open_in_external_editor(&mut self, external_editor: &ExternalEditorConfig) {
        self.sync_from_external_file(true);
        let content = self.editor.buf.rope().to_string();
        let line = self.editor.cursor.line + 1;

        let (path, created_new) = match self.write_external_temp_file(&content) {
            Ok(result) => result,
            Err(err) => {
                self.notice = Some((err, true));
                return;
            }
        };
        match external_editor.open_file(&path, line) {
            Ok(()) => {
                self.notice = Some((
                    "Opened in external editor — save there to auto-reload here.".into(),
                    false,
                ));
            }
            Err(err) => {
                if created_new {
                    self.external_file = None;
                }
                self.notice = Some((err, true));
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) -> AmendShortcuts {
        let popup_open =
            self.editor_context_menu_open || ctx.memory(|m| m.any_popup_open());
        if popup_open || self.confirm_discard {
            return AmendShortcuts::default();
        }
        let cancel = ctx.input_mut(crate::escape_shortcut_pressed);
        let apply = !cancel && ctx.input_mut(apply_amend_shortcut_pressed);
        let open_external = !cancel
            && !apply
            && ctx
                .input_mut(|i| crate::consume_exact_binding(i, &[(Modifiers::ALT, Key::E, ())]))
                .is_some();
        if !cancel && !apply && !open_external {
            let mut undo_changed = false;
            for is_redo in drain_undo_redo_shortcuts(ctx) {
                undo_changed |= if is_redo {
                    self.editor.redo()
                } else {
                    self.editor.undo()
                };
            }
            if undo_changed {
                self.clear_error_notice();
                ctx.request_repaint();
            }
        }
        AmendShortcuts {
            cancel,
            apply,
            open_external,
        }
    }

    fn resolve_editor_view_opts(
        &self,
        ui: &Ui,
        font_id: &FontId,
        editor_cfg: AmendEditorConfig,
        pane_width: f32,
    ) -> EditorViewOptions {
        let mut view_opts = EditorViewOptions {
            syntax_highlight: false,
            ..editor_cfg.view_opts
        };
        if view_opts.wrap_lines && editor_cfg.wrap_to_window {
            let char_w = ui.fonts(|f| f.glyph_width(font_id, 'M').max(4.0));
            let gutter_w = gutter_width_for_lines(
                self.editor.buf.editor_line_count(),
                char_w,
                view_opts.show_line_numbers,
            );
            let scrollbar_reserve = if ui.spacing().scroll.floating {
                0.0
            } else {
                ui.spacing().scroll.allocated_width()
            };
            view_opts.wrap_width =
                wrap_cols_for_pane_width(pane_width, gutter_w, char_w, scrollbar_reserve);
        }
        view_opts
    }

    fn show_editor(
        &mut self,
        ui: &mut Ui,
        editor_id: Id,
        palette: &Palette,
        editor_cfg: AmendEditorConfig,
    ) {
        let editor_size = vec2(
            ui.available_width().max(320.0),
            ui.available_height().max(120.0),
        );
        let (editor_rect, _) = ui.allocate_exact_size(editor_size, Sense::hover());
        let font_id = FontId::monospace(editor_cfg.font_size);
        let view_opts = self.resolve_editor_view_opts(ui, &font_id, editor_cfg, editor_rect.width());
        let menu_state = EditorContextMenuState {
            can_undo: self.editor.buf.can_undo(),
            can_redo: self.editor.buf.can_redo(),
        };
        let pane_out = self.editor.show(
            ui,
            editor_id,
            &font_id,
            editor_cfg.font_generation,
            view_opts,
            palette,
            editor_rect,
            self.request_focus,
            true,
            menu_state,
            |_| RowDecoration::default(),
        );
        // Preserve `request_focus` across egui's initial Window sizing pass so focus
        // is still requested on the real interactive pass, then trigger follow-up
        // frames so EditorPane settles focus and registers its Tab/arrow lock filter
        // before the user's first keystroke.
        if !ui.is_sizing_pass() && self.request_focus {
            self.request_focus = false;
            ui.ctx().request_repaint();
        }
        self.editor_context_menu_open = pane_out.context_menu_open;
        ui.painter().rect_stroke(
            editor_rect,
            2.0,
            Stroke::new(1.0_f32, palette.gutter_border),
            StrokeKind::Inside,
        );

        let mut undo_changed = false;
        if let Some(action) = pane_out.context_action {
            match action {
                EditorContextAction::Undo => undo_changed = self.editor.undo(),
                EditorContextAction::Redo => undo_changed = self.editor.redo(),
                EditorContextAction::CopiedFileName(_)
                | EditorContextAction::CopiedFullPath(_) => {}
            }
        }
        if undo_changed {
            self.clear_error_notice();
            ui.ctx().request_repaint();
        }
        if pane_out.edited {
            self.clear_error_notice();
        }
    }
}

enum RowTrigger {
    Select(usize),
    Activate(usize),
    ToggleBase(usize),
    Inject(usize),
    AmendMessage(usize),
}

enum MutationStatus {
    Running,
    Cancelling,
    SucceededWithWarnings(String),
    Cancelled(String),
    Failed(String),
}

impl MutationStatus {
    fn is_in_flight(&self) -> bool {
        matches!(self, Self::Running | Self::Cancelling)
    }
}

struct MutationModalState {
    generation: u64,
    title: String,
    activity_label: String,
    handle: Option<GitLogMutationHandle>,
    log: String,
    status: MutationStatus,
    scroll_to_bottom: bool,
    scroll_y: f32,
}

impl Drop for MutationModalState {
    fn drop(&mut self) {
        if self.status.is_in_flight() {
            if let Some(handle) = &self.handle {
                handle.cancel();
            }
        }
    }
}

impl MutationModalState {
    fn new(
        generation: u64,
        title: String,
        activity_label: String,
        handle: GitLogMutationHandle,
    ) -> Self {
        Self {
            generation,
            title,
            activity_label,
            handle: Some(handle),
            log: String::new(),
            status: MutationStatus::Running,
            scroll_to_bottom: true,
            scroll_y: 0.0,
        }
    }

    /// Appends streamed output, evicting oldest lines from the front if the log
    /// exceeds `MAX_MUTATION_LOG_BYTES` so the most recent error diagnostics stay visible.
    fn append_output(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.log.push_str(chunk);
        if self.log.len() > MAX_MUTATION_LOG_BYTES {
            let keep_budget = MAX_MUTATION_LOG_BYTES.saturating_sub(TRUNCATED_LOG_BANNER.len());
            let mut drop_at = self.log.len().saturating_sub(keep_budget);
            while drop_at < self.log.len() && !self.log.is_char_boundary(drop_at) {
                drop_at += 1;
            }
            if let Some(nl_rel) = self.log[drop_at..].find('\n') {
                let after_nl = drop_at + nl_rel + 1;
                if after_nl < self.log.len() {
                    drop_at = after_nl;
                }
            }
            let mut trimmed =
                String::with_capacity(TRUNCATED_LOG_BANNER.len() + self.log.len() - drop_at);
            trimmed.push_str(TRUNCATED_LOG_BANNER);
            trimmed.push_str(&self.log[drop_at..]);
            self.log = trimmed;
        }
        self.scroll_to_bottom = true;
    }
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
    user_selected: bool,
    pending_restore_key: Option<String>,
    base_target: Option<DiffTarget>,
    error: Option<String>,
    status_message: Option<String>,
    load_handle: Option<GitLogStreamHandle>,
    mutation_generation: u64,
    mutation_modal: Option<MutationModalState>,
    preview_generation: u64,
    preview_loaded_key: Option<String>,
    preview_debounce: Option<(String, Instant)>,
    preview_text: String,
    preview_galley_cache: PreviewGalleyCache,
    preview_rx: Option<Receiver<GitLogPreviewResult>>,
    inject_prep_rx: Option<Receiver<Result<PreparedInjectData, String>>>,
    scroll_y: f32,
    pending_scroll_to: Option<f32>,
    viewport_h: f32,
    last_row_stride: Option<f32>,
    submodule_picker: Option<SubmodulePickerState>,
    inject_modal: Option<InjectModalState>,
    amend_modal: Option<AmendModalState>,
    /// Preserves an applied `AmendModalState` while its `MutationModalState` runs so
    /// hook rejections, rebase failures, or user cancellations restore the user's draft.
    stashed_amend_modal: Option<(u64, AmendModalState)>,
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
            user_selected: false,
            pending_restore_key: None,
            base_target: None,
            error: None,
            status_message: None,
            load_handle: Some(load_handle),
            mutation_generation: 0,
            mutation_modal: None,
            preview_generation: 0,
            preview_loaded_key: None,
            preview_debounce: None,
            preview_text: String::new(),
            preview_galley_cache: None,
            preview_rx: None,
            inject_prep_rx: None,
            scroll_y: 0.0,
            pending_scroll_to: None,
            viewport_h: 300.0,
            last_row_stride: None,
            submodule_picker: None,
            inject_modal: None,
            amend_modal: None,
            stashed_amend_modal: None,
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
        self.status_message =
            Some("Wait for the Git operation to finish (or cancel it) before closing.".into());
    }

    fn start_mutation(
        &mut self,
        title: String,
        activity_label: String,
        handle: GitLogMutationHandle,
    ) {
        self.inject_prep_rx = None;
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

    fn refresh(&mut self, ctx: &egui::Context) {
        self.load_handle = None;
        self.pending_restore_key = self.selected_key.clone();
        self.rows.clear();
        self.header_count = 0;
        self.upstream_bases.clear();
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
        self.preview_rx = None;
        self.inject_prep_rx = None;
        self.pending_scroll_to = None;
        self.load_handle = Some(spawn_git_log_stream(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.repo_root.clone(),
            self.subdir.clone(),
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
        self.upstream_bases.clear();
        self.submodules.clear();
        self.commit_count = 0;
        self.selected_row = None;
        self.selected_key = None;
        self.user_selected = false;
        self.pending_restore_key = None;
        self.base_target = None;
        self.error = None;
        self.status_message = None;
        self.preview_loaded_key = None;
        self.preview_debounce = None;
        self.preview_text.clear();
        self.preview_galley_cache = None;
        self.preview_rx = None;
        self.inject_prep_rx = None;
        self.scroll_y = 0.0;
        self.pending_scroll_to = None;
        self.submodule_picker = None;
        self.inject_modal = None;
        self.amend_modal = None;
        self.stashed_amend_modal = None;
        self.mutation_modal = None;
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

    pub(crate) fn poll_mutation(&mut self, ctx: &egui::Context) {
        enum PollOutcome {
            None,
            MorePending,
            Succeeded(String),
            SucceededWithWarnings(String),
            FinishedOpen,
        }

        let mut outcome = PollOutcome::None;
        if let Some(modal) = &mut self.mutation_modal {
            if let Some(handle) = modal.handle.take() {
                let mut keep_handle = false;
                let mut drained_events = 0usize;
                let mut drained_bytes = 0usize;
                loop {
                    if drained_events >= MAX_MUTATION_EVENTS_PER_FRAME
                        || drained_bytes >= MAX_MUTATION_BYTES_PER_FRAME
                    {
                        keep_handle = true;
                        outcome = PollOutcome::MorePending;
                        break;
                    }
                    match handle.rx.try_recv() {
                        Ok(GitLogMutationEvent::Output(chunk)) => {
                            drained_events += 1;
                            drained_bytes += chunk.len();
                            modal.append_output(&chunk);
                        }
                        Ok(GitLogMutationEvent::Finished(GitLogMutationOutcome::Succeeded {
                            summary,
                            has_warnings: false,
                        })) => {
                            outcome = PollOutcome::Succeeded(summary);
                            break;
                        }
                        Ok(GitLogMutationEvent::Finished(GitLogMutationOutcome::Succeeded {
                            summary,
                            has_warnings: true,
                        })) => {
                            modal.status = MutationStatus::SucceededWithWarnings(summary.clone());
                            modal.scroll_to_bottom = true;
                            outcome = PollOutcome::SucceededWithWarnings(summary);
                            break;
                        }
                        Ok(GitLogMutationEvent::Finished(GitLogMutationOutcome::Cancelled(msg))) => {
                            modal.status = MutationStatus::Cancelled(msg);
                            modal.scroll_to_bottom = true;
                            outcome = PollOutcome::FinishedOpen;
                            break;
                        }
                        Ok(GitLogMutationEvent::Finished(GitLogMutationOutcome::Failed(err))) => {
                            modal.status = MutationStatus::Failed(err);
                            modal.scroll_to_bottom = true;
                            outcome = PollOutcome::FinishedOpen;
                            break;
                        }
                        Err(TryRecvError::Empty) => {
                            keep_handle = true;
                            break;
                        }
                        Err(TryRecvError::Disconnected) => {
                            let err = "Git operation worker terminated unexpectedly.".to_owned();
                            modal.append_output(&format!("{err}\n"));
                            modal.status = MutationStatus::Failed(err);
                            modal.scroll_to_bottom = true;
                            outcome = PollOutcome::FinishedOpen;
                            break;
                        }
                    }
                }
                if keep_handle {
                    modal.handle = Some(handle);
                }
            }
        }

        match outcome {
            PollOutcome::None => {}
            PollOutcome::MorePending => {
                ctx.request_repaint();
            }
            PollOutcome::Succeeded(msg) => {
                self.stashed_amend_modal = None;
                self.mutation_modal = None;
                self.refresh(ctx);
                self.status_message = Some(msg);
                ctx.request_repaint();
            }
            PollOutcome::SucceededWithWarnings(msg) => {
                self.stashed_amend_modal = None;
                self.refresh(ctx);
                self.status_message = Some(msg);
                ctx.request_repaint();
            }
            PollOutcome::FinishedOpen => {
                self.refresh(ctx);
                ctx.request_repaint();
            }
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        self.poll_mutation(ctx);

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
                    // while pending_restore_key is still unresolved (or before any user selection),
                    // keep provisional/initial focus on row 0 (e.g., [Local changes]); otherwise
                    // keep the user's selected commit stable across header insertion.
                    if let Some(restore_key) = self.pending_restore_key.clone() {
                        if let Some(pos) = self.rows[..new_header_count]
                            .iter()
                            .position(|r| r.stable_key() == restore_key)
                        {
                            self.pending_restore_key = None;
                            self.user_selected = true;
                            self.set_selected_row(Some(pos));
                        } else {
                            self.set_selected_row((!self.rows.is_empty()).then_some(0));
                        }
                    } else if !self.user_selected {
                        self.set_selected_row((!self.rows.is_empty()).then_some(0));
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
                            self.user_selected = true;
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
                        self.preview_galley_cache = None;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.preview_rx = None;
                }
            }
        }

        if let Some(rx) = &self.inject_prep_rx {
            match rx.try_recv() {
                Ok(Ok(prepared)) => {
                    self.inject_prep_rx = None;
                    if !self.has_modal_open() {
                        let default_checked = prepared.files.len() == 1
                            && prepared.injectable.first().copied().unwrap_or(false);
                        let checked = vec![default_checked; prepared.files.len()];
                        self.status_message = None;
                        self.inject_modal = Some(InjectModalState {
                            target_hash: prepared.commit.full_hash,
                            target_short: prepared.commit.short_hash,
                            target_subject: prepared.commit.subject,
                            files: prepared.files,
                            injectable: prepared.injectable,
                            checked,
                            selected_idx: 0,
                            preview_generation: 0,
                            preview_loaded_idx: None,
                            preview_text: String::new(),
                            preview_galley_cache: None,
                            preview_rx: None,
                        });
                    }
                    ctx.request_repaint();
                }
                Ok(Err(err)) => {
                    self.inject_prep_rx = None;
                    self.status_message = Some(err);
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.inject_prep_rx = None;
                    self.status_message = Some("Failed to inspect uncommitted files.".into());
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
            self.preview_rx = None;
            return;
        };
        let Some(row) = self.rows.get(idx) else {
            return;
        };
        let key = row.stable_key();
        if self.preview_loaded_key.as_deref() == Some(key.as_str()) {
            self.preview_debounce = None;
            return;
        }
        // Load immediately on initial selection; debounce rapid selection changes
        // (e.g. holding ArrowDown) so only the settled row spawns a `git show` worker.
        if self.preview_loaded_key.is_some() {
            let now = Instant::now();
            match &self.preview_debounce {
                Some((pending_key, deadline)) if *pending_key == key => {
                    if now < *deadline {
                        ctx.request_repaint_after(*deadline - now);
                        return;
                    }
                }
                _ => {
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
        self.pending_restore_key = None;
        self.user_selected = true;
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
                    self.inject_prep_rx = None;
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

    fn selected_commit(&self) -> Option<&GitLogCommit> {
        self.selected_row
            .and_then(|i| self.rows.get(i))
            .and_then(|r| match r {
                GitLogRow::Commit(c) => Some(c),
                _ => None,
            })
    }

    fn start_inject_for_row(&mut self, ctx: &egui::Context, idx: usize) {
        if self.mutation_modal.is_some() || self.inject_prep_rx.is_some() {
            return;
        }
        let Some(GitLogRow::Commit(commit)) = self.rows.get(idx).cloned() else {
            self.status_message = Some("Select a commit to inject local changes into.".into());
            return;
        };
        self.status_message = Some("Checking uncommitted changes...".into());
        self.inject_prep_rx = Some(spawn_prepare_inject(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.repo_root.clone(),
            commit,
        ));
    }

    fn start_amend_for_row(&mut self, idx: usize, theme_id: ThemeId) {
        if self.mutation_modal.is_some() {
            return;
        }
        let Some(GitLogRow::Commit(commit)) = self.rows.get(idx).cloned() else {
            self.status_message = Some("Select a commit to amend its message.".into());
            return;
        };
        if let Err(err) = check_repo_ready_for_rewrite(&self.repo_root) {
            self.status_message = Some(err);
            return;
        }
        match check_commit_on_remote(&self.repo_root, &commit.full_hash) {
            Ok(true) => {
                self.status_message =
                    Some("Cannot amend commit message of commits already on remote.".into());
                return;
            }
            Ok(false) => {}
            Err(err) => {
                self.status_message = Some(err);
                return;
            }
        }
        let msg = match get_commit_message(&self.repo_root, &commit.full_hash) {
            Ok(m) => m,
            Err(err) => {
                self.status_message = Some(err);
                return;
            }
        };
        self.inject_prep_rx = None;
        self.status_message = None;
        self.amend_modal = Some(AmendModalState::new(commit, &msg, theme_id));
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        tree_font_size: f32,
        font_generation: u64,
        preview_height: &mut f32,
        shortcuts_enabled: bool,
    ) -> Option<GitLogOpenDiff> {
        self.poll_background(ui.ctx());
        self.ensure_preview_for_selection(ui.ctx());

        if shortcuts_enabled && !self.has_modal_open() && crate::refresh_shortcut_pressed(ui) {
            self.refresh(ui.ctx());
        }

        self.show_toolbar(ui, palette);

        if let Some(err) = &self.error {
            ui.colored_label(palette.status_error, err);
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
            .max_height(MAX_GIT_LOG_PREVIEW_HEIGHT)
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

        let mut open_diff = None;
        if let Some(trig) = trigger {
            self.pending_restore_key = None;
            self.user_selected = true;
            match trig {
                RowTrigger::Select(idx) => self.set_selected_row(Some(idx)),
                RowTrigger::Activate(idx) => {
                    self.set_selected_row(Some(idx));
                    open_diff = self.activate_row(ui.ctx(), idx);
                }
                RowTrigger::ToggleBase(idx) => {
                    self.set_selected_row(Some(idx));
                    self.toggle_base_on_selected();
                }
                RowTrigger::Inject(idx) => {
                    self.set_selected_row(Some(idx));
                    self.start_inject_for_row(ui.ctx(), idx);
                }
                RowTrigger::AmendMessage(idx) => {
                    self.set_selected_row(Some(idx));
                    self.start_amend_for_row(idx, palette.id);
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
            let is_mutating = self.is_mutating();
            let is_preparing_inject = self.inject_prep_rx.is_some();
            let has_commit_selected = self.selected_commit().is_some();
            if ui
                .add_enabled(!is_mutating, egui::Button::new("Refresh"))
                .on_hover_text("Reload git log (Ctrl+R / F5)")
                .clicked()
            {
                self.refresh(ui.ctx());
            }
            if ui
                .add_enabled(
                    !is_mutating && !is_preparing_inject && has_commit_selected,
                    egui::Button::new("Inject (Ctrl+K)"),
                )
                .on_hover_text("Fix up selected commit with local dirty files (Ctrl+K)")
                .clicked()
            {
                if let Some(idx) = self.selected_row {
                    self.pending_restore_key = None;
                    self.user_selected = true;
                    self.start_inject_for_row(ui.ctx(), idx);
                }
            }
            if ui
                .add_enabled(
                    !is_mutating && has_commit_selected,
                    egui::Button::new("Amend msg (Ctrl+G)"),
                )
                .on_hover_text("Edit selected commit message (Ctrl+G)")
                .clicked()
            {
                if let Some(idx) = self.selected_row {
                    self.pending_restore_key = None;
                    self.user_selected = true;
                    self.start_amend_for_row(idx, palette.id);
                }
            }
            if is_loading || is_mutating || is_preparing_inject {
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
                    "Enter: Open diff  |  Tab: Toggle base  |  Esc: Clear base  |  Ctrl+R / F5: Refresh",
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
                if shortcuts_enabled && !self.has_modal_open() && !popup_open {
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
                        self.user_selected = true;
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
                        Inject,
                        AmendMessage,
                    }
                    const LOG_BINDINGS: &[(Modifiers, Key, LogKey)] = &[
                        (Modifiers::NONE, Key::Enter, LogKey::Enter),
                        (Modifiers::NONE, Key::Tab, LogKey::Tab),
                        (Modifiers::NONE, Key::Escape, LogKey::Escape),
                        (Modifiers::COMMAND, Key::K, LogKey::Inject),
                        (Modifiers::COMMAND, Key::G, LogKey::AmendMessage),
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
                            LogKey::Inject => {
                                if let Some(idx) = self.selected_row {
                                    trigger = Some(RowTrigger::Inject(idx));
                                }
                            }
                            LogKey::AmendMessage => {
                                if let Some(idx) = self.selected_row {
                                    trigger = Some(RowTrigger::AmendMessage(idx));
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

    pub fn show_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        tree_font_size: f32,
        editor_cfg: AmendEditorConfig,
        external_editor: &ExternalEditorConfig,
    ) {
        self.show_amend_modal(ctx, palette, editor_cfg, external_editor);
        self.show_inject_modal(ctx, palette, tree_font_size, editor_cfg.font_generation);
        self.show_mutation_modal(ctx, palette);
        self.show_submodule_picker_modal(ctx, palette);
    }

    fn show_mutation_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
        self.poll_mutation(ctx);
        let Some(mut state) = self.mutation_modal.take() else {
            return;
        };

        let is_running = state.status.is_in_flight();
        let mut close = !is_running && ctx.input_mut(crate::escape_shortcut_pressed);
        let mut cancel_requested = false;
        let mut open = !close;

        if open {
            let header_id = self.id.with("mutation_header");
            let footer_id = self.id.with("mutation_footer");
            let log_edit_id = self.id.with(("mutation_log_edit", state.generation));
            let log_scroll_id = self.id.with(("mutation_log_scroll", state.generation));
            let mut window = Window::new(&state.title)
                .id(self.id.with("mutation_modal"))
                .collapsible(false)
                .resizable(true)
                .default_size(vec2(640.0, 380.0))
                .min_size(vec2(380.0, 220.0));
            if !is_running {
                window = window.open(&mut open);
            }
            window.show(ctx, |ui| {
                TopBottomPanel::top(header_id)
                    .frame(egui::Frame::NONE)
                    .show_separator_line(false)
                    .show_inside(ui, |ui| {
                        match &state.status {
                            MutationStatus::Running => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(RichText::new(&state.activity_label).strong());
                                });
                            }
                            MutationStatus::Cancelling => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(RichText::new("Cancelling git command...").strong());
                                });
                            }
                            MutationStatus::SucceededWithWarnings(summary) => {
                                ui.add(
                                    Label::new(
                                        RichText::new(format!(
                                            "{summary} Completed with warnings — review output below."
                                        ))
                                        .strong()
                                        .color(palette.status_error),
                                    )
                                    .selectable(true)
                                    .wrap(),
                                );
                            }
                            MutationStatus::Cancelled(msg) | MutationStatus::Failed(msg) => {
                                ui.add(
                                    Label::new(
                                        RichText::new(msg)
                                            .strong()
                                            .color(palette.status_error),
                                    )
                                    .selectable(true)
                                    .wrap(),
                                );
                            }
                        }
                        ui.add_space(4.0);
                    });

                TopBottomPanel::bottom(footer_id)
                    .frame(egui::Frame::NONE)
                    .show_separator_line(false)
                    .show_inside(ui, |ui| {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if is_running {
                                let is_cancelling =
                                    matches!(state.status, MutationStatus::Cancelling);
                                let cancel_label = if is_cancelling {
                                    "Cancelling..."
                                } else {
                                    "Cancel"
                                };
                                if ui
                                    .add_enabled(!is_cancelling, egui::Button::new(cancel_label))
                                    .on_hover_text("Terminate the running git command")
                                    .clicked()
                                {
                                    cancel_requested = true;
                                }
                            }
                            let close_btn = ui.add_enabled(!is_running, egui::Button::new("Close"));
                            if close_btn.clicked() {
                                close = true;
                            }
                            if ui
                                .add_enabled(!state.log.is_empty(), egui::Button::new("Copy"))
                                .on_hover_text("Copy full log to clipboard")
                                .clicked()
                            {
                                ctx.copy_text(state.log.clone());
                            }
                        });
                    });

                CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show_inside(ui, |ui| {
                        let scroll_out = ScrollArea::vertical()
                            .id_salt(log_scroll_id)
                            .auto_shrink([false, false])
                            .animated(false)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                let avail = ui.available_size();
                                let mut log_view = state.log.as_str();
                                let resp = ui.add(
                                    TextEdit::multiline(&mut log_view)
                                        .id(log_edit_id)
                                        .code_editor()
                                        .desired_width(f32::INFINITY)
                                        .min_size(avail),
                                );
                                if state.scroll_to_bottom {
                                    let bottom = Rect::from_min_size(
                                        pos2(
                                            resp.rect.left(),
                                            (resp.rect.bottom() - 1.0).max(resp.rect.top()),
                                        ),
                                        vec2(1.0, 1.0),
                                    );
                                    ui.scroll_to_rect(bottom, Some(Align::BOTTOM));
                                    if !ui.is_sizing_pass() {
                                        state.scroll_to_bottom = false;
                                    }
                                }
                            });
                        state.scroll_y = scroll_out.state.offset.y;
                    });
            });
        }

        if cancel_requested {
            if let Some(handle) = &state.handle {
                handle.cancel();
            }
            state.status = MutationStatus::Cancelling;
            state.append_output("\n[Cancelling...]\n");
            ctx.request_repaint();
        }

        if state.status.is_in_flight() || (!close && open) {
            self.mutation_modal = Some(state);
        } else {
            if matches!(
                state.status,
                MutationStatus::Failed(_) | MutationStatus::Cancelled(_)
            ) {
                if let Some((gen, mut draft)) = self.stashed_amend_modal.take() {
                    if gen == state.generation {
                        draft.request_focus = true;
                        draft.notice = Some((
                            "Amend did not complete; your draft was preserved.".into(),
                            true,
                        ));
                        self.amend_modal = Some(draft);
                    }
                }
            } else {
                self.stashed_amend_modal = None;
            }
            ctx.request_repaint();
        }
    }

    fn show_amend_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        editor_cfg: AmendEditorConfig,
        external_editor: &ExternalEditorConfig,
    ) {
        let Some(mut state) = self.amend_modal.take() else {
            return;
        };

        let gained_window_focus = ctx.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, egui::Event::WindowFocused(true)))
        });
        state.sync_from_external_file(gained_window_focus);
        if state.external_file.is_some() {
            ctx.request_repaint_after(EXTERNAL_AMEND_POLL_INTERVAL);
        }

        let shortcuts = state.handle_shortcuts(ctx);
        let mut cancel = shortcuts.cancel;
        let mut apply = shortcuts.apply;
        let mut open_external = shortcuts.open_external;

        // If Esc was pressed while edits are dirty, keep the Amend window visible
        // behind the discard-confirmation dialog on the same frame.
        if cancel && !state.confirm_discard && state.prompt_discard_if_dirty(ctx) {
            cancel = false;
        }

        let mut open = !cancel;

        if open {
            let editor_id = self.id.with("amend_editor");
            let header_id = self.id.with("amend_header");
            let footer_id = self.id.with("amend_footer");
            let enabled = !state.confirm_discard;
            let mut window_open = true;
            Window::new(format!("Amend Commit Message ({})", state.target_short))
                .id(self.id.with("amend_msg_modal"))
                .collapsible(false)
                .movable(enabled)
                .resizable(enabled)
                .default_size(vec2(680.0, 420.0))
                .min_size(vec2(420.0, 260.0))
                .open(&mut window_open)
                .show(ctx, |ui| {
                    TopBottomPanel::top(header_id)
                        .frame(egui::Frame::NONE)
                        .show_separator_line(false)
                        .show_inside(ui, |ui| {
                            ui.add_enabled_ui(enabled, |ui| {
                                ui.label(RichText::new(&state.target_subject).strong());
                                ui.label(
                                    RichText::new("Lines starting with '#' are ignored.")
                                        .small()
                                        .color(palette.muted),
                                );
                                if let Some((msg, is_err)) = &state.notice {
                                    let color = if *is_err {
                                        palette.status_error
                                    } else {
                                        palette.muted
                                    };
                                    ui.label(RichText::new(msg).small().color(color));
                                }
                                ui.add_space(4.0);
                            });
                        });

                    TopBottomPanel::bottom(footer_id)
                        .frame(egui::Frame::NONE)
                        .show_separator_line(false)
                        .show_inside(ui, |ui| {
                            ui.add_enabled_ui(enabled, |ui| {
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    if ui
                                        .button("Apply (Ctrl+Enter)")
                                        .on_hover_text("Apply commit message (Ctrl+Enter)")
                                        .clicked()
                                    {
                                        apply = true;
                                    }
                                    let ext_tip = match &state.external_file {
                                        Some(ext) => format!(
                                            "Open in external editor ({}, Alt+E)",
                                            ext.path.display()
                                        ),
                                        None => {
                                            "Open the commit message in your configured external editor (Alt+E)"
                                                .into()
                                        }
                                    };
                                    if ui
                                        .button("Editor (Alt+E)")
                                        .on_hover_text(ext_tip)
                                        .clicked()
                                    {
                                        open_external = true;
                                    }
                                    if ui
                                        .button("Cancel (ESC)")
                                        .on_hover_text("Discard edits and close (Esc)")
                                        .clicked()
                                    {
                                        cancel = true;
                                    }
                                });
                            });
                        });

                    CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show_inside(ui, |ui| {
                            ui.add_enabled_ui(enabled, |ui| {
                                state.show_editor(ui, editor_id, palette, editor_cfg);
                            });
                        });
                });
            if !window_open && enabled {
                open = false;
            }
        }

        if (cancel || !open) && !state.confirm_discard && state.prompt_discard_if_dirty(ctx) {
            cancel = false;
            open = true;
        }

        if state.confirm_discard {
            match show_amend_discard_dialog(ctx, self.id.with("amend_discard_confirm")) {
                Some(DiscardConfirmChoice::Discard) => {
                    // Drop `state` to discard edits and clean up any temp external file.
                    ctx.request_repaint();
                    return;
                }
                Some(DiscardConfirmChoice::KeepEditing) => {
                    state.confirm_discard = false;
                    state.request_focus = true;
                    self.amend_modal = Some(state);
                    ctx.request_repaint();
                    return;
                }
                None => {
                    self.amend_modal = Some(state);
                    return;
                }
            }
        }

        if apply {
            if state.sync_from_external_file(true) == ExternalSyncOutcome::ReadError
                || state.external_read_error().is_some()
            {
                if state.notice.as_ref().is_none_or(|(_, is_err)| !*is_err) {
                    if let Some(err) = state.external_read_error().map(str::to_owned) {
                        state.notice = Some((err, true));
                    }
                }
                state.request_focus = true;
                self.amend_modal = Some(state);
                ctx.request_repaint();
                return;
            }
            let raw_msg = state.editor.buf.rope().to_string();
            if strip_commit_message_comments(&raw_msg).trim().is_empty() {
                state.notice = Some(("Aborting amend: commit message is empty.".into(), true));
                state.request_focus = true;
                self.amend_modal = Some(state);
                ctx.request_repaint();
            } else {
                let rx = spawn_amend_commit_message(
                    crate::RepaintNotifier::from_ctx(ctx.clone()),
                    self.repo_root.clone(),
                    state.target_hash.clone(),
                    raw_msg,
                );
                self.start_mutation(
                    format!("Amend Commit Message ({})", state.target_short),
                    format!("Amending {}...", state.target_short),
                    rx,
                );
                self.stashed_amend_modal = Some((self.mutation_generation, state));
                ctx.request_repaint();
            }
        } else if open_external {
            state.open_in_external_editor(external_editor);
            state.request_focus = true;
            if state.external_file.is_some() {
                ctx.request_repaint_after(EXTERNAL_AMEND_POLL_INTERVAL);
            }
            self.amend_modal = Some(state);
            ctx.request_repaint();
        } else if !cancel && open {
            self.amend_modal = Some(state);
        } else {
            ctx.request_repaint();
        }
    }

    fn show_inject_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        tree_font_size: f32,
        font_generation: u64,
    ) {
        let Some(mut state) = self.inject_modal.take() else {
            return;
        };
        if state.files.is_empty() {
            return;
        }
        state.selected_idx = state.selected_idx.min(state.files.len() - 1);

        if let Some(rx) = &state.preview_rx {
            match rx.try_recv() {
                Ok(res) => {
                    state.preview_rx = None;
                    if res.generation == state.preview_generation {
                        state.preview_text = res.text;
                        state.preview_galley_cache = None;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    state.preview_rx = None;
                }
            }
        }

        let mut close_modal = false;
        let mut do_inject = false;
        let mut kb_moved = false;

        if ctx.input_mut(crate::escape_shortcut_pressed) {
            close_modal = true;
        } else {
            let len = state.files.len();
            let prev = state.selected_idx;
            ctx.input(|i| {
                if !i.modifiers.command && !i.modifiers.alt {
                    if i.key_pressed(Key::ArrowDown) {
                        state.selected_idx = (state.selected_idx + 1).min(len - 1);
                    } else if i.key_pressed(Key::ArrowUp) {
                        state.selected_idx = state.selected_idx.saturating_sub(1);
                    } else if i.key_pressed(Key::Home) {
                        state.selected_idx = 0;
                    } else if i.key_pressed(Key::End) {
                        state.selected_idx = len - 1;
                    }
                }
            });
            kb_moved = state.selected_idx != prev;
            const SPACE: &[(Modifiers, Key, ())] = &[(Modifiers::NONE, Key::Space, ())];
            if ctx.input_mut(|i| crate::consume_exact_binding(i, SPACE).is_some())
                && state
                    .injectable
                    .get(state.selected_idx)
                    .copied()
                    .unwrap_or(false)
            {
                state.checked[state.selected_idx] = !state.checked[state.selected_idx];
            }
        }

        if state.preview_loaded_idx != Some(state.selected_idx) {
            state.preview_loaded_idx = Some(state.selected_idx);
            state.preview_generation = state.preview_generation.wrapping_add(1);
            state.preview_text = "Loading diff preview...".into();
            state.preview_galley_cache = None;
            state.preview_rx = Some(spawn_dirty_file_preview(
                crate::RepaintNotifier::from_ctx(ctx.clone()),
                state.preview_generation,
                self.repo_root.clone(),
                state.files[state.selected_idx].clone(),
            ));
        }

        let checked_count = state.checked.iter().filter(|&&c| c).count();
        let mut open = !close_modal;
        if open {
            Window::new(format!(
                "Inject into {}: {}",
                state.target_short, state.target_subject
            ))
            .id(self.id.with("inject_modal"))
            .collapsible(false)
            .resizable(true)
            .default_width(720.0)
            .default_height(520.0)
            .open(&mut open)
            .show(ctx, |ui| {
                let metrics = tree_font_metrics(ui, tree_font_size);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Select dirty files to inject (Space to toggle):")
                            .small()
                            .color(palette.muted),
                    );
                    if ui.small_button("Select All").clicked() {
                        for (checked, &can_inject) in
                            state.checked.iter_mut().zip(state.injectable.iter())
                        {
                            *checked = can_inject;
                        }
                    }
                    if ui.small_button("Select None").clicked() {
                        state.checked.fill(false);
                    }
                });
                ui.add_space(4.0);
                ScrollArea::vertical()
                    .id_salt(self.id.with("inject_files_scroll"))
                    .max_height(180.0)
                    .show(ui, |ui| {
                        for (idx, item) in state.files.iter().enumerate() {
                            let is_sel = idx == state.selected_idx;
                            let can_inject =
                                state.injectable.get(idx).copied().unwrap_or(false);
                            if !can_inject {
                                state.checked[idx] = false;
                            }
                            let row_resp = ui.horizontal(|ui| {
                                let cb = ui.add_enabled(
                                    can_inject,
                                    egui::Checkbox::without_text(&mut state.checked[idx]),
                                );
                                if cb.changed() {
                                    state.selected_idx = idx;
                                }
                                if !can_inject {
                                    cb.on_disabled_hover_text(
                                        "Cannot inject conflicted entries, staged changes deleted on disk, or index-only deletions where an untracked file exists on disk.",
                                    );
                                }
                                let badge_color = if item.is_untracked {
                                    palette.status_added
                                } else if item.status_xy.contains('D') {
                                    palette.status_deleted
                                } else {
                                    palette.status_modified
                                };
                                ui.label(
                                    RichText::new(&item.status_xy)
                                        .font(metrics.mono_small.clone())
                                        .color(badge_color),
                                );
                                let label_text = match &item.orig_path {
                                    Some(orig) => {
                                        format!("{} -> {}", orig.display(), item.path.display())
                                    }
                                    None => item.path.display().to_string(),
                                };
                                let resp = ui.selectable_label(is_sel, label_text);
                                if resp.clicked() {
                                    state.selected_idx = idx;
                                }
                                if is_sel && kb_moved {
                                    resp.scroll_to_me(None);
                                }
                            });
                            if row_resp.response.clicked() {
                                state.selected_idx = idx;
                            }
                        }
                    });

                ui.separator();
                let preview_galley = cached_preview_galley(
                    ui,
                    &mut state.preview_galley_cache,
                    state.preview_generation,
                    font_generation,
                    &state.preview_text,
                    &metrics.mono_small,
                    palette,
                );
                ScrollArea::both()
                    .id_salt(self.id.with("inject_preview_scroll"))
                    .max_height(220.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(Label::new(preview_galley).selectable(true).extend());
                    });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let inject_label = format!("Inject ({checked_count})");
                    if ui
                        .add_enabled(checked_count > 0, egui::Button::new(inject_label))
                        .clicked()
                    {
                        do_inject = true;
                        close_modal = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close_modal = true;
                    }
                });
            });
        }

        if do_inject {
            let selected_items: Vec<DirtyFileItem> = state
                .files
                .into_iter()
                .zip(state.checked)
                .filter_map(|(item, is_checked)| is_checked.then_some(item))
                .collect();
            if !selected_items.is_empty() {
                let count = selected_items.len();
                let rx = spawn_inject_files(
                    crate::RepaintNotifier::from_ctx(ctx.clone()),
                    self.repo_root.clone(),
                    state.target_hash,
                    selected_items,
                );
                self.start_mutation(
                    format!("Inject into {}", state.target_short),
                    format!("Injecting {count} file(s) into {}...", state.target_short),
                    rx,
                );
                ctx.request_repaint();
            }
        } else if open && !close_modal {
            self.inject_modal = Some(state);
        }
    }

    fn show_submodule_picker_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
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

    let mut trig = if resp.double_clicked() {
        Some(RowTrigger::Activate(idx))
    } else if resp.clicked() {
        Some(RowTrigger::Select(idx))
    } else {
        None
    };

    if matches!(row, GitLogRow::Commit(_)) {
        resp.context_menu(|ui| {
            if ui.button("Open Diff (Enter)").clicked() {
                trig = Some(RowTrigger::Activate(idx));
                ui.close_menu();
            }
            if ui.button("Toggle Base Commit (Tab)").clicked() {
                trig = Some(RowTrigger::ToggleBase(idx));
                ui.close_menu();
            }
            ui.separator();
            if ui.button("Inject Local Changes... (Ctrl+K)").clicked() {
                trig = Some(RowTrigger::Inject(idx));
                ui.close_menu();
            }
            if ui.button("Amend Commit Message... (Ctrl+G)").clicked() {
                trig = Some(RowTrigger::AmendMessage(idx));
                ui.close_menu();
            }
        });
    }

    trig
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

    fn sample_commit() -> GitLogCommit {
        GitLogCommit {
            full_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            short_hash: "0123456".into(),
            date: "2026-12-18 18:00:00".into(),
            author_email: "dev@example.com".into(),
            branches: Vec::new(),
            subject: "Initial subject".into(),
            is_upstream_base: false,
        }
    }

    fn noop_external_editor() -> ExternalEditorConfig {
        #[cfg(unix)]
        let command = "true {file}".into();
        #[cfg(not(unix))]
        let command = "cmd /c exit 0".into();
        ExternalEditorConfig {
            use_default_system_editor: false,
            command,
        }
    }

    #[test]
    fn amend_modal_edits_internally_syncs_external_file_and_cleans_up_on_drop() {
        let mut state = AmendModalState::new(
            sample_commit(),
            "Initial subject\n\nBody text\n",
            ThemeId::Dark,
        );
        assert!(state.external_file.is_none());
        assert_eq!(
            state.editor.buf.rope().to_string(),
            "Initial subject\n\nBody text\n"
        );

        // Internal edit works without creating any temp file.
        assert!(state.editor.replace_content("Edited internally\n"));
        assert!(state.external_file.is_none());
        assert!(state.editor.buf.can_undo());

        // Launch failure cleans up the newly created temp file and records an error notice.
        let bad_ext = ExternalEditorConfig {
            use_default_system_editor: false,
            command: "/nonexistent/contra-missing-editor-bin {file}".into(),
        };
        state.open_in_external_editor(&bad_ext);
        assert!(state.external_file.is_none());
        assert!(state.notice.as_ref().is_some_and(|(_, is_err)| *is_err));

        // Opening in an external editor writes the current internal text to a 0o600 temp file.
        let ext_cfg = noop_external_editor();
        state.open_in_external_editor(&ext_cfg);
        let temp_path = state
            .external_file
            .as_ref()
            .expect("external temp file should be created")
            .path
            .clone();
        assert_eq!(
            std::fs::read_to_string(&temp_path).unwrap(),
            "Edited internally\n"
        );

        // External saves auto-reload back into EditorPane as an undoable edit.
        std::fs::write(&temp_path, "Edited in external editor\n\nExtra details\n").unwrap();
        assert_eq!(
            state.sync_from_external_file(true),
            ExternalSyncOutcome::Reloaded
        );
        assert_eq!(
            state.editor.buf.rope().to_string(),
            "Edited in external editor\n\nExtra details\n"
        );
        assert_eq!(
            state.sync_from_external_file(true),
            ExternalSyncOutcome::Unchanged
        );

        // Undo reverts the external reload back to the prior internal edit.
        assert!(state.editor.undo());
        assert_eq!(state.editor.buf.rope().to_string(), "Edited internally\n");

        // Re-opening after an internal edit updates the existing temp file in place.
        assert!(state.editor.replace_content("Second internal edit\n"));
        state.open_in_external_editor(&ext_cfg);
        assert_eq!(
            state.external_file.as_ref().unwrap().path,
            temp_path
        );
        assert_eq!(
            std::fs::read_to_string(&temp_path).unwrap(),
            "Second internal edit\n"
        );

        // Transient NotFound (e.g. external editor mid-atomic-rename) does not error or clear stamp.
        std::fs::remove_file(&temp_path).unwrap();
        assert_eq!(
            state.sync_from_external_file(true),
            ExternalSyncOutcome::Unchanged
        );

        // Re-opening after deletion recreates a fresh private (0o600) temp file.
        state.open_in_external_editor(&ext_cfg);
        let recreated_path = state.external_file.as_ref().unwrap().path.clone();
        assert_ne!(recreated_path, temp_path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&recreated_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Invalid UTF-8 reports ReadError once and does not spam on subsequent polls,
        // while preserving the latched error message for Apply until valid UTF-8 is saved.
        std::fs::write(&recreated_path, [0xff_u8, 0xfe, 0xfd]).unwrap();
        assert_eq!(
            state.sync_from_external_file(true),
            ExternalSyncOutcome::ReadError
        );
        assert!(state.notice.as_ref().is_some_and(|(_, is_err)| *is_err));
        assert!(state.external_read_error().is_some());
        state.clear_error_notice();
        assert!(state.notice.is_none());
        assert_eq!(
            state.sync_from_external_file(true),
            ExternalSyncOutcome::Unchanged
        );
        assert!(state.external_read_error().is_some());
        std::fs::write(&recreated_path, "Recovered message\n").unwrap();
        assert_eq!(
            state.sync_from_external_file(true),
            ExternalSyncOutcome::Reloaded
        );
        assert!(state.external_read_error().is_none());

        // Dropping the modal state removes the temporary file.
        drop(state);
        assert!(!recreated_path.exists());
    }

    #[test]
    fn amend_modal_autofocuses_types_handles_shortcuts_and_keeps_stable_height() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        crate::fonts::apply_ui_font_size(&ctx, 18.0);
        let palette = Palette::dark();
        let editor_cfg = AmendEditorConfig {
            font_size: 13.0,
            font_generation: 0,
            view_opts: EditorViewOptions::default(),
            wrap_to_window: true,
        };
        let ext_cfg = noop_external_editor();
        let mut tab = GitLogTab::new(&ctx, 1, dir.path().to_path_buf(), None);
        tab.load_handle = None;
        tab.amend_modal = Some(AmendModalState::new(sample_commit(), "", ThemeId::Dark));

        // Frame 0 requests focus on EditorPane (and triggers repaint); Frame 1 gains
        // focus (and triggers repaint); Frame 2 registers EditorPane's Tab focus lock;
        // Frame 3 delivers live typing, Enter, and Tab.
        for _ in 0..3 {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
            });
        }
        let type_input = egui::RawInput {
            events: vec![
                egui::Event::Text("Hello".into()),
                egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                egui::Event::Key {
                    key: Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                egui::Event::Text("world".into()),
            ],
            ..Default::default()
        };
        let _ = ctx.run(type_input, |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert_eq!(
            tab.amend_modal
                .as_ref()
                .unwrap()
                .editor
                .buf
                .rope()
                .to_string(),
            "Hello\n        world"
        );

        // Window height stays stable across repeated repaints even with enlarged ui_font_size.
        let window_id = tab.id.with("amend_msg_modal");
        let mut heights = Vec::new();
        for _ in 0..4 {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
            });
            let h = ctx.memory(|m| m.area_rect(window_id)).unwrap().height();
            heights.push(h);
        }
        assert!(
            (heights[3] - heights[1]).abs() < 1.0,
            "modal height should not grow across frames: {heights:?}"
        );

        // Ctrl+Enter on an effectively empty message keeps the modal open with an error notice.
        assert!(tab
            .amend_modal
            .as_mut()
            .unwrap()
            .editor
            .replace_content("# only comment\n"));
        let ctrl_enter = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let _ = ctx.run(ctrl_enter, |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let modal = tab
            .amend_modal
            .as_mut()
            .expect("empty message should keep modal open");
        assert!(tab.mutation_modal.is_none());
        assert!(modal.notice.as_ref().is_some_and(|(_, is_err)| *is_err));

        // Ctrl+Z inside the modal undoes edits in the internal editor and clears the error notice.
        let ctrl_z = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Z,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let _ = ctx.run(ctrl_z, |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let modal = tab.amend_modal.as_ref().unwrap();
        assert_eq!(modal.editor.buf.rope().to_string(), "Hello\n        world");
        assert!(modal.notice.is_none());

        // Alt+E launches the configured external editor and strips any companion Text("e").
        let alt_e = egui::RawInput {
            events: vec![
                egui::Event::Key {
                    key: Key::E,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::ALT,
                },
                egui::Event::Text("e".into()),
            ],
            ..Default::default()
        };
        let _ = ctx.run(alt_e, |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let modal = tab.amend_modal.as_ref().unwrap();
        let ext_path = modal
            .external_file
            .as_ref()
            .expect("Alt+E should create external temp file")
            .path
            .clone();
        assert!(ext_path.exists());
        assert_eq!(modal.editor.buf.rope().to_string(), "Hello\n        world");

        // Escape while the editor context menu is open does not dismiss or prompt.
        tab.amend_modal.as_mut().unwrap().editor_context_menu_open = true;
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
        let _ = ctx.run(esc(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.amend_modal.is_some());
        assert!(!tab.amend_modal.as_ref().unwrap().confirm_discard);

        // Escape with dirty edits opens the discard confirmation dialog instead of closing.
        tab.amend_modal.as_mut().unwrap().editor_context_menu_open = false;
        let _ = ctx.run(esc(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.amend_modal.as_ref().unwrap().confirm_discard);

        // A second Escape dismisses the confirmation dialog and returns to editing.
        let _ = ctx.run(esc(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let modal = tab.amend_modal.as_ref().unwrap();
        assert!(!modal.confirm_discard);
        assert_eq!(modal.editor.buf.rope().to_string(), "Hello\n        world");
        // Repaint one frame so the Amend modal buttons re-enable after the dialog closes.
        let cancel_frame = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });

        let find_button_center = |shapes: &[egui::epaint::ClippedShape], label: &str| {
            fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
                match shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                        Some(t.pos + t.galley.rect.center().to_vec2())
                    }
                    egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| visit(s, label)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|c| visit(&c.shape, label))
        };
        let click_button = |pos: egui::Pos2, pressed: bool| egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        };

        // Clicking the Cancel button on a dirty modal also opens the discard confirmation dialog.
        assert!(find_button_center(&cancel_frame.shapes, "Apply (Ctrl+Enter)").is_some());
        assert!(find_button_center(&cancel_frame.shapes, "Editor (Alt+E)").is_some());
        let cancel_pos = find_button_center(&cancel_frame.shapes, "Cancel (ESC)")
            .expect("Cancel (ESC) button should be painted");
        let _ = ctx.run(click_button(cancel_pos, true), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let confirm_out = ctx.run(click_button(cancel_pos, false), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.amend_modal.as_ref().unwrap().confirm_discard);

        // Clicking "Discard" closes the modal and removes the external temp file.
        let discard_pos = find_button_center(&confirm_out.shapes, "Discard")
            .expect("Discard button should be painted");
        let _ = ctx.run(click_button(discard_pos, true), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let _ = ctx.run(click_button(discard_pos, false), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.amend_modal.is_none());
        assert!(!ext_path.exists());

        // Escape on a clean modal whose external file was edited before the poll tick
        // syncs the external save first and prompts before discarding.
        tab.amend_modal = Some(AmendModalState::new(sample_commit(), "Clean\n", ThemeId::Dark));
        tab.amend_modal
            .as_mut()
            .unwrap()
            .open_in_external_editor(&ext_cfg);
        let ext_path2 = tab
            .amend_modal
            .as_ref()
            .unwrap()
            .external_file
            .as_ref()
            .unwrap()
            .path
            .clone();
        std::fs::write(&ext_path2, "Edited externally\n").unwrap();
        let _ = ctx.run(esc(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.amend_modal.as_ref().unwrap().confirm_discard);
        assert_eq!(
            tab.amend_modal
                .as_ref()
                .unwrap()
                .editor
                .buf
                .rope()
                .to_string(),
            "Edited externally\n"
        );
        tab.amend_modal = None;
        assert!(!ext_path2.exists());

        // Escape on a clean modal closes immediately without prompting.
        tab.amend_modal = Some(AmendModalState::new(sample_commit(), "Clean\n", ThemeId::Dark));
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let _ = ctx.run(esc(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.amend_modal.is_none());
    }

    #[test]
    fn initial_focus_stays_on_first_row_when_meta_arrives_after_commits() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = GitLogStreamHandle::from_receiver(rx);
        let mut tab = GitLogTab::new_with_stream(2, dir.path().to_path_buf(), None, handle);

        // Commits arrive before Meta; initial selection is provisionally row 0 (first commit).
        tx.send(GitLogEvent::CommitsBatch(vec![sample_commit()])).unwrap();
        tab.poll_background(&ctx);
        assert_eq!(tab.selected_row, Some(0));
        assert!(matches!(tab.rows[0], GitLogRow::Commit(_)));

        // Meta arrives with main_dirty == true -> [Local changes] becomes row 0, and
        // because the user hasn't interacted yet, focus moves to row 0 ([Local changes]).
        tx.send(GitLogEvent::Meta {
            main_dirty: true,
            parent_repo: None,
            submodules: Vec::new(),
        })
        .unwrap();
        tab.poll_background(&ctx);
        assert_eq!(tab.selected_row, Some(0));
        assert!(matches!(tab.rows[0], GitLogRow::LocalChanges));

        // Once the user explicitly selects the commit row (row 1), a subsequent Meta
        // update inserting another header keeps the user's commit selected (shifted to row 2).
        tab.set_selected_row(Some(1));
        tab.user_selected = true;
        tx.send(GitLogEvent::Meta {
            main_dirty: true,
            parent_repo: Some(dir.path().to_path_buf()),
            submodules: Vec::new(),
        })
        .unwrap();
        tab.poll_background(&ctx);
        assert_eq!(tab.selected_row, Some(2));
        assert!(matches!(tab.rows[2], GitLogRow::Commit(_)));

        // Post-refresh restore: when CommitsBatch restores pending_restore_key before
        // Meta arrives, Meta keeps that restored commit selected instead of snapping to row 0.
        let mut commit2 = sample_commit();
        commit2.full_hash = "2222222222222222222222222222222222222222".into();
        commit2.short_hash = "2222222".into();
        let (tx2, rx2) = std::sync::mpsc::channel();
        let mut tab2 = GitLogTab::new_with_stream(
            3,
            dir.path().to_path_buf(),
            None,
            GitLogStreamHandle::from_receiver(rx2),
        );
        tab2.pending_restore_key = Some(GitLogRow::Commit(commit2.clone()).stable_key());
        tx2.send(GitLogEvent::CommitsBatch(vec![sample_commit(), commit2.clone()]))
            .unwrap();
        tab2.poll_background(&ctx);
        assert_eq!(tab2.selected_row, Some(1));
        assert!(tab2.user_selected);
        tx2.send(GitLogEvent::Meta {
            main_dirty: true,
            parent_repo: None,
            submodules: Vec::new(),
        })
        .unwrap();
        tab2.poll_background(&ctx);
        assert_eq!(tab2.selected_row, Some(2));
        assert_eq!(
            tab2.selected_key.as_deref(),
            Some(GitLogRow::Commit(commit2).stable_key().as_str())
        );

        // Post-amend/inject refresh where the old commit hash vanished: even when
        // CommitsBatch arrives before Meta, fallback lands on row 0 ([Local changes]).
        let (tx3, rx3) = std::sync::mpsc::channel();
        let mut tab3 = GitLogTab::new_with_stream(
            4,
            dir.path().to_path_buf(),
            None,
            GitLogStreamHandle::from_receiver(rx3),
        );
        tab3.pending_restore_key = Some("commit:deadbeef".into());
        tx3.send(GitLogEvent::CommitsBatch(vec![sample_commit()]))
            .unwrap();
        tab3.poll_background(&ctx);
        assert_eq!(tab3.selected_row, Some(0));
        tx3.send(GitLogEvent::Meta {
            main_dirty: true,
            parent_repo: None,
            submodules: Vec::new(),
        })
        .unwrap();
        tab3.poll_background(&ctx);
        assert_eq!(tab3.selected_row, Some(0));
        assert!(matches!(tab3.rows[0], GitLogRow::LocalChanges));

        // Pressing Tab (toggle_base_on_selected) on row 0 before Meta arrives marks
        // user_selected so Meta keeps focus on that commit instead of snapping to row 0.
        let (tx4, rx4) = std::sync::mpsc::channel();
        let mut tab4 = GitLogTab::new_with_stream(
            5,
            dir.path().to_path_buf(),
            None,
            GitLogStreamHandle::from_receiver(rx4),
        );
        tx4.send(GitLogEvent::CommitsBatch(vec![sample_commit()]))
            .unwrap();
        tab4.poll_background(&ctx);
        tab4.toggle_base_on_selected();
        assert!(tab4.user_selected);
        tx4.send(GitLogEvent::Meta {
            main_dirty: true,
            parent_repo: None,
            submodules: Vec::new(),
        })
        .unwrap();
        tab4.poll_background(&ctx);
        assert_eq!(tab4.selected_row, Some(1));
        assert!(matches!(tab4.rows[1], GitLogRow::Commit(_)));
    }

    #[test]
    fn mutation_modal_streams_output_auto_closes_on_success_and_stays_open_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let editor_cfg = AmendEditorConfig {
            font_size: 13.0,
            font_generation: 0,
            view_opts: EditorViewOptions::default(),
            wrap_to_window: true,
        };
        let ext_cfg = noop_external_editor();
        let mut tab = GitLogTab::new(&ctx, 10, dir.path().to_path_buf(), None);
        tab.load_handle = None;

        let make_test_handle = || {
            let (tx, rx) = std::sync::mpsc::channel();
            let cancel = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
            let handle = GitLogMutationHandle::from_parts(rx, std::sync::Arc::clone(&cancel));
            (tx, cancel, handle)
        };

        // 1. Success path: dialog stays open while running, ignores Esc, streams output,
        // and closes automatically once all commands succeed.
        let (tx, _cancel, handle) = make_test_handle();
        tab.start_mutation(
            "Inject into 1234567".into(),
            "Injecting 1 file(s) into 1234567...".into(),
            handle,
        );
        assert!(tab.is_mutating());
        assert!(tab.has_modal_open());

        tx.send(GitLogMutationEvent::Output("$ git add -- a.txt\n".into()))
            .unwrap();
        tx.send(GitLogMutationEvent::Output("stdout line\n".into()))
            .unwrap();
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
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(
            tab.mutation_modal.is_some(),
            "Esc must not close the execution dialog while commands are still running"
        );
        assert_eq!(
            tab.mutation_modal.as_ref().unwrap().log,
            "$ git add -- a.txt\nstdout line\n"
        );

        tx.send(GitLogMutationEvent::Finished(
            GitLogMutationOutcome::Succeeded {
                summary: "Injected 1 file(s) into 1234567.".into(),
                has_warnings: false,
            },
        ))
        .unwrap();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(
            tab.mutation_modal.is_none(),
            "dialog should close automatically when all commands succeed"
        );
        assert_eq!(
            tab.status_message.as_deref(),
            Some("Injected 1 file(s) into 1234567.")
        );

        // 2. Failure path: dialog stays open with full streamed log and closes on Esc.
        let (tx_err, _cancel_err, handle_err) = make_test_handle();
        tab.start_mutation(
            "Amend Commit Message (1234567)".into(),
            "Amending 1234567...".into(),
            handle_err,
        );
        for i in 0..40 {
            tx_err
                .send(GitLogMutationEvent::Output(format!("log line {i}\n")))
                .unwrap();
        }
        tx_err
            .send(GitLogMutationEvent::Finished(
                GitLogMutationOutcome::Failed("git commit --amend failed (exit code 1).".into()),
            ))
            .unwrap();

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(!tab.is_mutating());
        let modal = tab
            .mutation_modal
            .as_ref()
            .expect("dialog should stay open when a git command fails");
        assert!(modal.log.contains("log line 0\n"));
        assert!(modal.log.contains("log line 39\n"));
        assert!(matches!(modal.status, MutationStatus::Failed(_)));

        // Pressing Esc after failure closes the dialog.
        let _ = ctx.run(esc, |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(
            tab.mutation_modal.is_none(),
            "dialog should close on Esc once finished with failure"
        );
    }

    #[test]
    fn mutation_modal_buttons_disconnect_scroll_and_tail_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let editor_cfg = AmendEditorConfig {
            font_size: 13.0,
            font_generation: 0,
            view_opts: EditorViewOptions::default(),
            wrap_to_window: true,
        };
        let ext_cfg = noop_external_editor();
        let mut tab = GitLogTab::new(&ctx, 11, dir.path().to_path_buf(), None);
        tab.load_handle = None;

        let find_button_center = |shapes: &[egui::epaint::ClippedShape], label: &str| {
            fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
                match shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                        Some(t.pos + t.galley.rect.center().to_vec2())
                    }
                    egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| visit(s, label)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|c| visit(&c.shape, label))
        };
        let click_button = |pos: egui::Pos2, pressed: bool| egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        };

        // 1. Close button is disabled while running; worker disconnect marks it Failed.
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
        tab.start_mutation(
            "Inject into abcdef1".into(),
            "Injecting 1 file(s) into abcdef1...".into(),
            GitLogMutationHandle::from_parts(rx, cancel),
        );
        for i in 0..80 {
            tx.send(GitLogMutationEvent::Output(format!("stream line {i}\n")))
                .unwrap();
        }
        // Frame 0 is egui's window sizing pass; frame 1 paints the modal and settles scroll.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let running_out = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let close_pos = find_button_center(&running_out.shapes, "Close")
            .expect("Close button should be rendered while running");
        let _ = ctx.run(click_button(close_pos, true), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let _ = ctx.run(click_button(close_pos, false), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(
            tab.mutation_modal.is_some(),
            "disabled Close button must not dismiss dialog while running"
        );

        // Verify ScrollArea actually scrolled down to the bottom of the 80 streamed lines.
        assert!(
            tab.mutation_modal.as_ref().unwrap().scroll_y > 200.0,
            "expected scroll offset near bottom, got {}",
            tab.mutation_modal.as_ref().unwrap().scroll_y
        );
        // Dropping sender simulates unexpected worker termination -> transitions to Failed.
        drop(tx);
        let failed_out = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(!tab.is_mutating());
        let modal = tab.mutation_modal.as_ref().unwrap();
        assert!(matches!(modal.status, MutationStatus::Failed(_)));
        assert!(modal
            .log
            .contains("Git operation worker terminated unexpectedly."));

        // Verify Copy button copies the full streamed log.
        let copy_pos = find_button_center(&failed_out.shapes, "Copy")
            .expect("Copy button should be rendered");
        let _ = ctx.run(click_button(copy_pos, true), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let copy_out = ctx.run(click_button(copy_pos, false), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(
            copy_out.platform_output.commands.iter().any(|cmd| matches!(
                cmd,
                egui::OutputCommand::CopyText(text)
                    if text.contains("stream line 0\n") && text.contains("stream line 79\n")
            )),
            "Copy button should copy the full log to clipboard"
        );

        // Verify clicking Close after failure dismisses the dialog.
        let close_pos = find_button_center(&copy_out.shapes, "Close")
            .expect("Close button should be rendered after failure");
        let _ = ctx.run(click_button(close_pos, true), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let _ = ctx.run(click_button(close_pos, false), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(
            tab.mutation_modal.is_none(),
            "clicking Close after failure should close the dialog"
        );

        // 2. Tail-preserving truncation keeps newest lines and handles multi-byte UTF-8 safely.
        let (_tx2, rx2) = std::sync::mpsc::channel();
        let handle2 = GitLogMutationHandle::from_parts(
            rx2,
            std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new()),
        );
        let mut state = MutationModalState::new(99, "t".into(), "a".into(), handle2);
        let repeated = "日本語line\n".repeat(45_000);
        state.append_output(&repeated);
        state.append_output("FINAL_ERROR_LINE\n");
        assert!(state.log.len() <= MAX_MUTATION_LOG_BYTES);
        assert!(state.log.starts_with(TRUNCATED_LOG_BANNER));
        assert!(state.log.ends_with("FINAL_ERROR_LINE\n"));
        assert_eq!(state.log.matches(TRUNCATED_LOG_BANNER).count(), 1);
    }

    #[test]
    fn mutation_modal_cancel_button_and_exit_zero_warnings_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let editor_cfg = AmendEditorConfig {
            font_size: 13.0,
            font_generation: 0,
            view_opts: EditorViewOptions::default(),
            wrap_to_window: true,
        };
        let ext_cfg = noop_external_editor();
        let mut tab = GitLogTab::new(&ctx, 12, dir.path().to_path_buf(), None);
        tab.load_handle = None;

        let find_button_center = |shapes: &[egui::epaint::ClippedShape], label: &str| {
            fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
                match shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                        Some(t.pos + t.galley.rect.center().to_vec2())
                    }
                    egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| visit(s, label)),
                    _ => None,
                }
            }
            shapes.iter().find_map(|c| visit(&c.shape, label))
        };
        let click_button = |pos: egui::Pos2, pressed: bool| egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        };

        // 1. Clicking Cancel while running signals cancellation and transitions to Cancelling,
        // then Cancelled unlocks Close/Esc.
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
        tab.start_mutation(
            "Amend Commit Message (abcdef1)".into(),
            "Amending abcdef1...".into(),
            GitLogMutationHandle::from_parts(rx, std::sync::Arc::clone(&cancel)),
        );
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let running_out = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let cancel_pos = find_button_center(&running_out.shapes, "Cancel")
            .expect("Cancel button should be visible while running");
        let _ = ctx.run(click_button(cancel_pos, true), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let _ = ctx.run(click_button(cancel_pos, false), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(cancel.is_cancelled(), "Cancel button must cancel the token");
        assert!(matches!(
            tab.mutation_modal.as_ref().unwrap().status,
            MutationStatus::Cancelling
        ));

        tx.send(GitLogMutationEvent::Finished(
            GitLogMutationOutcome::Cancelled("Amend cancelled during git rebase.".into()),
        ))
        .unwrap();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(!tab.is_mutating());
        assert!(matches!(
            tab.mutation_modal.as_ref().unwrap().status,
            MutationStatus::Cancelled(_)
        ));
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
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.mutation_modal.is_none());

        // 2. Exit-0 completion with warnings keeps the dialog open so the user sees them.
        let (tx_warn, rx_warn) = std::sync::mpsc::channel();
        let cancel_warn = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
        tab.start_mutation(
            "Inject into abcdef1".into(),
            "Injecting 1 file(s) into abcdef1...".into(),
            GitLogMutationHandle::from_parts(rx_warn, cancel_warn),
        );
        tx_warn
            .send(GitLogMutationEvent::Output(
                "Applying autostash resulted in conflicts.\n".into(),
            ))
            .unwrap();
        tx_warn
            .send(GitLogMutationEvent::Finished(
                GitLogMutationOutcome::Succeeded {
                    summary: "Injected 1 file(s) into abcdef1.".into(),
                    has_warnings: true,
                },
            ))
            .unwrap();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let modal = tab
            .mutation_modal
            .as_ref()
            .expect("exit-0 warning must keep mutation dialog open");
        assert!(matches!(
            modal.status,
            MutationStatus::SucceededWithWarnings(_)
        ));
        assert_eq!(
            tab.status_message.as_deref(),
            Some("Injected 1 file(s) into abcdef1.")
        );
        let _ = ctx.run(esc, |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.mutation_modal.is_none());
    }

    #[test]
    fn failed_amend_restores_user_draft_when_mutation_dialog_closes() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let editor_cfg = AmendEditorConfig {
            font_size: 13.0,
            font_generation: 0,
            view_opts: EditorViewOptions::default(),
            wrap_to_window: true,
        };
        let ext_cfg = noop_external_editor();
        let mut tab = GitLogTab::new(&ctx, 77, dir.path().to_path_buf(), None);
        tab.load_handle = None;

        tab.open_test_amend_modal(false);
        tab.amend_modal
            .as_mut()
            .unwrap()
            .editor
            .replace_content("Carefully written multi-paragraph draft\n\nBody text\n");

        // Trigger Apply via Ctrl+Enter against an uninitialized repo so `git commit --amend` fails.
        let ctrl_enter = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let _ = ctx.run(ctrl_enter, |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.amend_modal.is_none());
        assert!(tab.mutation_modal.is_some());
        assert!(
            tab.has_unsaved_changes(),
            "stashed amend draft must still count as unsaved while mutation runs or awaits dismissal"
        );

        // Wait for the background amend worker to report failure.
        let deadline = Instant::now() + Duration::from_secs(5);
        while tab.is_mutating() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                tab.poll_mutation(ctx);
            });
        }
        assert!(!tab.is_mutating());
        assert!(matches!(
            tab.mutation_modal.as_ref().unwrap().status,
            MutationStatus::Failed(_)
        ));

        // Dismissing the failure log with Escape restores `AmendModalState` with the user's draft intact.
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
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        assert!(tab.mutation_modal.is_none());
        let restored = tab
            .amend_modal
            .as_ref()
            .expect("closing failed mutation dialog must restore AmendModalState");
        assert_eq!(
            restored.editor.buf.rope().to_string(),
            "Carefully written multi-paragraph draft\n\nBody text\n"
        );
        assert!(restored.notice.as_ref().is_some_and(|(_, is_err)| *is_err));
    }

    #[test]
    fn preview_selection_debounce_and_font_generation_cache_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let palette = Palette::for_theme(ThemeId::Dark);
        let mut tab = GitLogTab::new(&ctx, 88, dir.path().to_path_buf(), None);
        tab.load_handle = None;
        tab.rows = vec![
            GitLogRow::LocalChanges,
            GitLogRow::AllSubmodules,
        ];
        tab.set_selected_row(Some(0));

        // Initial selection spawns immediately without debounce.
        tab.ensure_preview_for_selection(&ctx);
        assert_eq!(tab.preview_generation, 1);
        assert!(tab.preview_debounce.is_none());

        // Rapid selection change arms the debounce timer instead of spawning immediately.
        tab.set_selected_row(Some(1));
        tab.ensure_preview_for_selection(&ctx);
        assert_eq!(tab.preview_generation, 1);
        assert!(tab.preview_debounce.is_some());

        // Once the debounce deadline passes, the preview worker spawns.
        std::thread::sleep(PREVIEW_DEBOUNCE + Duration::from_millis(10));
        tab.ensure_preview_for_selection(&ctx);
        assert_eq!(tab.preview_generation, 2);
        assert!(tab.preview_debounce.is_none());

        // `cached_preview_galley` hits on matching keys and rebuilds when `font_generation` advances.
        let mut cache: PreviewGalleyCache = None;
        let font_id = FontId::monospace(12.0);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let g1 = cached_preview_galley(ui, &mut cache, 1, 0, "hello", &font_id, &palette);
                let g2 = cached_preview_galley(ui, &mut cache, 1, 0, "ignored", &font_id, &palette);
                assert!(Arc::ptr_eq(&g1, &g2), "same key must hit galley cache");
                assert_eq!(g2.text(), "hello");
                let g3 = cached_preview_galley(ui, &mut cache, 1, 1, "world", &font_id, &palette);
                assert!(
                    !Arc::ptr_eq(&g1, &g3) && g3.text() == "world",
                    "font_generation bump must invalidate cached preview galley"
                );
            });
        });
    }
}
