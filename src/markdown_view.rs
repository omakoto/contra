//! Markdown preview rendering helpers and the standalone Markdown viewer tab.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui::{
    self, Align, Id, Key, Layout, Modifiers, RichText, ScrollArea, Sense, Ui, Window,
};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

use crate::external_editor::ExternalEditorConfig;
use crate::shared_buf::{BufferRegistry, BufferVersion, FileKey, SharedBuffer};
use crate::text_buf::{LoadOutcome, TextBuffer};
use crate::theme::Palette;
use crate::RepaintNotifier;

/// Upper bound on bytes read into a standalone Markdown viewer tab so opening
/// an accidentally huge file cannot exhaust memory or freeze layout.
const MAX_MARKDOWN_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Comfortable reading column width when the standalone viewer has extra room.
const MAX_READABLE_COLUMN_WIDTH: f32 = 900.0;

/// Lazily initialized wrapper around [`CommonMarkCache`] so opening non-Markdown
/// tabs avoids loading `syntect`'s default syntax/theme bundles until needed.
#[derive(Default)]
pub struct MarkdownCache {
    inner: Option<CommonMarkCache>,
}

impl MarkdownCache {
    fn get_or_init(&mut self) -> &mut CommonMarkCache {
        self.inner.get_or_insert_with(CommonMarkCache::default)
    }
}

/// Returns `true` when `path` has a recognized Markdown filename extension.
pub fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "mdown" | "mkd" | "mkdn" | "mdx"
            )
        })
}

/// Returns `true` when a syntax display name identifies Markdown.
pub fn is_markdown_syntax_name(name: &str) -> bool {
    name.to_ascii_lowercase().contains("markdown")
}

/// Builds the `file://` prefix passed to `CommonMarkViewer::default_implicit_uri_scheme`
/// so relative image references (such as `screenshots/demo.png`) resolve against
/// the Markdown file's directory rather than the process working directory.
pub(crate) fn base_dir_uri_prefix(base_dir: Option<&Path>) -> String {
    let Some(dir) = base_dir.filter(|d| !d.as_os_str().is_empty()) else {
        return "file://".to_owned();
    };
    let norm = crate::git_vcs::normalize_canonical_path(dir.to_path_buf());
    let mut s = norm.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        s = s.replace('\\', "/");
    }
    if !s.ends_with('/') {
        s.push('/');
    }
    #[cfg(windows)]
    if !s.starts_with('/') {
        return format!("file:///{s}");
    }
    format!("file://{s}")
}

/// Renders `text` as CommonMark / GFM inside `ui`, resolving relative image
/// links against `base_dir` and constraining image widths to `max_width`.
pub fn show_markdown(
    ui: &mut Ui,
    cache: &mut MarkdownCache,
    text: &str,
    base_dir: Option<&Path>,
    max_width: Option<f32>,
) {
    let md_prop = crate::fonts::markdown_proportional_font_family();
    let md_mono = crate::fonts::markdown_monospace_font_family();
    let (has_md_prop, has_md_mono) = ui.fonts(|f| {
        let families = &f.definitions().families;
        (
            families.get(&md_prop).is_some_and(|v| !v.is_empty()),
            families.get(&md_mono).is_some_and(|v| !v.is_empty()),
        )
    });
    ui.scope(|ui| {
        ui.style_mut().url_in_tooltip = true;
        for font_id in ui.style_mut().text_styles.values_mut() {
            match font_id.family {
                egui::FontFamily::Proportional if has_md_prop => {
                    font_id.family = md_prop.clone();
                }
                egui::FontFamily::Monospace if has_md_mono => {
                    font_id.family = md_mono.clone();
                }
                _ => {}
            }
        }
        let mut viewer = CommonMarkViewer::new()
            .default_implicit_uri_scheme(base_dir_uri_prefix(base_dir));
        if let Some(width) = max_width {
            viewer = viewer.max_image_width(Some(width.max(64.0) as usize));
        }
        viewer.show(ui, cache.get_or_init(), text);
    });
}

pub struct MarkdownLoadHandle {
    rx: Receiver<Result<LoadOutcome, String>>,
}

/// Loads a Markdown file on a background thread and wakes the UI via `notifier`.
pub fn spawn_markdown_load(notifier: RepaintNotifier, path: PathBuf) -> MarkdownLoadHandle {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = read_markdown_load(&path);
        let _ = tx.send(result);
        notifier.request_repaint();
    });
    MarkdownLoadHandle { rx }
}

