use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, pos2, vec2, Align, CentralPanel, FontId, Id, Key, Label, Modifiers, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, TextEdit, TopBottomPanel, Ui, Window,
};

use crate::editor_pane::{
    drain_undo_redo_shortcuts, gutter_width_for_lines, wrap_cols_for_pane_width,
    EditorContextAction, EditorContextMenuState, EditorPane, EditorViewOptions, RowDecoration,
};
use crate::external_editor::ExternalEditorConfig;
use crate::fonts::tree_font_metrics;
use crate::git_log::{
    create_private_temp_file, spawn_amend_commit_message, spawn_dirty_file_preview,
    spawn_inject_files, strip_commit_message_comments, DirtyFileItem, GitLogCommit,
    GitLogMutationHandle, GitLogPreviewResult,
};
use crate::syntax::CompiledFiletypeMappings;
use crate::text_buf::{DiskStamp, TextBuffer};
use crate::theme::{Palette, ThemeId};

use super::ansi::{cached_preview_galley, PreviewGalleyCache};
use super::GitLogTab;

const EXTERNAL_AMEND_POLL_INTERVAL: Duration = Duration::from_millis(500);
pub(super) const MAX_MUTATION_LOG_BYTES: usize = 512 * 1024;
pub(super) const TRUNCATED_LOG_BANNER: &str = "[earlier output truncated]\n";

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


pub(super) struct SubmodulePickerState {
    pub(super) selected: usize,
}

pub(super) struct InjectModalState {
    pub(super) target_hash: String,
    pub(super) target_short: String,
    pub(super) target_subject: String,
    pub(super) files: Vec<DirtyFileItem>,
    pub(super) injectable: Vec<bool>,
    pub(super) checked: Vec<bool>,
    pub(super) selected_idx: usize,
    pub(super) preview_generation: u64,
    pub(super) preview_loaded_idx: Option<usize>,
    pub(super) preview_text: String,
    pub(super) preview_galley_cache: PreviewGalleyCache,
    pub(super) preview_rx: Option<Receiver<GitLogPreviewResult>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExternalSyncOutcome {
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

pub(super) struct ExternalAmendFile {
    pub(super) path: PathBuf,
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

pub(super) struct AmendModalState {
    target_hash: String,
    target_short: String,
    target_subject: String,
    pub(super) editor: EditorPane,
    request_focus: bool,
    pub(super) editor_context_menu_open: bool,
    pub(super) confirm_discard: bool,
    pub(super) external_file: Option<ExternalAmendFile>,
    pub(super) notice: Option<(String, bool)>,
}

impl AmendModalState {
    pub(super) fn new(commit: GitLogCommit, message: &str, theme_id: ThemeId) -> Self {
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

    pub(super) fn clear_error_notice(&mut self) {
        if self.notice.as_ref().is_some_and(|(_, is_err)| *is_err) {
            self.notice = None;
        }
    }

    pub(super) fn external_read_error(&self) -> Option<&str> {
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
    pub(super) fn sync_from_external_file(&mut self, force: bool) -> ExternalSyncOutcome {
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
    pub(super) fn open_in_external_editor(&mut self, external_editor: &ExternalEditorConfig) {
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
        // Yield modal shortcuts (Escape, Ctrl+Z, Ctrl+Enter, Alt+E) while an IME composition
        // is active so cancelling or editing preedit does not dismiss the modal or mutate history.
        if popup_open
            || self.confirm_discard
            || self.editor.has_ime_preedit()
            || crate::editor_pane::ctx_has_ime_activity(ctx)
        {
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


pub(super) enum MutationStatus {
    Running,
    Cancelling,
    SucceededWithWarnings(String),
    Cancelled(String),
    Failed(String),
}

impl MutationStatus {
    pub(super) fn is_in_flight(&self) -> bool {
        matches!(self, Self::Running | Self::Cancelling)
    }
}

pub(super) struct MutationModalState {
    generation: u64,
    title: String,
    pub(super) activity_label: String,
    pub(super) handle: Option<GitLogMutationHandle>,
    pub(super) log: String,
    pub(super) status: MutationStatus,
    pub(super) scroll_to_bottom: bool,
    pub(super) scroll_y: f32,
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
    pub(super) fn new(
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
    pub(super) fn append_output(&mut self, chunk: &str) {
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


impl GitLogTab {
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
                    // Type-ahead: a typed character jumps to the first submodule
                    // whose path starts with it.
                    let typed = i.events.iter().find_map(|event| match event {
                        egui::Event::Text(text) => text.chars().next(),
                        _ => None,
                    });
                    if let Some(idx) = typed.and_then(|ch| {
                        crate::git_log::find_submodule_by_initial(&self.submodules, ch)
                    }) {
                        picker.selected = idx;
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

