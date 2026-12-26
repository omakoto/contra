use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, vec2, Align, CentralPanel, EventFilter, FontId, Id, Key, Label, Layout, Modifiers, Rect,
    RichText, ScrollArea, Sense, Stroke, StrokeKind, TopBottomPanel, Ui, Window,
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
    GitLogMutationHandle, GitLogPreviewResult, GitLogTaskHandle, PreparedInjectData,
};
use crate::syntax::CompiledFiletypeMappings;
use crate::text_buf::{DiskStamp, TextBuffer};
use crate::theme::{Palette, ThemeId};

use super::ansi::{cached_preview_galley, PreviewGalleyCache};
use super::GitLogTab;

const EXTERNAL_AMEND_POLL_INTERVAL: Duration = Duration::from_millis(500);
pub(super) const MAX_MUTATION_LOG_BYTES: usize = 512 * 1024;
pub(super) const MAX_MUTATION_LOG_HIGH_WATER: usize = MAX_MUTATION_LOG_BYTES * 2;
pub(super) const TRUNCATED_LOG_BANNER: &str = "[earlier output truncated]\n";
const MAX_MUTATION_DISPLAY_LINE_BYTES: usize = 16 * 1024;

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
    pub(super) request_focus: bool,
}

pub(super) struct InjectModalState {
    pub(super) target_hash: String,
    pub(super) target_short: String,
    pub(super) target_subject: String,
    pub(super) files: Vec<DirtyFileItem>,
    pub(super) injectable: Vec<bool>,
    pub(super) checked: Vec<bool>,
    pub(super) checked_count: usize,
    pub(super) selected_idx: usize,
    pub(super) scroll_y: f32,
    pub(super) viewport_h: f32,
    pub(super) pending_scroll_to: Option<f32>,
    pub(super) request_focus: bool,
    pub(super) preview_generation: u64,
    pub(super) preview_loaded_idx: Option<usize>,
    pub(super) preview_debounce: Option<(usize, Instant)>,
    pub(super) preview_text: String,
    pub(super) preview_galley_cache: PreviewGalleyCache,
    pub(super) preview_handle: Option<GitLogTaskHandle<GitLogPreviewResult>>,
}

impl InjectModalState {
    pub(super) fn new(prepared: PreparedInjectData) -> Self {
        let default_checked = prepared.files.len() == 1
            && prepared.injectable.first().copied().unwrap_or(false);
        let checked = vec![default_checked; prepared.files.len()];
        Self {
            target_hash: prepared.commit.full_hash,
            target_short: prepared.commit.short_hash,
            target_subject: prepared.commit.subject,
            files: prepared.files,
            injectable: prepared.injectable,
            checked,
            checked_count: usize::from(default_checked),
            selected_idx: 0,
            scroll_y: 0.0,
            viewport_h: 180.0,
            pending_scroll_to: None,
            request_focus: true,
            preview_generation: 0,
            preview_loaded_idx: None,
            preview_debounce: None,
            preview_text: String::new(),
            preview_galley_cache: None,
            preview_handle: None,
        }
    }

    pub(super) fn set_checked(&mut self, idx: usize, value: bool) {
        let allowed = value && self.injectable.get(idx).copied().unwrap_or(false);
        if let Some(slot) = self.checked.get_mut(idx) {
            if *slot != allowed {
                *slot = allowed;
                if allowed {
                    self.checked_count += 1;
                } else {
                    self.checked_count = self.checked_count.saturating_sub(1);
                }
            }
        }
    }

    fn toggle_checked(&mut self, idx: usize) {
        let cur = self.checked.get(idx).copied().unwrap_or(false);
        self.set_checked(idx, !cur);
    }

    pub(super) fn select_all(&mut self) {
        let mut count = 0usize;
        for (checked, &can_inject) in self.checked.iter_mut().zip(self.injectable.iter()) {
            *checked = can_inject;
            if can_inject {
                count += 1;
            }
        }
        self.checked_count = count;
    }

    pub(super) fn select_none(&mut self) {
        self.checked.fill(false);
        self.checked_count = 0;
    }

