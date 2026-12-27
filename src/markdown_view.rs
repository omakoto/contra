//! Markdown preview rendering helpers and the standalone Markdown viewer tab.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui::{
    self, Align, Id, Key, Layout, Modifiers, RichText, ScrollArea, Sense, Ui,
};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

use crate::external_editor::ExternalEditorConfig;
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
    ui.scope(|ui| {
        ui.style_mut().url_in_tooltip = true;
        let mut viewer = CommonMarkViewer::new()
            .default_implicit_uri_scheme(base_dir_uri_prefix(base_dir));
        if let Some(width) = max_width {
            viewer = viewer.max_image_width(Some(width.max(64.0) as usize));
        }
        viewer.show(ui, cache.get_or_init(), text);
    });
}

pub struct MarkdownLoadHandle {
    rx: Receiver<Result<String, String>>,
}

/// Loads a Markdown file on a background thread and wakes the UI via `notifier`.
pub fn spawn_markdown_load(notifier: RepaintNotifier, path: PathBuf) -> MarkdownLoadHandle {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = read_markdown_file(&path);
        let _ = tx.send(result);
        notifier.request_repaint();
    });
    MarkdownLoadHandle { rx }
}

fn read_markdown_file(path: &Path) -> Result<String, String> {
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
    let file = File::open(path)
        .map_err(|err| format!("Failed to open {}: {err}", path.display()))?;
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_MARKDOWN_FILE_BYTES) as usize);
    file.take(MAX_MARKDOWN_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
    if bytes.len() as u64 > MAX_MARKDOWN_FILE_BYTES {
        return Err(format!(
            "Markdown file exceeds {} MiB preview limit: {}",
            MAX_MARKDOWN_FILE_BYTES / (1024 * 1024),
            path.display()
        ));
    }
    if bytes.contains(&0) {
        return Err(format!(
            "File appears to be binary and cannot be rendered as Markdown: {}",
            path.display()
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Standalone tab that renders a Markdown file with a toggleable raw view.
pub struct MarkdownViewTab {
    id: Id,
    path: PathBuf,
    title: String,
    content: String,
    raw_mode: bool,
    loading: bool,
    error: Option<String>,
    status_message: Option<String>,
    load_handle: Option<MarkdownLoadHandle>,
}

impl MarkdownViewTab {
    pub fn new(ctx: &egui::Context, id_seed: u64, path: PathBuf) -> Self {
        let handle = spawn_markdown_load(RepaintNotifier::from_ctx(ctx.clone()), path.clone());
        Self::new_with_load(id_seed, path, handle)
    }

    pub fn new_with_load(id_seed: u64, path: PathBuf, handle: MarkdownLoadHandle) -> Self {
        let title = format!("md: {}", crate::path_display_name(&path));
        Self {
            id: Id::new(("markdown_view_tab", id_seed)),
            path,
            title,
            content: String::new(),
            raw_mode: false,
            loading: true,
            error: None,
            status_message: None,
            load_handle: Some(handle),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    #[cfg(test)]
    pub fn is_raw_mode(&self) -> bool {
        self.raw_mode
    }

    #[cfg(test)]
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn reload(&mut self, ctx: &egui::Context) {
        self.loading = true;
        self.error = None;
        self.status_message = None;
        ctx.forget_all_images();
        self.load_handle = Some(spawn_markdown_load(
            RepaintNotifier::from_ctx(ctx.clone()),
            self.path.clone(),
        ));
        ctx.request_repaint();
    }

    fn poll_load(&mut self) {
        let Some(handle) = &self.load_handle else {
            return;
        };
        match handle.rx.try_recv() {
            Ok(Ok(text)) => {
                self.content = text;
                self.error = None;
                self.loading = false;
                self.load_handle = None;
            }
            Ok(Err(err)) => {
                self.error = Some(err);
                self.loading = false;
                self.load_handle = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.error = Some("Markdown loader terminated unexpectedly.".into());
                self.loading = false;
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
            self.reload(ui.ctx());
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
            self.reload(ui.ctx());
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
            ScrollArea::both()
                .id_salt(self.id.with("raw_scroll"))
                .auto_shrink([false, false])
                .show(&mut child, |ui| {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        ui.add(
                            egui::Label::new(RichText::new(&self.content).monospace())
                                .selectable(true),
                        );
                        ui.add_space(12.0);
                    });
                    ui.add_space(12.0);
                });
        } else {
            let base_dir = self.path.parent();
            ScrollArea::vertical()
                .id_salt(self.id.with("preview_scroll"))
                .auto_shrink([false, false])
                .show(&mut child, |ui| {
                    let avail_w = ui.available_width();
                    let pad_x = 20.0_f32.min((avail_w * 0.05).max(8.0));
                    let content_w = (avail_w - pad_x * 2.0)
                        .clamp(64.0, MAX_READABLE_COLUMN_WIDTH);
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
}