fn read_markdown_load(path: &Path) -> Result<LoadOutcome, String> {
    let meta = std::fs::metadata(path)
        .map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
    if meta.is_dir() {
        return Err(format!("Path is a directory: {}", path.display()));
    }
    if !meta.is_file() {
        return Err(format!(
            "Path is not a regular file: {}",
            path.display()
        ));
    }
    if meta.len() > MAX_MARKDOWN_FILE_BYTES {
        return Err(format!(
            "Markdown file is too large to preview ({:.1} MiB; limit is {} MiB): {}",
            meta.len() as f64 / (1024.0 * 1024.0),
            MAX_MARKDOWN_FILE_BYTES / (1024 * 1024),
            path.display()
        ));
    }
    let outcome = TextBuffer::load_from_path(path)
        .map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
    let is_binary = (outcome.read_only
        && outcome
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("Binary file")))
        || outcome
            .buffer
            .rope()
            .chunks()
            .any(|chunk| chunk.as_bytes().contains(&0));
    if is_binary {
        return Err(format!(
            "File appears to be binary and cannot be rendered as Markdown: {}",
            path.display()
        ));
    }
    if outcome.buffer.rope().len_bytes() as u64 > MAX_MARKDOWN_FILE_BYTES {
        return Err(format!(
            "Markdown file exceeds {} MiB preview limit: {}",
            MAX_MARKDOWN_FILE_BYTES / (1024 * 1024),
            path.display()
        ));
    }
    Ok(outcome)
}

#[cfg(test)]
fn read_markdown_file(path: &Path) -> Result<String, String> {
    read_markdown_load(path).map(|outcome| outcome.buffer.rope().to_string())
}

/// Vertical scroll position and keyboard navigation state shared by standalone
/// [`MarkdownViewTab`] and `FileDiffTab` Markdown preview panes.
#[derive(Default)]
pub(crate) struct MarkdownScrollState {
    scroll_y: f32,
    max_scroll_y: f32,
    viewport_h: f32,
}

impl MarkdownScrollState {
    /// Claims arrow-key focus when appropriate and handles standard scroll keys
    /// (`Up`/`Down`, `PageUp`/`PageDown`, `Space`, `Shift+Space`, `Home`, `End`).
    /// Returns a vertical scroll offset to apply to the `ScrollArea` when the
    /// position changed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_keyboard_scroll(
        &mut self,
        ui: &Ui,
        focus_id: Id,
        allow_shortcuts: bool,
        pointer_focus: bool,
        programmatic_focus: bool,
        auto_claim_if_unfocused: bool,
    ) -> Option<f32> {
        if !allow_shortcuts || !ui.is_enabled() || egui::Popup::is_any_open(ui.ctx()) {
            return None;
        }
        let focused_now = ui.ctx().memory(|m| m.focused());
        let had_other_focus = focused_now.is_some_and(|id| id != focus_id);
        let wants_focus = pointer_focus
            || programmatic_focus
            || (auto_claim_if_unfocused && focused_now.is_none());
        if wants_focus {
            let requested = ui.memory_mut(|m| {
                if m.focused() != Some(focus_id) {
                    m.request_focus(focus_id);
                    true
                } else {
                    false
                }
            });
            if requested {
                // Request a follow-up pass so `set_focus_lock_filter` takes
                // effect once `had_focus_last_frame(focus_id)` becomes true.
                ui.ctx().request_repaint();
            }
        }
        let focus_on_view = focused_now == Some(focus_id) || wants_focus;
        if !focus_on_view {
            return None;
        }
        ui.memory_mut(|m| {
            if m.focused() == Some(focus_id) {
                // Lock arrow keys so egui's spatial focus navigation does not
                // jump onto toolbar buttons or sibling panes, while keeping Tab
                // unlocked for keyboard navigation.
                m.set_focus_lock_filter(
                    focus_id,
                    egui::EventFilter {
                        tab: false,
                        vertical_arrows: true,
                        horizontal_arrows: true,
                        escape: false,
                    },
                );
            }
        });
        // Skip scroll keys on the frame a non-pointer focus transfer pulls focus
        // off another widget (e.g. pressing Space on a toolbar button that opens
        // Markdown preview) so the button's activation key does not also scroll.
        if programmatic_focus && had_other_focus && !pointer_focus {
            return None;
        }

        #[derive(Clone, Copy)]
        enum ScrollAction {
            Line(i32),
            Page(i32),
            Top,
            Bottom,
        }
        const NONE: Modifiers = Modifiers::NONE;
        const SHIFT: Modifiers = Modifiers::SHIFT;
        const BINDINGS: &[(Modifiers, Key, ScrollAction)] = &[
            (NONE, Key::ArrowUp, ScrollAction::Line(-1)),
            (NONE, Key::ArrowDown, ScrollAction::Line(1)),
            (NONE, Key::PageUp, ScrollAction::Page(-1)),
            (NONE, Key::PageDown, ScrollAction::Page(1)),
            (NONE, Key::Space, ScrollAction::Page(1)),
            (SHIFT, Key::Space, ScrollAction::Page(-1)),
            (NONE, Key::Home, ScrollAction::Top),
            (NONE, Key::End, ScrollAction::Bottom),
        ];

        let actions = ui.input_mut(|i| crate::drain_exact_bindings(i, BINDINGS));
        if actions.is_empty() {
            return None;
        }
        let line_step = (ui.text_style_height(&egui::TextStyle::Body) * 3.0).max(36.0);
        let page_step = if self.viewport_h > 0.0 {
            (self.viewport_h - line_step)
                .max(self.viewport_h * 0.85)
                .max(line_step)
        } else {
            line_step * 10.0
        };
        let mut target = self.scroll_y;
        for action in actions {
            target = match action {
                ScrollAction::Line(delta) => target + delta as f32 * line_step,
                ScrollAction::Page(delta) => target + delta as f32 * page_step,
                ScrollAction::Top => 0.0,
                ScrollAction::Bottom => self.max_scroll_y,
            };
            target = target.clamp(0.0, self.max_scroll_y);
        }
        if (target - self.scroll_y).abs() > 0.05 {
            self.scroll_y = target;
            ui.ctx().request_repaint();
            Some(target)
        } else {
            None
        }
    }

    /// Records the scroll area's live geometry and registers `focus_id` in egui's
    /// `used_ids` so it stays focusable across frames, participates in Tab
    /// cycling, and retains its arrow-key `EventFilter`.
    pub(crate) fn finish_scroll<R>(
        &mut self,
        ui: &Ui,
        focus_id: Id,
        out: &egui::scroll_area::ScrollAreaOutput<R>,
    ) -> egui::Response {
        self.viewport_h = out.inner_rect.height().max(0.0);
        self.max_scroll_y = (out.content_size.y - out.inner_rect.height()).max(0.0);
        self.scroll_y = out.state.offset.y.clamp(0.0, self.max_scroll_y);
        let resp = ui.interact(
            out.inner_rect,
            focus_id,
            Sense::focusable_noninteractive(),
        );
        if resp.gained_focus()
            || resp.lost_focus()
            || (resp.has_focus() && ui.input(|i| i.key_pressed(Key::Tab)))
        {
            ui.ctx().request_repaint();
        }
        resp
    }

    #[cfg(test)]
    pub(crate) fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    #[cfg(test)]
    pub(crate) fn max_scroll_y(&self) -> f32 {
        self.max_scroll_y
    }
}