    fn poll_preview(&mut self) {
        let Some(handle) = &self.preview_handle else {
            return;
        };
        match handle.rx.try_recv() {
            Ok(res) => {
                self.preview_handle = None;
                if res.generation == self.preview_generation {
                    self.preview_text = res.text;
                    self.preview_galley_cache = None;
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.preview_handle = None;
                self.preview_text = "Diff preview worker terminated unexpectedly.".into();
                self.preview_galley_cache = None;
            }
        }
    }

    fn ensure_preview(&mut self, ctx: &egui::Context, repo_root: &Path) {
        if self.files.is_empty() {
            return;
        }
        if self.preview_loaded_idx == Some(self.selected_idx) {
            self.preview_debounce = None;
            return;
        }
        // Load immediately when the modal opens; debounce rapid selection changes and
        // cancel superseded preview subprocesses while waiting for selection to settle.
        // Clear `preview_loaded_idx` when cancelling an in-flight worker so returning to
        // that row within the debounce window reloads it.
        if self.preview_loaded_idx.is_some() || self.preview_debounce.is_some() {
            let now = Instant::now();
            match self.preview_debounce {
                Some((pending_idx, deadline)) if pending_idx == self.selected_idx => {
                    if now < deadline {
                        ctx.request_repaint_after(deadline - now);
                        return;
                    }
                }
                _ => {
                    if self.preview_handle.take().is_some() {
                        self.preview_loaded_idx = None;
                    }
                    self.preview_debounce = Some((self.selected_idx, now + super::PREVIEW_DEBOUNCE));
                    ctx.request_repaint_after(super::PREVIEW_DEBOUNCE);
                    return;
                }
            }
        }
        self.preview_debounce = None;
        self.preview_loaded_idx = Some(self.selected_idx);
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview_text = "Loading diff preview...".into();
        self.preview_galley_cache = None;
        self.preview_handle = None;
        self.preview_handle = Some(spawn_dirty_file_preview(
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.preview_generation,
            repo_root.to_path_buf(),
            self.files[self.selected_idx].clone(),
        ));
    }
}

/// Focuses `list_focus_id` when a modal opens or nothing is focused and locks
/// arrow keys onto it while keeping `Tab` unlocked for buttons. Returns `true`
/// when keyboard shortcuts for the list should be handled by the caller.
fn apply_modal_list_focus_lock(ctx: &egui::Context, list_focus_id: Id, request_focus: bool) -> bool {
    let focused_now = ctx.memory(|m| m.focused());
    let focus_on_list = request_focus || focused_now.is_none_or(|id| id == list_focus_id);
    let mut needs_lock_repaint = false;
    if focus_on_list {
        ctx.memory_mut(|m| {
            if m.focused().is_none() || (request_focus && m.focused() != Some(list_focus_id)) {
                m.request_focus(list_focus_id);
            }
            if m.focused() == Some(list_focus_id) {
                if m.had_focus_last_frame(list_focus_id) {
                    m.set_focus_lock_filter(
                        list_focus_id,
                        EventFilter {
                            tab: false,
                            vertical_arrows: true,
                            horizontal_arrows: true,
                            escape: false,
                        },
                    );
                } else {
                    needs_lock_repaint = true;
                }
            }
        });
    }
    if needs_lock_repaint {
        ctx.request_repaint();
    }
    focus_on_list
}

fn finish_modal_list_focus(ui: &Ui, rect: Rect, list_focus_id: Id, request_focus: &mut bool) {
    // Register `list_focus_id` in egui's `used_ids` so it participates in Tab
    // traversal and retains its arrow-key `EventFilter` across frames.
    let resp = ui.interact(rect, list_focus_id, Sense::focusable_noninteractive());
    if *request_focus && !ui.is_sizing_pass() {
        *request_focus = false;
        ui.memory_mut(|m| {
            if m.focused() != Some(list_focus_id) {
                m.request_focus(list_focus_id);
            }
        });
        ui.ctx().request_repaint();
    }
    if resp.gained_focus()
        || resp.lost_focus()
        || (resp.has_focus() && ui.input(|i| i.key_pressed(Key::Tab)))
    {
        ui.ctx().request_repaint();
    }
}

fn consume_modal_list_nav(ctx: &egui::Context, selected: &mut usize, len: usize) -> bool {
    #[derive(Clone, Copy)]
    enum Nav {
        Down,
        Up,
        Home,
        End,
    }
    const BINDINGS: &[(Modifiers, Key, Nav)] = &[
        (Modifiers::NONE, Key::ArrowDown, Nav::Down),
        (Modifiers::NONE, Key::ArrowUp, Nav::Up),
        (Modifiers::NONE, Key::Home, Nav::Home),
        (Modifiers::NONE, Key::End, Nav::End),
    ];
    if len == 0 {
        return false;
    }
    let Some(nav) = ctx.input_mut(|i| crate::consume_exact_binding(i, BINDINGS)) else {
        return false;
    };
    let prev = *selected;
    *selected = match nav {
        Nav::Down => (*selected + 1).min(len - 1),
        Nav::Up => selected.saturating_sub(1),
        Nav::Home => 0,
        Nav::End => len - 1,
    };
    *selected != prev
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
    pub(super) last_read_error: Option<String>,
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
                    if ext.last_read_error.is_none() {
                        return ExternalSyncOutcome::Unchanged;
                    }
                    // Clear a latched transient open/read error once the file reads
                    // back cleanly as valid UTF-8, while keeping persistent invalid
                    // UTF-8 errors latched without re-emitting duplicate ReadErrors.
                    if std::str::from_utf8(&raw_bytes).is_ok() {
                        let prev_err = ext.last_read_error.take();
                        if self.notice.as_ref().is_some_and(|(msg, is_err)| {
                            *is_err && Some(msg.as_str()) == prev_err.as_deref()
                        }) {
                            self.notice = None;
                        }
                    }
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
            self.editor_context_menu_open || egui::Popup::is_any_open(ctx);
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
            let char_w = ui.fonts_mut(|f| f.glyph_width(font_id, 'M').max(4.0));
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
    line_ranges: Vec<std::ops::Range<usize>>,
    pub(super) status: MutationStatus,
    pub(super) scroll_to_bottom: bool,
    pub(super) scroll_y: f32,
    last_hbar_h: f32,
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
            line_ranges: Vec::new(),
            status: MutationStatus::Running,
            scroll_to_bottom: true,
            scroll_y: 0.0,
            last_hbar_h: 0.0,
        }
    }

    /// Appends a single status/notice chunk (e.g. Cancel or close-blocked) and
    /// scrolls it into view, evicting oldest lines once past the high-water cap.
    pub(super) fn append_output(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let prev_len = self.log.len();
        self.log.push_str(chunk);
        if self.trim_log_if_needed() {
            self.rebuild_line_ranges();
        } else {
            self.index_appended_lines(prev_len);
        }
        self.scroll_to_bottom = true;
    }

    /// Replaces the retained log when the producer evicted older unread chunks
    /// from the bounded channel, preserving the truncation banner before `chunks`.
    pub(super) fn replace_with_truncated_batch<S: AsRef<str>>(&mut self, chunks: &[S]) {
        self.log.clear();
        self.log.push_str(TRUNCATED_LOG_BANNER);
        let total: usize = chunks.iter().map(|c| c.as_ref().len()).sum();
        self.log.reserve(total.min(MAX_MUTATION_LOG_HIGH_WATER));
        for chunk in chunks {
            self.log.push_str(chunk.as_ref());
        }
        self.trim_log_if_needed();
        self.rebuild_line_ranges();
        self.scroll_to_bottom = true;
    }

    /// Appends a batch of streamed output chunks and trims at most once.
    pub(super) fn append_batch<S: AsRef<str>>(&mut self, chunks: &[S]) {
        let total: usize = chunks.iter().map(|c| c.as_ref().len()).sum();
        if total == 0 {
            return;
        }
        let prev_len = self.log.len();
        self.log.reserve(total);
        for chunk in chunks {
            self.log.push_str(chunk.as_ref());
        }
        if self.trim_log_if_needed() {
            self.rebuild_line_ranges();
        } else {
            self.index_appended_lines(prev_len);
        }
    }

    fn trim_log_if_needed(&mut self) -> bool {
        if self.log.len() <= MAX_MUTATION_LOG_HIGH_WATER {
            return false;
        }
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
        // Replace the evicted prefix in place so the existing allocation is reused
        // with a single shift instead of cloning the retained tail.
        self.log.replace_range(..drop_at, TRUNCATED_LOG_BANNER);
        if self.log.capacity() > MAX_MUTATION_LOG_HIGH_WATER * 2 {
            self.log.shrink_to(MAX_MUTATION_LOG_HIGH_WATER);
        }
        true
    }

    fn rebuild_line_ranges(&mut self) {
        self.line_ranges.clear();
        self.index_appended_lines(0);
    }

    fn index_appended_lines(&mut self, from_byte: usize) {
        if self.log.is_empty() {
            return;
        }
        // Resume the trailing unterminated line if the previous append did not end in `\n`.
        let mut line_start = if from_byte > 0 && self.log.as_bytes()[from_byte - 1] != b'\n' {
            self.line_ranges
                .pop()
                .map_or(0, |range| range.start)
        } else {
            from_byte
        };
        let bytes = self.log.as_bytes();
        let mut i = from_byte;
        while i < bytes.len() {
            if bytes[i] == b'\n' {
                let end = if i > line_start && bytes[i - 1] == b'\r' {
                    i - 1
                } else {
                    i
                };
                self.line_ranges.push(line_start..end);
                line_start = i + 1;
            }
            i += 1;
        }
        if line_start < bytes.len() {
            let end = bytes.len();
            self.line_ranges.push(line_start..end);
        }
    }

    fn display_line(&self, idx: usize) -> std::borrow::Cow<'_, str> {
        let Some(range) = self.line_ranges.get(idx).cloned() else {
            return std::borrow::Cow::Borrowed("");
        };
        let raw = &self.log[range];
        if raw.len() <= MAX_MUTATION_DISPLAY_LINE_BYTES {
            return std::borrow::Cow::Borrowed(raw);
        }
        let mut cut = MAX_MUTATION_DISPLAY_LINE_BYTES;
        while cut > 0 && !raw.is_char_boundary(cut) {
            cut -= 1;
        }
        std::borrow::Cow::Owned(format!(
            "{} ... [line truncated; click Copy for full output]",
            &raw[..cut]
        ))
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
        self.poll_mutation_for_frame(ctx);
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
                    .frame(
                        egui::Frame::group(ui.style())
                            .fill(ui.visuals().extreme_bg_color)
                            .inner_margin(egui::Margin::symmetric(6, 4)),
                    )
                    .show_inside(ui, |ui| {
                        use eframe::egui::emath::GuiRounding as _;
                        // Zero vertical item spacing before `show_rows` so the scroll
                        // area's stride calculation matches rendered labels, and apply
                        // `epaint`'s pixel rounding so row height matches each galley.
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let font_id = egui::TextStyle::Monospace.resolve(ui.style());
                        let row_height = ui
                            .fonts_mut(|f| f.row_height(&font_id))
                            .round_to_pixels(ui.pixels_per_point())
                            .round_ui()
                            .max(1.0);
                        let line_count = state.line_ranges.len();
                        let avail_h = ui.available_height();
                        let mut scroll = ScrollArea::both()
                            .id_salt(log_scroll_id)
                            .auto_shrink([false, false])
                            .animated(false)
                            .stick_to_bottom(true);
                        let applied_target = if state.scroll_to_bottom && line_count > 0 {
                            // Subtract estimated viewport height so `show_rows` places the
                            // final rows inside the clip rect before `ScrollArea` clamps,
                            // adding 1 pt of slack on overflow so rounding lands squarely
                            // on `available_offset` and re-engages `stick_to_bottom`.
                            let view_h = (avail_h - state.last_hbar_h).max(0.0);
                            let raw_target = (line_count as f32 * row_height - view_h).max(0.0);
                            let target = if raw_target > 0.0 {
                                raw_target + 1.0
                            } else {
                                0.0
                            };
                            scroll = scroll.vertical_scroll_offset(target);
                            Some(raw_target)
                        } else {
                            None
                        };
                        // Virtualize mutation output rows so noisy commands up to the
                        // 1 MiB high-water cap do not clone or re-layout the whole log.
                        let scroll_out =
                            scroll.show_rows(ui, row_height, line_count, |ui, range| {
                                for idx in range {
                                    let line = state.display_line(idx);
                                    ui.add(
                                        Label::new(
                                            RichText::new(line.as_ref()).font(font_id.clone()),
                                        )
                                        .selectable(true)
                                        .extend(),
                                    );
                                }
                            });
                        if !ui.is_sizing_pass() {
                            let prev_hbar_h = state.last_hbar_h;
                            state.last_hbar_h = (avail_h - scroll_out.inner_rect.height()).max(0.0);
                            if let Some(target) = applied_target {
                                let max_offset_y = (scroll_out.content_size.y
                                    - scroll_out.inner_rect.height())
                                .max(0.0);
                                let hbar_grew = state.last_hbar_h > prev_hbar_h + 0.5;
                                if hbar_grew && scroll_out.state.offset.y < max_offset_y - 0.5 {
                                    ui.ctx().request_repaint();
                                } else {
                                    state.scroll_to_bottom = false;
                                    if (scroll_out.state.offset.y - target).abs() > 0.5 {
                                        ui.ctx().request_repaint();
                                    }
                                }
                            } else {
                                state.scroll_to_bottom = false;
                            }
                        }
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

        state.poll_preview();

        let list_focus_id = self.id.with("inject_files_focus");
        let mut close_modal = false;
        let mut do_inject = false;
        let mut kb_moved = false;

        if ctx.input_mut(crate::escape_shortcut_pressed) {
            close_modal = true;
        } else if apply_modal_list_focus_lock(ctx, list_focus_id, state.request_focus) {
            let len = state.files.len();
            kb_moved = consume_modal_list_nav(ctx, &mut state.selected_idx, len);
            const SPACE: &[(Modifiers, Key, ())] = &[(Modifiers::NONE, Key::Space, ())];
            if ctx.input_mut(|i| crate::consume_exact_binding(i, SPACE).is_some()) {
                state.toggle_checked(state.selected_idx);
            }
        }

        if !close_modal {
            state.ensure_preview(ctx, &self.repo_root);
        }

        let selected_before_window = state.selected_idx;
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
                        state.select_all();
                    }
                    if ui.small_button("Select None").clicked() {
                        state.select_none();
                    }
                });
                ui.add_space(4.0);
                let primary_line_h = ui.fonts_mut(|f| f.row_height(&metrics.primary))
                    + 2.0 * ui.spacing().button_padding.y;
                let row_height = metrics
                    .row_height
                    .max(primary_line_h)
                    .max(ui.spacing().interact_size.y);
                let row_stride = row_height + ui.spacing().item_spacing.y;
                if kb_moved {
                    state.pending_scroll_to = crate::scroll_row_into_view(
                        state.selected_idx,
                        state.scroll_y,
                        state.viewport_h,
                        row_stride,
                    );
                }
                let mut scroll = ScrollArea::vertical()
                    .id_salt(self.id.with("inject_files_scroll"))
                    .max_height(180.0)
                    .auto_shrink([false, true]);
                if let Some(y) = state.pending_scroll_to.take() {
                    scroll = scroll.vertical_scroll_offset(y);
                }
                let file_count = state.files.len();
                let scroll_out = scroll.show_rows(ui, row_height, file_count, |ui, range| {
                    for idx in range {
                        let is_sel = idx == state.selected_idx;
                        let can_inject = state.injectable.get(idx).copied().unwrap_or(false);
                        let mut is_checked = can_inject && state.checked[idx];
                        ui.allocate_ui_with_layout(
                            vec2(ui.available_width(), row_height),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                let cb = ui.add_enabled(
                                    can_inject,
                                    egui::Checkbox::without_text(&mut is_checked),
                                );
                                if cb.changed() {
                                    state.set_checked(idx, is_checked);
                                    state.selected_idx = idx;
                                }
                                if !can_inject {
                                    cb.on_disabled_hover_text(
                                        "Cannot inject conflicted entries, staged changes deleted on disk, or index-only deletions where an untracked file exists on disk.",
                                    );
                                }
                                let item = &state.files[idx];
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
                                let raw_label = match &item.orig_path {
                                    Some(orig) => {
                                        format!("{} -> {}", orig.display(), item.path.display())
                                    }
                                    None => item.path.display().to_string(),
                                };
                                let label_text =
                                    raw_label.replace('\r', "\\r").replace('\n', "\\n");
                                let resp = ui.add(
                                    egui::Button::selectable(
                                        is_sel,
                                        RichText::new(label_text).font(metrics.primary.clone()),
                                    )
                                    .truncate(),
                                );
                                if resp.clicked() {
                                    state.selected_idx = idx;
                                    ui.memory_mut(|m| m.request_focus(list_focus_id));
                                }
                            },
                        );
                    }
                });
                state.scroll_y = scroll_out.state.offset.y;
                state.viewport_h = scroll_out.inner_rect.height().max(row_height);
                finish_modal_list_focus(
                    ui,
                    scroll_out.inner_rect,
                    list_focus_id,
                    &mut state.request_focus,
                );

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
                let checked_count = state.checked_count;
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
            state.preview_handle = None;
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
            if state.selected_idx != selected_before_window {
                state.ensure_preview(ctx, &self.repo_root);
            }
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

        let list_focus_id = self.id.with("submodule_picker_focus");
        let mut chosen: Option<PathBuf> = None;
        let mut close_modal = false;
        let mut kb_moved = false;

        if ctx.input_mut(crate::escape_shortcut_pressed) {
            close_modal = true;
        } else if apply_modal_list_focus_lock(ctx, list_focus_id, picker.request_focus) {
            let len = self.submodules.len();
            let prev_sel = picker.selected;
            kb_moved = consume_modal_list_nav(ctx, &mut picker.selected, len);
            if !kb_moved {
                ctx.input(|i| {
                    if !i.modifiers.command && !i.modifiers.alt {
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
            }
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
                    let scroll_out = ScrollArea::vertical()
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
                                    ui.memory_mut(|m| m.request_focus(list_focus_id));
                                }
                            }
                        });
                    finish_modal_list_focus(
                        ui,
                        scroll_out.inner_rect,
                        list_focus_id,
                        &mut picker.request_focus,
                    );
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