/// Standalone tab that renders a Markdown file with a toggleable raw view.
pub struct MarkdownViewTab {
    id: Id,
    path: PathBuf,
    title: String,
    buffer_registry: BufferRegistry,
    shared_buf: Option<SharedBuffer>,
    cached_version: BufferVersion,
    content: String,
    raw_mode: bool,
    loading: bool,
    pending_load_is_reload: bool,
    pending_reload_confirmed: bool,
    pending_reload_confirm: bool,
    error: Option<String>,
    status_message: Option<String>,
    load_handle: Option<MarkdownLoadHandle>,
    preview_scroll: MarkdownScrollState,
    raw_scroll: MarkdownScrollState,
}

impl MarkdownViewTab {
    #[cfg(test)]
    pub fn new(ctx: &egui::Context, id_seed: u64, path: PathBuf) -> Self {
        Self::new_with_registry(ctx, id_seed, path, BufferRegistry::new())
    }

    pub fn new_with_registry(
        ctx: &egui::Context,
        id_seed: u64,
        path: PathBuf,
        buffer_registry: BufferRegistry,
    ) -> Self {
        if let Some(shared) = buffer_registry.get_by_path(&path) {
            let title = format!("md: {}", crate::path_display_name(&path));
            let mut tab = Self {
                id: Id::new(("markdown_view_tab", id_seed)),
                path,
                title,
                buffer_registry,
                shared_buf: Some(shared),
                cached_version: BufferVersion::default(),
                content: String::new(),
                raw_mode: false,
                loading: false,
                pending_load_is_reload: false,
                pending_reload_confirmed: false,
                pending_reload_confirm: false,
                error: None,
                status_message: None,
                load_handle: None,
                preview_scroll: MarkdownScrollState::default(),
                raw_scroll: MarkdownScrollState::default(),
            };
            tab.sync_from_shared();
            return tab;
        }
        let handle = spawn_markdown_load(RepaintNotifier::from_ctx(ctx.clone()), path.clone());
        Self::new_with_load(id_seed, path, handle, buffer_registry)
    }

    pub fn new_with_load(
        id_seed: u64,
        path: PathBuf,
        handle: MarkdownLoadHandle,
        buffer_registry: BufferRegistry,
    ) -> Self {
        let title = format!("md: {}", crate::path_display_name(&path));
        Self {
            id: Id::new(("markdown_view_tab", id_seed)),
            path,
            title,
            buffer_registry,
            shared_buf: None,
            cached_version: BufferVersion::default(),
            content: String::new(),
            raw_mode: false,
            loading: true,
            pending_load_is_reload: false,
            pending_reload_confirmed: false,
            pending_reload_confirm: false,
            error: None,
            status_message: None,
            load_handle: Some(handle),
            preview_scroll: MarkdownScrollState::default(),
            raw_scroll: MarkdownScrollState::default(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn shared_doc_id(&self) -> Option<u64> {
        self.shared_buf.as_ref().map(SharedBuffer::doc_id)
    }

    pub fn has_modal_open(&self) -> bool {
        self.pending_reload_confirm
    }

    #[cfg(test)]
    pub fn is_raw_mode(&self) -> bool {
        self.raw_mode
    }

    #[cfg(test)]
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    #[cfg(test)]
    pub(crate) fn content_for_test(&self) -> &str {
        &self.content
    }

    pub fn request_reload(&mut self, ctx: &egui::Context) {
        let is_dirty = self.shared_buf.as_ref().is_some_and(SharedBuffer::is_dirty)
            || self
                .buffer_registry
                .get_by_path(&self.path)
                .is_some_and(|buf| buf.is_dirty());
        if is_dirty {
            self.pending_reload_confirm = true;
            ctx.request_repaint();
            return;
        }
        self.start_load(ctx, true, false);
    }

    pub fn reload(&mut self, ctx: &egui::Context) {
        self.start_load(ctx, true, true);
    }

    /// Detaches from a discarded dirty shared buffer and reloads the clean
    /// on-disk file so this preview does not retain discarded edits.
    pub fn detach_and_reload(&mut self, ctx: &egui::Context) {
        self.shared_buf = None;
        self.cached_version = BufferVersion::default();
        self.start_load(ctx, false, false);
    }

    fn start_load(&mut self, ctx: &egui::Context, is_reload: bool, confirmed_discard: bool) {
        self.loading = true;
        self.pending_load_is_reload = is_reload;
        self.pending_reload_confirmed = confirmed_discard;
        self.pending_reload_confirm = false;
        self.error = None;
        self.status_message = None;
        ctx.forget_all_images();
        self.load_handle = Some(spawn_markdown_load(
            RepaintNotifier::from_ctx(ctx.clone()),
            self.path.clone(),
        ));
        ctx.request_repaint();
    }

    pub fn show_modal(&mut self, ctx: &egui::Context, _palette: &Palette) {
        if !self.pending_reload_confirm {
            return;
        }
        let still_dirty = self.shared_buf.as_ref().is_some_and(SharedBuffer::is_dirty)
            || self
                .buffer_registry
                .get_by_path(&self.path)
                .is_some_and(|buf| buf.is_dirty());
        if !still_dirty {
            self.pending_reload_confirm = false;
            ctx.request_repaint();
            return;
        }
        let esc = ctx.input_mut(crate::escape_shortcut_pressed);
        let mut open = true;
        let mut reload = false;
        let mut cancel = false;
        Window::new("Reload from disk?")
            .id(self.id.with("confirm_reload"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label("This file has unsaved edits in an open editor tab.");
                ui.label("Reloading from disk will discard those edits.");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Reload").clicked() {
                        reload = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if reload {
            self.pending_reload_confirm = false;
            self.reload(ctx);
        } else if cancel || !open || esc {
            self.pending_reload_confirm = false;
            ctx.request_repaint();
        }
    }

    fn sync_from_shared(&mut self) {
        let Some(shared) = &self.shared_buf else {
            return;
        };
        let ver = shared.version();
        if ver == self.cached_version {
            return;
        }
        self.cached_version = ver;
        if shared.file_read_only() {
            if let Some(notice) = shared.file_notice() {
                if notice.contains("Binary file") {
                    self.content.clear();
                    self.error = Some(format!(
                        "File appears to be binary and cannot be rendered as Markdown: {}",
                        self.path.display()
                    ));
                    return;
                }
                if notice.contains("exceeds the") {
                    self.content.clear();
                    self.error = Some(format!(
                        "Markdown file exceeds {} MiB preview limit: {}",
                        MAX_MARKDOWN_FILE_BYTES / (1024 * 1024),
                        self.path.display()
                    ));
                    return;
                }
            }
        }
        let byte_len = shared.borrow().rope().len_bytes() as u64;
        if byte_len > MAX_MARKDOWN_FILE_BYTES {
            self.content.clear();
            self.error = Some(format!(
                "Markdown file exceeds {} MiB preview limit: {}",
                MAX_MARKDOWN_FILE_BYTES / (1024 * 1024),
                self.path.display()
            ));
            return;
        }
        if shared
            .borrow()
            .rope()
            .chunks()
            .any(|chunk| chunk.as_bytes().contains(&0))
        {
            self.content.clear();
            self.error = Some(format!(
                "File appears to be binary and cannot be rendered as Markdown: {}",
                self.path.display()
            ));
            return;
        }
        self.content = shared.rope().to_string();
        self.error = None;
    }

    fn poll_load(&mut self) {
        let Some(handle) = &self.load_handle else {
            return;
        };
        match handle.rx.try_recv() {
            Ok(Ok(outcome)) => {
                let key = FileKey::from_path(&self.path);
                let existing_is_dirty = self
                    .buffer_registry
                    .get(&key)
                    .is_some_and(|buf| buf.is_dirty());
                let allow_replace = self.pending_load_is_reload
                    && (self.pending_reload_confirmed || !existing_is_dirty);
                let shared = if allow_replace {
                    self.buffer_registry.register_or_replace(key, outcome)
                } else {
                    self.buffer_registry.register_or_adopt(key, outcome)
                };
                self.shared_buf = Some(shared);
                self.cached_version = BufferVersion::default();
                self.loading = false;
                self.pending_load_is_reload = false;
                self.pending_reload_confirmed = false;
                self.load_handle = None;
                self.sync_from_shared();
            }
            Ok(Err(err)) => {
                self.error = Some(err);
                self.loading = false;
                self.pending_load_is_reload = false;
                self.pending_reload_confirmed = false;
                self.load_handle = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.error = Some("Markdown loader terminated unexpectedly.".into());
                self.loading = false;
                self.pending_load_is_reload = false;
                self.pending_reload_confirmed = false;
                self.load_handle = None;
            }
        }
    }

    fn open_external(&mut self, ctx: &egui::Context, external_editor: &ExternalEditorConfig) {
        match external_editor.open_file(&self.path, 1) {
            Ok(()) => self.status_message = None,
            Err(err) => {
                self.status_message = Some(err);
                ctx.request_repaint();
            }
        }
    }

    fn handle_shortcuts(
        &mut self,
        ui: &Ui,
        external_editor: &ExternalEditorConfig,
        shortcuts_enabled: bool,
    ) {
        if !shortcuts_enabled || !ui.is_enabled() || egui::Popup::is_any_open(ui.ctx()) {
            return;
        }
        if crate::refresh_shortcut_pressed(ui) {
            self.request_reload(ui.ctx());
            return;
        }
        #[derive(Clone, Copy)]
        enum MdShortcut {
            ToggleRaw,
            OpenExternal,
        }
        const ALT: Modifiers = Modifiers::ALT;
        const BINDINGS: &[(Modifiers, Key, MdShortcut)] = &[
            (ALT, Key::M, MdShortcut::ToggleRaw),
            (ALT, Key::E, MdShortcut::OpenExternal),
        ];
        match ui.input_mut(|i| crate::consume_exact_binding(i, BINDINGS)) {
            Some(MdShortcut::ToggleRaw) => {
                self.raw_mode = !self.raw_mode;
                ui.ctx().request_repaint();
            }
            Some(MdShortcut::OpenExternal) => self.open_external(ui.ctx(), external_editor),
            None => {}
        }
    }

    pub fn show_loading_chrome(&mut self, ui: &mut Ui) {
        self.poll_load();
        self.sync_from_shared();
        ui.allocate_space(ui.available_size());
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        markdown_cache: &mut MarkdownCache,
        palette: &Palette,
        external_editor: &ExternalEditorConfig,
        shortcuts_enabled: bool,
    ) {
        self.poll_load();
        self.sync_from_shared();
        let modal_open = self.has_modal_open();
        let shortcuts_enabled = shortcuts_enabled && !modal_open;
        if modal_open {
            ui.disable();
        }
        self.handle_shortcuts(ui, external_editor, shortcuts_enabled);

        let mut reload = false;
        let mut open_external = false;
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(!self.raw_mode, "Preview")
                .on_hover_text("Show rendered Markdown (Alt+M)")
                .clicked()
            {
                self.raw_mode = false;
            }
            if ui
                .selectable_label(self.raw_mode, "Raw")
                .on_hover_text("Show raw Markdown source (Alt+M)")
                .clicked()
            {
                self.raw_mode = true;
            }
            ui.separator();
            if ui
                .button("Reload")
                .on_hover_text("Reload file from disk (Ctrl+R / F5)")
                .clicked()
            {
                reload = true;
            }
            if ui
                .button("Open External")
                .on_hover_text("Open file in external editor (Alt+E)")
                .clicked()
            {
                open_external = true;
            }
            ui.separator();
            let path_text = self.path.display().to_string();
            ui.add(egui::Label::new(RichText::new(&path_text).color(palette.muted)).truncate())
                .on_hover_text(&path_text);
        });
        if reload {
            self.request_reload(ui.ctx());
        }
        if open_external {
            self.open_external(ui.ctx(), external_editor);
        }
        if let Some(status) = &self.status_message {
            ui.colored_label(palette.status_error, status);
        }
        ui.separator();

        let body_rect = ui.available_rect_before_wrap();
        ui.painter().rect_filled(body_rect, 0.0, palette.editor_bg);
        ui.allocate_rect(body_rect, Sense::hover());

        let scroll_focus_id = self.id.with("scroll_focus");
        let clicked_body = ui.is_enabled()
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.rect_contains_pointer(body_rect)
            && ui.input(|i| i.pointer.primary_pressed());

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(body_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        child.set_clip_rect(body_rect.intersect(ui.clip_rect()));

        if self.loading {
            child.add_space(24.0);
            child.horizontal(|ui| {
                ui.add_space(20.0);
                ui.spinner();
                ui.label("Loading Markdown...");
            });
            return;
        }
        if let Some(err) = &self.error {
            child.add_space(16.0);
            child.horizontal(|ui| {
                ui.add_space(16.0);
                ui.colored_label(palette.status_error, err);
            });
            return;
        }

        if self.raw_mode {
            let target_y = self.raw_scroll.handle_keyboard_scroll(
                &child,
                scroll_focus_id,
                shortcuts_enabled,
                clicked_body,
                false,
                true,
            );
            let mut scroll = ScrollArea::both()
                .id_salt(self.id.with("raw_scroll"))
                .auto_shrink([false, false]);
            if let Some(y) = target_y {
                scroll = scroll.vertical_scroll_offset(y);
            }
            let out = scroll.show(&mut child, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    ui.add(
                        egui::Label::new(RichText::new(&self.content).monospace()).selectable(true),
                    );
                    ui.add_space(12.0);
                });
                ui.add_space(12.0);
            });
            let _ = self.raw_scroll.finish_scroll(&child, scroll_focus_id, &out);
        } else {
            let target_y = self.preview_scroll.handle_keyboard_scroll(
                &child,
                scroll_focus_id,
                shortcuts_enabled,
                clicked_body,
                false,
                true,
            );
            let base_dir = self.path.parent();
            let mut scroll = ScrollArea::vertical()
                .id_salt(self.id.with("preview_scroll"))
                .auto_shrink([false, false]);
            if let Some(y) = target_y {
                scroll = scroll.vertical_scroll_offset(y);
            }
            let out = scroll.show(&mut child, |ui| {
                let avail_w = ui.available_width();
                let pad_x = 20.0_f32.min((avail_w * 0.05).max(8.0));
                let content_w = (avail_w - pad_x * 2.0).clamp(64.0, MAX_READABLE_COLUMN_WIDTH);
                let side_pad = ((avail_w - content_w) * 0.5).max(pad_x);
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.add_space(side_pad);
                    ui.allocate_ui_with_layout(
                        egui::vec2(content_w, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            show_markdown(
                                ui,
                                markdown_cache,
                                &self.content,
                                base_dir,
                                Some(content_w),
                            );
                        },
                    );
                });
                ui.add_space(20.0);
            });
            let _ = self
                .preview_scroll
                .finish_scroll(&child, scroll_focus_id, &out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn recognizes_markdown_extensions_and_syntax_names() {
        assert!(is_markdown_path(Path::new("README.md")));
        assert!(is_markdown_path(Path::new("/docs/Guide.MARKDOWN")));
        assert!(is_markdown_path(Path::new("notes.mdown")));
        assert!(is_markdown_path(Path::new("page.mdx")));
        assert!(!is_markdown_path(Path::new("src/main.rs")));
        assert!(!is_markdown_path(Path::new("README")));

        assert!(is_markdown_syntax_name("Markdown"));
        assert!(is_markdown_syntax_name("Markdown (Standard)"));
        assert!(!is_markdown_syntax_name("Rust"));
    }

    #[test]
    fn base_dir_uri_prefix_formats_directory_and_fallback() {
        assert_eq!(base_dir_uri_prefix(None), "file://");
        assert_eq!(base_dir_uri_prefix(Some(Path::new(""))), "file://");
        assert_eq!(
            base_dir_uri_prefix(Some(Path::new("/home/alice/docs"))),
            "file:///home/alice/docs/"
        );
        assert_eq!(
            base_dir_uri_prefix(Some(Path::new("/home/alice/docs/"))),
            "file:///home/alice/docs/"
        );
    }

    #[test]
    fn standalone_markdown_tab_loads_renders_toggles_raw_and_reports_errors() {
        let dir = tempdir().unwrap();
        let md_path = dir.path().join("README.md");
        std::fs::write(
            &md_path,
            "# Hello Contra\n\nSome **bold** text and:\n\n```rust\nfn main() {}\n```\n",
        )
        .unwrap();

        let ctx = egui::Context::default();
        let mut tab = MarkdownViewTab::new(&ctx, 1, md_path.clone());
        let mut cache = MarkdownCache::default();
        let palette = Palette::dark();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };

        for _ in 0..200 {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, &mut cache, &palette, &ext, true);
                });
            });
            if !tab.is_loading() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!tab.is_loading());
        assert!(tab.error.is_none());
        assert_eq!(tab.title(), "md: README.md");
        assert!(!tab.is_raw_mode());

        // Alt+M toggles raw mode on and off.
        let alt_m = egui::Event::Key {
            key: Key::M,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::ALT,
        };
        let _ = ctx.run(
            egui::RawInput {
                events: vec![alt_m.clone()],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, &mut cache, &palette, &ext, true);
                });
            },
        );
        assert!(tab.is_raw_mode());

        let _ = ctx.run(
            egui::RawInput {
                events: vec![alt_m],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, &mut cache, &palette, &ext, true);
                });
            },
        );
        assert!(!tab.is_raw_mode());

        // Reload picks up updated file content from disk.
        std::fs::write(&md_path, "# Updated Title\n\nReloaded body.\n").unwrap();
        tab.reload(&ctx);
        for _ in 0..200 {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, &mut cache, &palette, &ext, true);
                });
            });
            if !tab.is_loading() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!tab.is_loading());
        assert!(tab.error.is_none());
        assert!(tab.content.contains("Updated Title"));

        // Missing file reports a clear error.
        let missing_err = read_markdown_file(&dir.path().join("missing.md")).unwrap_err();
        assert!(missing_err.contains("Failed to read"));

        // Binary file with NUL bytes is rejected.
        let bin_path = dir.path().join("binary.md");
        std::fs::write(&bin_path, b"hello\0world").unwrap();
        let bin_err = read_markdown_file(&bin_path).unwrap_err();
        assert!(bin_err.contains("binary"));
    }

    #[test]
    fn standalone_markdown_tab_scrolls_with_keyboard_keys_in_preview_and_raw_modes() {
        let dir = tempdir().unwrap();
        let md_path = dir.path().join("LONG.md");
        let mut body = String::from("# Long Document\n\n");
        for i in 1..=120 {
            body.push_str(&format!("- Paragraph item {i} with enough text to scroll.\n"));
        }
        std::fs::write(&md_path, &body).unwrap();

        let ctx = egui::Context::default();
        let mut tab = MarkdownViewTab::new(&ctx, 2, md_path);
        let mut cache = MarkdownCache::default();
        let palette = Palette::dark();
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 360.0));
        let key_evt = |key: Key, modifiers: Modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let mut run = |tab: &mut MarkdownViewTab, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        tab.show(ui, &mut cache, &palette, &ext, true);
                    });
                },
            );
        };

        for _ in 0..200 {
            run(&mut tab, Vec::new());
            if !tab.is_loading() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        // Settle layout and initial scroll_focus lock across consecutive frames.
        run(&mut tab, Vec::new());
        run(&mut tab, Vec::new());
        let focus_id = tab.id.with("scroll_focus");
        assert_eq!(ctx.memory(|m| m.focused()), Some(focus_id));
        let max_y = tab.preview_scroll.max_scroll_y();
        assert!(max_y > 400.0, "expected scrollable document, max_y={max_y}");
        assert_eq!(tab.preview_scroll.scroll_y(), 0.0);

        // ArrowDown and ArrowUp scroll in line steps and keep focus on `focus_id`.
        run(&mut tab, vec![key_evt(Key::ArrowDown, Modifiers::NONE)]);
        assert_eq!(ctx.memory(|m| m.focused()), Some(focus_id));
        let after_down = tab.preview_scroll.scroll_y();
        assert!(after_down > 0.0 && after_down < 200.0);
        run(&mut tab, vec![key_evt(Key::ArrowUp, Modifiers::NONE)]);
        assert_eq!(ctx.memory(|m| m.focused()), Some(focus_id));
        assert_eq!(tab.preview_scroll.scroll_y(), 0.0);

        // Tab moves focus off the scroll view onto toolbar controls and cycles back.
        let mut left_scroll_focus = false;
        let mut returned_to_scroll_focus = false;
        for _ in 0..12 {
            run(&mut tab, vec![key_evt(Key::Tab, Modifiers::NONE)]);
            run(&mut tab, Vec::new());
            let cur = ctx.memory(|m| m.focused());
            if cur != Some(focus_id) && cur.is_some() {
                left_scroll_focus = true;
            } else if left_scroll_focus && cur == Some(focus_id) {
                returned_to_scroll_focus = true;
                break;
            }
        }
        assert!(left_scroll_focus, "Tab should move focus off scroll view to toolbar");
        assert!(
            returned_to_scroll_focus,
            "Tab cycling should return focus to Markdown scroll view"
        );
        // Settle focus-lock filter after returning to `focus_id`.
        run(&mut tab, Vec::new());

        // Space and PageDown page forward; Shift+Space and PageUp page backward.
        run(
            &mut tab,
            vec![
                key_evt(Key::Space, Modifiers::NONE),
                egui::Event::Text(" ".into()),
            ],
        );
        let after_space = tab.preview_scroll.scroll_y();
        assert!(after_space > after_down);

        run(&mut tab, vec![key_evt(Key::PageDown, Modifiers::NONE)]);
        let after_pgdn = tab.preview_scroll.scroll_y();
        assert!(after_pgdn > after_space);

        run(&mut tab, vec![key_evt(Key::PageUp, Modifiers::NONE)]);
        assert!((tab.preview_scroll.scroll_y() - after_space).abs() < 1.0);

        run(
            &mut tab,
            vec![
                key_evt(Key::Space, Modifiers::SHIFT),
                egui::Event::Text(" ".into()),
            ],
        );
        assert!(tab.preview_scroll.scroll_y() < 1.0);

        // End jumps to bottom and Home jumps back to top.
        run(&mut tab, vec![key_evt(Key::End, Modifiers::NONE)]);
        assert!((tab.preview_scroll.scroll_y() - max_y).abs() < 1.0);

        run(&mut tab, vec![key_evt(Key::Home, Modifiers::NONE)]);
        assert_eq!(tab.preview_scroll.scroll_y(), 0.0);

        // When another widget holds keyboard focus, Space must not scroll the view.
        ctx.memory_mut(|m| m.request_focus(Id::new("unrelated_focused_button")));
        run(&mut tab, vec![key_evt(Key::Space, Modifiers::NONE)]);
        assert_eq!(tab.preview_scroll.scroll_y(), 0.0);

        // Clicking inside the body restores focus and keyboard scrolling in Raw mode too.
        let body_click = egui::pos2(400.0, 200.0);
        run(
            &mut tab,
            vec![
                egui::Event::PointerMoved(body_click),
                egui::Event::PointerButton {
                    pos: body_click,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: body_click,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        run(&mut tab, vec![key_evt(Key::M, Modifiers::ALT)]);
        assert!(tab.is_raw_mode());
        run(&mut tab, Vec::new());
        assert!(tab.raw_scroll.max_scroll_y() > 400.0);
        run(&mut tab, vec![key_evt(Key::End, Modifiers::NONE)]);
        assert!(tab.raw_scroll.scroll_y() > 400.0);
        run(&mut tab, vec![key_evt(Key::Home, Modifiers::NONE)]);
        assert_eq!(tab.raw_scroll.scroll_y(), 0.0);
    }

    #[test]
    fn rendered_markdown_uses_1_2x_line_height_for_wrapped_paragraphs() {
        let paragraph = "Word ".repeat(80);
        let measure = |install_fonts: bool| -> f32 {
            let ctx = egui::Context::default();
            if install_fonts {
                crate::fonts::FontState::default().install(&ctx);
            }
            let mut cache = MarkdownCache::default();
            let mut rendered_h = 0.0;
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 800.0));
            for _ in 0..2 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let start_y = ui.cursor().top();
                            show_markdown(ui, &mut cache, &paragraph, None, Some(280.0));
                            rendered_h = ui.cursor().top() - start_y;
                        });
                    },
                );
            }
            rendered_h
        };

        let base_h = measure(false);
        let scaled_h = measure(true);
        let ratio = scaled_h / base_h;
        assert!(
            ratio > 1.12 && ratio < 1.30,
            "expected ~1.2x vertical height for wrapped Markdown paragraph, got base={base_h}, scaled={scaled_h} (ratio={ratio})"
        );
    }
}
