use std::path::PathBuf;
use std::sync::mpsc::Receiver;

use eframe::egui::{
    self, Align, Button, CentralPanel, Key, Layout, Modifiers, RichText, TopBottomPanel, Window,
};

use crate::diff_view::{DiffAppearance, FileDiffTab, PaneSource, PaneSpec, PrefetchedFileLoad};
use crate::dir_view::{DirDiffTab, DirOpenAction};
use crate::editor_pane::EditorViewOptions;
use crate::filters::{
    active_file_filter_patterns, active_text_filter_patterns, FileFilterRule, TextFilterRule,
};
use crate::fonts::{apply_ui_font_size, FontCatalogState, FontSlot, FontState, StartupFontEvent};
use crate::git_log_view::{AmendEditorConfig, GitLogOpenDiff, GitLogTab};
use crate::git_vcs::{spawn_deferred_git_diff_scan, GitDiffRequest};
use crate::repo_view::{RepoTopOpenAction, RepoTopTab};
use crate::self_update::{TabBarUpdateBadge, UpdateManager};
use crate::settings::{
    sanitize_ui_zoom, DirDiffSettings, FileDiffSettings, GitVcsSettings, LoadedSettings, Settings,
    DEFAULT_UI_ZOOM, MAX_UI_ZOOM, MIN_UI_ZOOM, MIN_WINDOW_SIZE,
};
use crate::settings_view::{SettingsDialog, SettingsDialogStatus};
use crate::syntax::FiletypeMappingRule;
use crate::theme::{DiffColorStrength, Palette, ThemeId};
use crate::vcs_view::{GitOpenAction, GitVcsTab};

mod launch;
mod launcher;
mod titlebar;

#[cfg(test)]
mod tests;

pub use launch::{LaunchTarget, StartupPrefetch};
use launch::{
    build_file_pane_specs, build_git_file_pane_specs, git_entry_specs, window_title_for_dir,
    window_title_for_files, PrefetchedTargetWork,
};
use launcher::{show_launcher, LauncherState};
use titlebar::{
    alt_drag_resize_direction, paint_titlebar_control_button, resize_cursor_icon,
    window_resize_direction, TitlebarControl, TITLEBAR_BUTTON_WIDTH, TITLEBAR_MIN_HEIGHT,
    TITLEBAR_RESIZE_INSET, WINDOW_RESIZE_EDGE_MARGIN,
};

struct TabEntry {
    id: u64,
    kind: Tab,
    window_title: String,
    /// When `true`, `window_title` is pinned to a Git repository root and is not
    /// recomputed from individual pane paths after Save As.
    fixed_window_title: bool,
}

enum DeferredFileSource {
    Dir(DirOpenAction),
    Git(GitOpenAction),
}

struct DeferredFileDiff {
    title: String,
    source: DeferredFileSource,
}

struct DeferredGitLog {
    title: String,
    repo_root: PathBuf,
}

enum Tab {
    Launcher(LauncherState),
    FileDiff(Box<FileDiffTab>),
    DeferredFileDiff(DeferredFileDiff),
    DirDiff(Box<DirDiffTab>),
    GitVcs(Box<GitVcsTab>),
    GitLog(Box<GitLogTab>),
    DeferredGitLog(DeferredGitLog),
    RepoTop(Box<RepoTopTab>),
}

impl Tab {
    fn title(&self) -> String {
        match self {
            Self::Launcher(_) => "New Comparison".into(),
            Self::FileDiff(tab) => tab.title(),
            Self::DeferredFileDiff(tab) => tab.title.clone(),
            Self::DirDiff(tab) => tab.title().to_owned(),
            Self::GitVcs(tab) => tab.title().to_owned(),
            Self::GitLog(tab) => tab.title().to_owned(),
            Self::DeferredGitLog(tab) => tab.title.clone(),
            Self::RepoTop(tab) => tab.title().to_owned(),
        }
    }

    fn has_unsaved(&self) -> bool {
        self.has_unsaved_file_edits() || self.has_unsaved_amend_draft()
    }

    fn has_unsaved_file_edits(&self) -> bool {
        matches!(self, Self::FileDiff(tab) if tab.has_unsaved_changes())
    }

    fn has_unsaved_amend_draft(&self) -> bool {
        matches!(self, Self::GitLog(tab) if tab.has_unsaved_changes())
    }

    fn has_active_ime_preedit(&self) -> bool {
        match self {
            Self::FileDiff(tab) => tab.has_active_ime_preedit(),
            Self::GitLog(tab) => tab.has_active_ime_preedit(),
            _ => false,
        }
    }

    fn has_active_mutation(&self) -> bool {
        match self {
            Self::DirDiff(tab) => tab.is_mutating(),
            Self::GitLog(tab) => tab.is_mutating(),
            Self::GitVcs(tab) => tab.is_mutating(),
            _ => false,
        }
    }

    fn notify_close_blocked_by_mutation(&mut self) {
        match self {
            Self::DirDiff(tab) => tab.notify_close_blocked_by_mutation(),
            Self::GitLog(tab) => tab.notify_close_blocked_by_mutation(),
            Self::GitVcs(tab) => tab.notify_close_blocked_by_mutation(),
            _ => {}
        }
    }
}

#[derive(PartialEq, Eq)]
struct PrefsSnapshot {
    theme: ThemeId,
    diff_color_strength: DiffColorStrength,
    font_family: Option<String>,
    font_size_bits: u32,
    tree_font_family: Option<String>,
    tree_font_size_bits: u32,
    ui_font_family: Option<String>,
    ui_font_size_bits: u32,
    wrap_lines: bool,
    wrap_to_window: bool,
    wrap_width: usize,
    show_line_numbers: bool,
    tab_width: usize,
    insert_spaces_for_tabs: bool,
    highlight_current_line: bool,
    syntax_highlight: bool,
    show_whitespace: bool,
    use_default_system_editor: bool,
    external_editor_command: String,
    file_filters: Vec<FileFilterRule>,
    trim_blank_lines: bool,
    text_filters: Vec<TextFilterRule>,
    filetype_mappings: Vec<FiletypeMappingRule>,
    check_for_updates: bool,
    file_diff: FileDiffSettings,
    dir_diff: DirDiffSettings,
    git_vcs: GitVcsSettings,
    ui_zoom_bits: u32,
    git_log_preview_height_bits: u32,
    diff_pane_splits_bits: [u32; 3],
}

pub(super) const BASE_WINDOW_TITLE: &str = "contra";
const USER_ZOOM_STEP: f32 = 0.1;

pub struct ContraApp {
    next_id: u64,
    tabs: Vec<TabEntry>,
    active: usize,
    last_tab_bar_active_id: Option<u64>,
    settings: Settings,
    saved_settings: Settings,
    applied_file_filter_patterns: Vec<String>,
    applied_text_filter_patterns: Vec<String>,
    applied_trim_blank_lines: bool,
    applied_filetype_mappings: Vec<FiletypeMappingRule>,
    settings_read_only: bool,
    settings_dialog: SettingsDialog,
    update_manager: UpdateManager,
    font_catalog: FontCatalogState,
    font_state: FontState,
    startup_fonts_rx: Option<Receiver<StartupFontEvent>>,
    awaiting_startup_fonts: bool,
    pending_font_apply: bool,
    font_generation: u64,
    base_scale: f32,
    last_zoom_factor: f32,
    prefs_dirty: bool,
    window_size_dirty: bool,
    pending_close_id: Option<u64>,
    pending_quit: bool,
    allow_close: bool,
    is_fullscreen: bool,
    is_maximized: bool,
    custom_titlebar: bool,
    alt_drag: AltDragState,
    pending_ctrl_tab_delta: isize,
    last_window_title: String,
    has_presented_first_frame: bool,
}

impl ContraApp {
    #[cfg(test)]
    pub fn new(
        ctx: &egui::Context,
        initial: LaunchTarget,
        loaded: LoadedSettings,
        base_scale: f32,
    ) -> Self {
        Self::new_with_prefetch(ctx, initial, loaded, base_scale, StartupPrefetch::empty())
    }

    pub fn new_with_prefetch(
        ctx: &egui::Context,
        initial: LaunchTarget,
        loaded: LoadedSettings,
        base_scale: f32,
        prefetch: StartupPrefetch,
    ) -> Self {
        prefetch.notifier.attach(ctx.clone());
        let base_scale = if base_scale.is_finite() && base_scale > 0.0 {
            base_scale.clamp(MIN_UI_ZOOM, MAX_UI_ZOOM)
        } else {
            1.0
        };
        let initial_zoom = effective_zoom(base_scale, sanitize_ui_zoom(loaded.settings.ui_zoom));
        // Apply the initial DPI baseline and persisted UI zoom directly on Options before Frame 0
        // so egui-winit computes the initial screen_rect at the right scale without
        // Context::begin_pass rescaling its default placeholder screen_rect.
        // Keyboard zoom is handled explicitly below so Ctrl+0 resets to `base_scale`.
        ctx.options_mut(|o| {
            o.zoom_with_keyboard = false;
            o.zoom_factor = initial_zoom;
        });
        loaded.settings.theme.apply_to_ctx(ctx);
        apply_ui_font_size(ctx, loaded.settings.ui_font_size);
        let settings_dialog = SettingsDialog::default();
        let font_state = FontState::default();
        font_state.install(ctx);
        let saved_settings = loaded.settings.clone();
        let applied_file_filter_patterns: Vec<String> =
            active_file_filter_patterns(&loaded.settings.file_filters)
                .into_iter()
                .map(str::to_owned)
                .collect();
        let applied_text_filter_patterns: Vec<String> =
            active_text_filter_patterns(&loaded.settings.text_filters)
                .into_iter()
                .map(str::to_owned)
                .collect();
        let applied_trim_blank_lines = loaded.settings.trim_blank_lines;
        let applied_filetype_mappings = loaded.settings.filetype_mappings.clone();
        let has_custom_startup_fonts = FontSlot::ALL
            .into_iter()
            .any(|slot| loaded.settings.font_family(slot).is_some());
        let awaiting_startup_fonts = has_custom_startup_fonts && prefetch.fonts.is_some();
        let mut app = Self {
            next_id: 1,
            tabs: Vec::new(),
            active: 0,
            last_tab_bar_active_id: None,
            settings: loaded.settings,
            saved_settings,
            applied_file_filter_patterns,
            applied_text_filter_patterns,
            applied_trim_blank_lines,
            applied_filetype_mappings,
            settings_read_only: loaded.load_failed,
            settings_dialog,
            update_manager: UpdateManager::from_startup(prefetch.update_check),
            font_catalog: FontCatalogState::default(),
            font_state,
            startup_fonts_rx: prefetch.fonts,
            awaiting_startup_fonts,
            pending_font_apply: false,
            font_generation: 0,
            base_scale,
            last_zoom_factor: initial_zoom,
            prefs_dirty: false,
            window_size_dirty: false,
            pending_close_id: None,
            pending_quit: false,
            allow_close: false,
            is_fullscreen: false,
            is_maximized: false,
            custom_titlebar: false,
            alt_drag: AltDragState::default(),
            pending_ctrl_tab_delta: 0,
            last_window_title: String::new(),
            has_presented_first_frame: false,
        };
        app.poll_startup_fonts(ctx, true);
        app.open_target_with_prefetch(ctx, initial, prefetch.work);
        app.last_window_title = app.active_window_title().to_owned();
        app
    }

    pub fn with_custom_titlebar(mut self, enabled: bool) -> Self {
        self.custom_titlebar = enabled;
        self
    }

    pub fn with_alt_drag(mut self, enabled: bool) -> Self {
        self.alt_drag.enabled = enabled;
        self
    }

    fn prefs_snapshot(&self) -> PrefsSnapshot {
        PrefsSnapshot {
            theme: self.settings.theme,
            diff_color_strength: self.settings.diff_color_strength,
            font_family: self.settings.font_family.clone(),
            font_size_bits: self.settings.font_size.to_bits(),
            tree_font_family: self.settings.tree_font_family.clone(),
            tree_font_size_bits: self.settings.tree_font_size.to_bits(),
            ui_font_family: self.settings.ui_font_family.clone(),
            ui_font_size_bits: self.settings.ui_font_size.to_bits(),
            wrap_lines: self.settings.wrap_lines,
            wrap_to_window: self.settings.wrap_to_window,
            wrap_width: self.settings.wrap_width,
            show_line_numbers: self.settings.show_line_numbers,
            tab_width: self.settings.tab_width,
            insert_spaces_for_tabs: self.settings.insert_spaces_for_tabs,
            highlight_current_line: self.settings.highlight_current_line,
            syntax_highlight: self.settings.syntax_highlight,
            show_whitespace: self.settings.show_whitespace,
            use_default_system_editor: self.settings.use_default_system_editor,
            external_editor_command: self.settings.external_editor_command.clone(),
            file_filters: self.settings.file_filters.clone(),
            trim_blank_lines: self.settings.trim_blank_lines,
            text_filters: self.settings.text_filters.clone(),
            filetype_mappings: self.settings.filetype_mappings.clone(),
            check_for_updates: self.settings.check_for_updates,
            file_diff: self.settings.file_diff,
            dir_diff: self.settings.dir_diff,
            git_vcs: self.settings.git_vcs,
            ui_zoom_bits: self.settings.ui_zoom.to_bits(),
            git_log_preview_height_bits: self.settings.git_log_preview_height.to_bits(),
            diff_pane_splits_bits: self.settings.diff_pane_splits.to_bits(),
        }
    }

    fn new_file_diff_tab(
        &self,
        ctx: &egui::Context,
        id: u64,
        title: String,
        specs: Vec<PaneSpec>,
    ) -> FileDiffTab {
        self.new_file_diff_tab_with_prefetched(ctx, id, title, specs, None)
    }

    fn new_file_diff_tab_with_prefetched(
        &self,
        ctx: &egui::Context,
        id: u64,
        title: String,
        specs: Vec<PaneSpec>,
        prefetched_load: Option<PrefetchedFileLoad>,
    ) -> FileDiffTab {
        FileDiffTab::new_with_prefetched(
            ctx,
            id,
            title,
            specs,
            prefetched_load,
            crate::diff_view::FileDiffConfig {
                prefs: &self.settings.file_diff,
                trim_blank_lines: self.settings.trim_blank_lines,
                text_filters: self.settings.text_filters.clone(),
                filetype_mappings: &self.settings.filetype_mappings,
                theme_id: self.settings.theme,
            },
        )
    }

    fn is_waiting_for_startup_fonts(&self) -> bool {
        self.awaiting_startup_fonts || self.pending_font_apply
    }

    fn poll_startup_fonts(&mut self, ctx: &egui::Context, before_begin_pass: bool) {
        let was_awaiting = self.awaiting_startup_fonts;
        let mut changed = false;
        let mut slots_changed = false;
        let mut had_error = false;
        let mut close_rx = false;
        if let Some(rx) = &self.startup_fonts_rx {
            loop {
                match rx.try_recv() {
                    Ok(StartupFontEvent::Slots(slots)) => {
                        self.awaiting_startup_fonts = false;
                        for (slot, entry) in FontSlot::ALL.into_iter().zip(slots) {
                            let Some((requested_family, result)) = entry else {
                                continue;
                            };
                            // Skip applying a startup face if the user already changed this slot.
                            if self.settings.font_family(slot).as_deref()
                                != Some(requested_family.as_str())
                            {
                                continue;
                            }
                            match result {
                                Ok(face) => {
                                    self.font_state.set_slot_face(slot, Some(face));
                                    self.settings_dialog.set_font_error(slot, None);
                                    changed = true;
                                    slots_changed = true;
                                }
                                Err(err) => {
                                    eprintln!("contra: warning: {err}");
                                    self.settings_dialog.set_font_error(slot, Some(err));
                                    had_error = true;
                                }
                            }
                        }
                    }
                    Ok(StartupFontEvent::Fallback(fallback)) => {
                        self.awaiting_startup_fonts = false;
                        if let Some(face) = fallback {
                            self.font_state.set_fallback(Some(face));
                            changed = true;
                        }
                        close_rx = true;
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.awaiting_startup_fonts = false;
                        close_rx = true;
                        break;
                    }
                }
            }
        }
        if close_rx {
            self.startup_fonts_rx = None;
        }
        if changed {
            self.font_state.install(ctx);
            self.font_generation = self.font_generation.wrapping_add(1);
            if slots_changed && !before_begin_pass {
                // `ctx.set_fonts` takes effect on the next `begin_pass`, so hold text
                // rendering until the following pass uses the newly installed font atlas.
                self.pending_font_apply = true;
            }
        }
        if changed || had_error || (was_awaiting && !self.awaiting_startup_fonts) {
            ctx.request_repaint();
        }
    }

    fn sync_font_slot(&mut self, ctx: &egui::Context, slot: FontSlot, previous: &Option<String>) {
        let current = self.settings.font_family(slot).clone();
        if current == *previous {
            return;
        }
        match self.font_state.set_slot(
            ctx,
            slot,
            current.as_deref(),
            self.font_catalog.fonts_for(slot),
        ) {
            Ok(()) => {
                // Re-installing font definitions rebuilds egui's font atlas for every family.
                self.font_generation = self.font_generation.wrapping_add(1);
                if slot == FontSlot::Editor {
                    if let Some(prev_err) = self.settings_dialog.font_error(slot).map(str::to_owned)
                    {
                        for entry in &mut self.tabs {
                            if let Tab::FileDiff(file_tab) = &mut entry.kind {
                                file_tab.clear_status_message_if(&prev_err);
                            }
                        }
                    }
                }
                self.settings_dialog.set_font_error(slot, None);
            }
            Err(err) => {
                *self.settings.font_family_mut(slot) = previous.clone();
                if slot == FontSlot::Editor {
                    if let Some(entry) = self.tabs.get_mut(self.active) {
                        if let Tab::FileDiff(file_tab) = &mut entry.kind {
                            file_tab.set_status_message(err.clone());
                        }
                    }
                }
                self.settings_dialog.set_font_error(slot, Some(err));
                ctx.request_repaint();
            }
        }
    }

    fn persist_settings(&mut self) {
        self.prefs_dirty = false;
        if self.settings_read_only {
            return;
        }
        match self.settings.save_merged(&self.saved_settings) {
            Ok(()) => {
                self.saved_settings = self.settings.clone();
                self.window_size_dirty = false;
            }
            Err(err) => eprintln!("contra: warning: {err}"),
        }
    }

    fn capture_window_size(&mut self, ctx: &egui::Context) {
        let zoom = ctx.zoom_factor();
        // `egui-winit` computes `vp.inner_rect` before `Context::begin_pass` applies a queued
        // `set_zoom_factor`, so on the transition frame `vp.inner_rect` still reflects the
        // previous zoom while `ctx.zoom_factor()` is already the new one. Skip capturing on
        // that frame to avoid recording a mis-scaled window size.
        if zoom.to_bits() != self.last_zoom_factor.to_bits() {
            self.last_zoom_factor = zoom;
            return;
        }
        let size = ctx.input(|i| {
            let vp = i.viewport();
            // Preserve the normal unmaximized size and avoid Wayland's missing inner_rect
            // (where inner_position is unsupported) while factoring out UI zoom.
            if vp.minimized == Some(true)
                || vp.maximized == Some(true)
                || vp.fullscreen == Some(true)
            {
                return None;
            }
            let rect = vp.inner_rect.unwrap_or_else(|| i.screen_rect());
            Some(rect.size() * zoom)
        });
        if let Some(sz) = size {
            if sz.x.is_finite()
                && sz.y.is_finite()
                && sz.x >= MIN_WINDOW_SIZE[0]
                && sz.y >= MIN_WINDOW_SIZE[1]
                && ((sz.x - self.settings.window_size[0]).abs() >= 1.0
                    || (sz.y - self.settings.window_size[1]).abs() >= 1.0)
            {
                self.settings.window_size = [sz.x, sz.y];
                self.window_size_dirty = true;
            }
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn push_tab(&mut self, id: u64, kind: Tab, window_title: String, fixed_window_title: bool) {
        self.push_tab_with_activation(id, kind, window_title, fixed_window_title, true);
    }

    fn push_tab_with_activation(
        &mut self,
        id: u64,
        kind: Tab,
        window_title: String,
        fixed_window_title: bool,
        activate: bool,
    ) {
        self.tabs.push(TabEntry {
            id,
            kind,
            window_title,
            fixed_window_title,
        });
        if activate {
            self.active = self.tabs.len() - 1;
        }
    }

    /// Converts a deferred background tab (`FileDiff` or `GitLog`) into its live
    /// tab the first time it becomes active, deferring all file/Git I/O and worker
    /// thread creation until activation.
    fn materialize_active_tab(&mut self, ctx: &egui::Context) {
        let is_deferred = matches!(
            self.tabs.get(self.active).map(|e| &e.kind),
            Some(Tab::DeferredFileDiff(_) | Tab::DeferredGitLog(_))
        );
        if !is_deferred {
            return;
        }
        let id = self.tabs[self.active].id;
        let prev = std::mem::replace(
            &mut self.tabs[self.active].kind,
            Tab::Launcher(LauncherState::default()),
        );
        self.tabs[self.active].kind = match prev {
            Tab::DeferredFileDiff(deferred) => {
                let specs = match deferred.source {
                    DeferredFileSource::Dir(action) => dir_action_pane_specs(&action),
                    DeferredFileSource::Git(action) => {
                        git_entry_specs(&action.left, &action.right, &action.entry)
                    }
                };
                let tab = self.new_file_diff_tab(ctx, id, deferred.title, specs);
                Tab::FileDiff(Box::new(tab))
            }
            Tab::DeferredGitLog(deferred) => {
                let tab = GitLogTab::new(ctx, id, deferred.repo_root, None)
                    .with_custom_title(deferred.title);
                Tab::GitLog(Box::new(tab))
            }
            _ => unreachable!(),
        };
        ctx.request_repaint();
    }

    fn activate_current_tab(&mut self, ctx: &egui::Context) {
        self.materialize_active_tab(ctx);
        self.focus_active_file_tab();
    }

    fn push_launcher_tab(&mut self) {
        let id = self.alloc_id();
        self.push_tab(
            id,
            Tab::Launcher(LauncherState::default()),
            BASE_WINDOW_TITLE.into(),
            true,
        );
    }

    fn active_window_title(&self) -> &str {
        self.tabs
            .get(self.active)
            .map_or(BASE_WINDOW_TITLE, |entry| entry.window_title.as_str())
    }

    fn sync_window_title(&mut self, ctx: &egui::Context) {
        let title = self.active_window_title();
        if title != self.last_window_title {
            let owned = title.to_owned();
            self.last_window_title = owned.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(owned));
            ctx.request_repaint();
        }
    }

    fn has_modal_open(&self) -> bool {
        let tab_modal = self.tabs.get(self.active).is_some_and(|entry| match &entry.kind {
            Tab::FileDiff(file_tab) => file_tab.has_modal_open(),
            Tab::DirDiff(dir_tab) => dir_tab.has_modal_open(),
            Tab::GitVcs(vcs_tab) => vcs_tab.has_modal_open(),
            Tab::GitLog(log_tab) => log_tab.has_modal_open(),
            Tab::Launcher(_)
            | Tab::DeferredFileDiff(_)
            | Tab::DeferredGitLog(_)
            | Tab::RepoTop(_) => false,
        });
        self.pending_close_id.is_some() || self.pending_quit || tab_modal
    }

    fn has_active_ime_preedit(&self) -> bool {
        self.tabs
            .get(self.active)
            .is_some_and(|entry| entry.kind.has_active_ime_preedit())
    }

    fn open_target(&mut self, ctx: &egui::Context, target: LaunchTarget) {
        self.open_target_with_prefetch(ctx, target, PrefetchedTargetWork::None);
    }

    fn open_target_with_prefetch(
        &mut self,
        ctx: &egui::Context,
        target: LaunchTarget,
        prefetched: PrefetchedTargetWork,
    ) {
        let id = self.alloc_id();
        let window_title = target.window_title();
        match (target, prefetched) {
            (
                LaunchTarget::Files { .. } | LaunchTarget::GitFile { .. },
                PrefetchedTargetWork::FileLoad {
                    title,
                    specs,
                    load,
                    fixed_window_title,
                },
            ) => {
                let tab = self.new_file_diff_tab_with_prefetched(ctx, id, title, specs, load);
                self.push_tab(id, Tab::FileDiff(Box::new(tab)), window_title, fixed_window_title);
            }
            (
                LaunchTarget::Dirs { left, right },
                PrefetchedTargetWork::DirScan { options, handle },
            ) => {
                let tab = DirDiffTab::new_with_scan(
                    id,
                    left,
                    right,
                    &self.settings.dir_diff,
                    options,
                    handle,
                );
                self.push_tab(id, Tab::DirDiff(Box::new(tab)), window_title, true);
            }
            (
                _,
                PrefetchedTargetWork::GitScan {
                    request,
                    pending_cli,
                    handle,
                },
            ) => {
                let tab = GitVcsTab::new_with_scan(
                    id,
                    *request,
                    pending_cli,
                    handle,
                    &self.settings.git_vcs,
                );
                self.push_tab(id, Tab::GitVcs(Box::new(tab)), window_title, true);
            }
            (
                _,
                PrefetchedTargetWork::GitLog {
                    repo_root,
                    subdir,
                    handle,
                },
            ) => {
                let tab = GitLogTab::new_with_stream(id, repo_root, subdir, handle);
                self.push_tab(id, Tab::GitLog(Box::new(tab)), window_title, true);
            }
            #[cfg(test)]
            (
                _,
                PrefetchedTargetWork::RepoTop { repo_top, handle },
            ) => {
                let tab = RepoTopTab::new_with_scan(id, repo_top, handle);
                self.push_tab(id, Tab::RepoTop(Box::new(tab)), window_title, true);
            }
            (LaunchTarget::Empty, _) => {
                self.push_tab(id, Tab::Launcher(LauncherState::default()), window_title, true)
            }
            (
                LaunchTarget::Files {
                    paths,
                    labels,
                    output,
                },
                _,
            ) => {
                let (title, specs) = build_file_pane_specs(&paths, &labels, output.as_ref());
                let tab = self.new_file_diff_tab(ctx, id, title, specs);
                self.push_tab(id, Tab::FileDiff(Box::new(tab)), window_title, false);
            }
            (LaunchTarget::Dirs { left, right }, _) => {
                let tab = DirDiffTab::new(
                    ctx,
                    id,
                    left,
                    right,
                    &self.settings.dir_diff,
                    &self.settings.file_filters,
                );
                self.push_tab(id, Tab::DirDiff(Box::new(tab)), window_title, true);
            }
            (LaunchTarget::GitLog { repo_root, subdir }, _) => {
                let tab = GitLogTab::new(ctx, id, repo_root, subdir);
                self.push_tab(id, Tab::GitLog(Box::new(tab)), window_title, true);
            }
            (LaunchTarget::RepoTop { repo_top }, _) => {
                let tab = RepoTopTab::new(ctx, id, repo_top);
                self.push_tab(id, Tab::RepoTop(Box::new(tab)), window_title, true);
            }
            #[cfg(test)]
            (LaunchTarget::GitDiff(request), _) => {
                let tab = GitVcsTab::new(ctx, id, request, &self.settings.git_vcs);
                self.push_tab(id, Tab::GitVcs(Box::new(tab)), window_title, true);
            }
            (LaunchTarget::GitDiffDeferred(spec), _) => {
                let request = spec.placeholder_request();
                let handle = spawn_deferred_git_diff_scan(
                    crate::RepaintNotifier::from_ctx(ctx.clone()),
                    spec.clone(),
                );
                let tab = GitVcsTab::new_with_scan(
                    id,
                    request,
                    Some(spec),
                    handle,
                    &self.settings.git_vcs,
                );
                self.push_tab(id, Tab::GitVcs(Box::new(tab)), window_title, true);
            }
            (
                LaunchTarget::GitFile {
                    repo_root,
                    rel_path,
                    abs_path,
                    left_label,
                    right_label,
                },
                _,
            ) => {
                let (title, specs) = build_git_file_pane_specs(
                    &repo_root,
                    &rel_path,
                    &abs_path,
                    left_label.as_deref(),
                    right_label.as_deref(),
                );
                let tab = self.new_file_diff_tab(ctx, id, title, specs);
                self.push_tab(id, Tab::FileDiff(Box::new(tab)), window_title, true);
            }
        }
    }

    #[cfg(test)]
    fn open_dir_action(&mut self, ctx: &egui::Context, action: DirOpenAction) {
        self.open_dir_action_with_activation(ctx, action, true);
    }

    fn open_dir_action_with_activation(
        &mut self,
        ctx: &egui::Context,
        action: DirOpenAction,
        activate: bool,
    ) {
        let id = self.alloc_id();
        let present_paths: Vec<PathBuf> = action
            .left
            .iter()
            .chain(action.right.iter())
            .cloned()
            .collect();
        let window_title = window_title_for_files(&present_paths);
        let title = action.rel_path.display().to_string();
        let kind = if activate {
            let specs = dir_action_pane_specs(&action);
            let tab = self.new_file_diff_tab(ctx, id, title, specs);
            Tab::FileDiff(Box::new(tab))
        } else {
            Tab::DeferredFileDiff(DeferredFileDiff {
                title,
                source: DeferredFileSource::Dir(action),
            })
        };
        self.push_tab_with_activation(id, kind, window_title, false, activate);
        // `show_tab_bar` already ran earlier in this frame, so schedule a repaint
        // to display newly appended background tabs immediately.
        if !activate {
            ctx.request_repaint();
        }
    }

    #[cfg(test)]
    fn open_git_action(&mut self, ctx: &egui::Context, action: GitOpenAction) {
        self.open_git_action_with_activation(ctx, action, true);
    }

    fn open_git_action_with_activation(
        &mut self,
        ctx: &egui::Context,
        action: GitOpenAction,
        activate: bool,
    ) {
        let id = self.alloc_id();
        let window_title = window_title_for_dir(&action.entry.repo_root);
        let title = action.entry.tree_path.display().to_string();
        let kind = if activate {
            let specs = git_entry_specs(&action.left, &action.right, &action.entry);
            let tab = self.new_file_diff_tab(ctx, id, title, specs);
            Tab::FileDiff(Box::new(tab))
        } else {
            // Defer `git_entry_specs` until first activation so working-tree
            // existence checks and blob loading run lazily with fresh disk state.
            Tab::DeferredFileDiff(DeferredFileDiff {
                title,
                source: DeferredFileSource::Git(action),
            })
        };
        self.push_tab_with_activation(id, kind, window_title, true, activate);
        if !activate {
            ctx.request_repaint();
        }
    }

    fn open_git_log_diff(&mut self, ctx: &egui::Context, action: GitLogOpenDiff) {
        let id = self.alloc_id();
        let window_title = window_title_for_dir(&action.request.repo_root);
        let tab = GitVcsTab::new(ctx, id, action.request, &self.settings.git_vcs);
        self.push_tab(id, Tab::GitVcs(Box::new(tab)), window_title, true);
    }

    fn open_repo_top_action(&mut self, ctx: &egui::Context, action: RepoTopOpenAction) {
        match action {
            RepoTopOpenAction::GitLog {
                rel_path,
                repo_root,
                background,
            } => {
                let id = self.alloc_id();
                let window_title = window_title_for_dir(&repo_root);
                let title = format!("log: {}", rel_path.display());
                let kind = if background {
                    Tab::DeferredGitLog(DeferredGitLog { title, repo_root })
                } else {
                    let tab = GitLogTab::new(ctx, id, repo_root, None).with_custom_title(title);
                    Tab::GitLog(Box::new(tab))
                };
                self.push_tab_with_activation(id, kind, window_title, true, !background);
                if background {
                    ctx.request_repaint();
                }
            }
            RepoTopOpenAction::LocalDiff {
                rel_path,
                repo_root,
            } => {
                let id = self.alloc_id();
                let window_title = window_title_for_dir(&repo_root);
                let title = format!("git: {}", rel_path.display());
                let tab = GitVcsTab::new(
                    ctx,
                    id,
                    GitDiffRequest::status(repo_root),
                    &self.settings.git_vcs,
                )
                .with_custom_title(title);
                self.push_tab(id, Tab::GitVcs(Box::new(tab)), window_title, true);
            }
        }
    }

    fn sync_external_amend_files(&mut self) {
        for entry in &mut self.tabs {
            if let Tab::GitLog(log_tab) = &mut entry.kind {
                log_tab.sync_external_amend_file();
            }
        }
    }

    /// Drains completed background Git mutation channels across all tabs (including
    /// inactive ones) so finished operations never block tab or window close checks.
    fn poll_tab_mutations(&mut self, ctx: &egui::Context) {
        for entry in &mut self.tabs {
            match &mut entry.kind {
                Tab::DirDiff(dir_tab) => dir_tab.poll_action(ctx),
                Tab::GitLog(log_tab) => log_tab.poll_mutation(ctx),
                Tab::GitVcs(vcs_tab) => vcs_tab.poll_action(ctx),
                _ => {}
            }
        }
    }

    fn request_close_tab(&mut self, ctx: &egui::Context, index: usize) {
        if self.allow_close {
            return;
        }
        self.poll_tab_mutations(ctx);
        if self.tabs.len() == 1 && self.update_manager.is_updating() {
            self.block_close_for_active_update(ctx);
            return;
        }
        if let Some(entry) = self.tabs.get_mut(index) {
            if entry.kind.has_active_mutation() {
                entry.kind.notify_close_blocked_by_mutation();
                self.active = index;
                ctx.request_repaint();
                return;
            }
            if let Tab::GitLog(log_tab) = &mut entry.kind {
                log_tab.sync_external_amend_file();
            }
        }
        let Some(entry) = self.tabs.get(index) else {
            return;
        };
        if entry.kind.has_unsaved() {
            self.pending_close_id = Some(entry.id);
        } else {
            self.force_close_tab(ctx, index);
        }
    }

    fn focus_active_file_tab(&mut self) {
        if let Some(entry) = self.tabs.get_mut(self.active) {
            if let Tab::FileDiff(file_tab) = &mut entry.kind {
                file_tab.request_focus();
            }
        }
    }

    fn step_active_tab(&mut self, ctx: &egui::Context, delta: isize, wrap: bool) {
        let len = self.tabs.len();
        if len <= 1 {
            return;
        }
        let next = if wrap {
            let len_i = len as isize;
            (self.active as isize + delta.rem_euclid(len_i)).rem_euclid(len_i) as usize
        } else {
            let max_idx = (len - 1) as isize;
            (self.active as isize).saturating_add(delta).clamp(0, max_idx) as usize
        };
        if next != self.active {
            surrender_focus_and_popups(ctx);
            self.active = next;
            self.activate_current_tab(ctx);
        }
    }

    fn open_settings_about(&mut self, ctx: &egui::Context) {
        crate::context_menu::close_any(ctx);
        surrender_focus_and_popups(ctx);
        self.font_catalog.retry_if_failed(ctx);
        self.settings_dialog.open_about();
    }

    fn block_close_for_active_update(&mut self, ctx: &egui::Context) {
        self.open_settings_about(ctx);
        self.update_manager.notify_close_blocked();
        ctx.request_repaint();
    }

    fn toggle_settings_dialog(&mut self, ctx: &egui::Context) {
        if self.settings_dialog.open {
            surrender_focus_and_popups(ctx);
            self.settings_dialog.close();
            self.activate_current_tab(ctx);
        } else {
            surrender_focus_and_popups(ctx);
            self.font_catalog.retry_if_failed(ctx);
            self.settings_dialog.open();
        }
    }

    fn handle_window_shortcuts(&mut self, ctx: &egui::Context) {
        let mut ctrl_tab_delta = std::mem::take(&mut self.pending_ctrl_tab_delta);
        // Also consume Ctrl+Tab / Shift+Ctrl+Tab directly from InputState for
        // callers that invoke `handle_window_shortcuts` without `raw_input_hook`.
        ctx.input_mut(|i| {
            ctrl_tab_delta =
                ctrl_tab_delta.saturating_add(crate::drain_ctrl_tab_delta(&mut i.events));
        });

        #[derive(Clone, Copy)]
        enum WinAction {
            Quit,
            NewTab,
            CloseTab,
            ToggleFullscreen,
            ToggleMaximize,
            ToggleSettings,
            OpenShortcuts,
            StepTab(isize),
            MoveTab(isize),
            SelectTab(usize),
        }
        const NONE: Modifiers = Modifiers::NONE;
        const CMD: Modifiers = Modifiers::COMMAND;
        const ALT: Modifiers = Modifiers::ALT;
        const CMD_ALT: Modifiers = Modifiers::COMMAND.plus(Modifiers::ALT);
        const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
        const CMD_ALT_SHIFT: Modifiers = Modifiers::COMMAND
            .plus(Modifiers::ALT)
            .plus(Modifiers::SHIFT);
        #[cfg(target_os = "macos")]
        const SETTINGS_SHORTCUT: (Modifiers, Key, WinAction) =
            (CMD, Key::Comma, WinAction::ToggleSettings);
        #[cfg(not(target_os = "macos"))]
        const SETTINGS_SHORTCUT: (Modifiers, Key, WinAction) =
            (ALT, Key::S, WinAction::ToggleSettings);
        const BINDINGS: &[(Modifiers, Key, WinAction)] = &[
            (CMD, Key::Q, WinAction::Quit),
            (CMD, Key::N, WinAction::NewTab),
            (CMD, Key::W, WinAction::CloseTab),
            (NONE, Key::F11, WinAction::ToggleFullscreen),
            (ALT, Key::X, WinAction::ToggleMaximize),
            SETTINGS_SHORTCUT,
            (CMD_SHIFT, Key::Slash, WinAction::OpenShortcuts),
            (CMD_SHIFT, Key::Questionmark, WinAction::OpenShortcuts),
            (CMD, Key::Questionmark, WinAction::OpenShortcuts),
            (CMD_ALT, Key::PageUp, WinAction::StepTab(-1)),
            (CMD_ALT, Key::PageDown, WinAction::StepTab(1)),
            (CMD, Key::PageUp, WinAction::StepTab(-1)),
            (CMD, Key::PageDown, WinAction::StepTab(1)),
            (CMD_ALT_SHIFT, Key::PageUp, WinAction::MoveTab(-1)),
            (CMD_ALT_SHIFT, Key::PageDown, WinAction::MoveTab(1)),
            (CMD_SHIFT, Key::PageUp, WinAction::MoveTab(-1)),
            (CMD_SHIFT, Key::PageDown, WinAction::MoveTab(1)),
            (ALT, Key::Num1, WinAction::SelectTab(0)),
            (ALT, Key::Num2, WinAction::SelectTab(1)),
            (ALT, Key::Num3, WinAction::SelectTab(2)),
            (ALT, Key::Num4, WinAction::SelectTab(3)),
            (ALT, Key::Num5, WinAction::SelectTab(4)),
            (ALT, Key::Num6, WinAction::SelectTab(5)),
            (ALT, Key::Num7, WinAction::SelectTab(6)),
            (ALT, Key::Num8, WinAction::SelectTab(7)),
            (ALT, Key::Num9, WinAction::SelectTab(8)),
            (ALT, Key::Num0, WinAction::SelectTab(9)),
        ];
        const SETTINGS_OPEN_BINDINGS: &[(Modifiers, Key, WinAction)] = &[
            (CMD, Key::Q, WinAction::Quit),
            (NONE, Key::F11, WinAction::ToggleFullscreen),
            SETTINGS_SHORTCUT,
            (CMD_SHIFT, Key::Slash, WinAction::OpenShortcuts),
            (CMD_SHIFT, Key::Questionmark, WinAction::OpenShortcuts),
            (CMD, Key::Questionmark, WinAction::OpenShortcuts),
        ];
        let active_bindings = if self.settings_dialog.open {
            SETTINGS_OPEN_BINDINGS
        } else {
            BINDINGS
        };
        let action = ctx.input_mut(|i| crate::consume_exact_binding(i, active_bindings));
        match action {
            Some(WinAction::Quit) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Some(WinAction::NewTab) => {
                surrender_focus_and_popups(ctx);
                self.push_launcher_tab();
            }
            Some(WinAction::CloseTab) => {
                surrender_focus_and_popups(ctx);
                self.request_close_tab(ctx, self.active);
            }
            Some(WinAction::ToggleFullscreen) => {
                self.is_fullscreen = !self.is_fullscreen(ctx);
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.is_fullscreen));
            }
            Some(WinAction::ToggleMaximize) => self.toggle_maximize(ctx),
            Some(WinAction::ToggleSettings) => self.toggle_settings_dialog(ctx),
            Some(WinAction::OpenShortcuts) => {
                surrender_focus_and_popups(ctx);
                self.font_catalog.retry_if_failed(ctx);
                self.settings_dialog.open_shortcuts();
            }
            Some(WinAction::StepTab(delta)) => self.step_active_tab(ctx, delta, false),
            Some(WinAction::MoveTab(delta)) if self.tabs.len() > 1 => {
                let max_idx = self.tabs.len().saturating_sub(1) as isize;
                let target = (self.active as isize + delta).clamp(0, max_idx) as usize;
                if target != self.active {
                    self.tabs.swap(self.active, target);
                    self.active = target;
                    self.focus_active_file_tab();
                }
            }
            Some(WinAction::SelectTab(idx)) if idx < self.tabs.len() && idx != self.active => {
                surrender_focus_and_popups(ctx);
                self.active = idx;
                self.activate_current_tab(ctx);
            }
            None if ctrl_tab_delta != 0 => {
                if self.settings_dialog.open {
                    self.settings_dialog.step_tab(ctx, ctrl_tab_delta);
                } else {
                    self.step_active_tab(ctx, ctrl_tab_delta, true);
                }
            }
            _ => {}
        }
    }

    fn handle_zoom_shortcuts(&mut self, ctx: &egui::Context) {
        #[derive(Clone, Copy)]
        enum ZoomAction {
            Reset,
            In,
            Out,
        }
        const CMD: Modifiers = Modifiers::COMMAND;
        const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
        // Match exact modifiers (excluding Alt) so AltGr+0 / Ctrl+Alt+0 (e.g. `}`
        // on European layouts) never triggers UI zoom reset.
        const ZOOM_BINDINGS: &[(Modifiers, Key, ZoomAction)] = &[
            (CMD, Key::Num0, ZoomAction::Reset),
            (CMD, Key::Plus, ZoomAction::In),
            (CMD_SHIFT, Key::Plus, ZoomAction::In),
            (CMD, Key::Equals, ZoomAction::In),
            (CMD_SHIFT, Key::Equals, ZoomAction::In),
            (CMD, Key::Minus, ZoomAction::Out),
            (CMD_SHIFT, Key::Minus, ZoomAction::Out),
        ];
        let current_zoom = sanitize_ui_zoom(self.settings.ui_zoom);
        let next_user_zoom = ctx
            .input_mut(|i| crate::consume_exact_binding(i, ZOOM_BINDINGS))
            .map(|action| match action {
                ZoomAction::Reset => DEFAULT_UI_ZOOM,
                ZoomAction::In => step_user_zoom(self.base_scale, current_zoom, USER_ZOOM_STEP),
                ZoomAction::Out => step_user_zoom(self.base_scale, current_zoom, -USER_ZOOM_STEP),
            });
        if let Some(zoom) = next_user_zoom {
            let effective = effective_zoom(self.base_scale, zoom);
            ctx.set_zoom_factor(effective);
            if zoom.to_bits() != self.settings.ui_zoom.to_bits() {
                self.settings.ui_zoom = zoom;
                self.prefs_dirty = true;
            }
        }
    }

    fn close_window(&mut self, ctx: &egui::Context) {
        self.pending_close_id = None;
        self.pending_quit = false;
        self.allow_close = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn force_close_tab(&mut self, ctx: &egui::Context, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            if self.update_manager.is_updating() {
                self.block_close_for_active_update(ctx);
                return;
            }
            // Closing the last tab exits the application; keep the tab in place
            // until eframe finishes shutting down so closing frames do not flash
            // empty or reset the window title.
            self.close_window(ctx);
            return;
        }
        self.tabs.remove(index);
        if index < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.activate_current_tab(ctx);
    }

    fn is_fullscreen(&self, ctx: &egui::Context) -> bool {
        ctx.input(|i| i.viewport().fullscreen)
            .unwrap_or(self.is_fullscreen)
    }

    fn is_maximized(&self, ctx: &egui::Context) -> bool {
        ctx.input(|i| i.viewport().maximized)
            .unwrap_or(self.is_maximized)
    }

    fn toggle_maximize(&mut self, ctx: &egui::Context) {
        if self.is_fullscreen(ctx) {
            self.is_fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            self.is_maximized = true;
        } else {
            self.is_maximized = !self.is_maximized(ctx);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
    }

    /// Renders an in-app titlebar when native/winit window decorations are disabled
    /// (e.g., on WSLg Wayland to avoid Weston 9's `wl_shm_pool.resize` crash).
    /// Returns the bounding rectangle of the window-control buttons so resize edge
    /// detection does not steal clicks from the Close/Maximize/Minimize buttons.
    fn show_custom_title_bar(&mut self, ctx: &egui::Context, hide_text: bool) -> Option<egui::Rect> {
        if self.is_fullscreen(ctx) {
            return None;
        }
        let is_maximized = self.is_maximized(ctx);
        let is_focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        let title = self.active_window_title().to_owned();
        let bar_height = (ctx.style().spacing.interact_size.y + 6.0).max(TITLEBAR_MIN_HEIGHT);
        let top_inset = if is_maximized {
            0.0
        } else {
            TITLEBAR_RESIZE_INSET
        };
        let right_inset = if is_maximized {
            0.0
        } else {
            TITLEBAR_RESIZE_INSET
        };

        let visuals = ctx.style().visuals.clone();
        let bar_fill = visuals.panel_fill;
        let sep_color = visuals.widgets.noninteractive.bg_stroke.color;
        let title_color = if is_focused {
            visuals.strong_text_color()
        } else {
            visuals.weak_text_color()
        };

        let mut want_minimize = false;
        let mut want_toggle_maximize = false;
        let mut want_close = false;
        let mut want_start_drag = false;
        let mut controls_rect = None;

        TopBottomPanel::top("custom_title_bar")
            .exact_height(bar_height)
            .frame(
                egui::Frame::NONE
                    .fill(bar_fill)
                    .stroke(egui::Stroke::NONE),
            )
            .show_separator_line(false)
            .show(ctx, |ui| {
                let full_rect = ui.max_rect();
                ui.painter().hline(
                    full_rect.x_range(),
                    full_rect.bottom() - 0.5,
                    egui::Stroke::new(1.0_f32, sep_color),
                );

                let controls_w = TITLEBAR_BUTTON_WIDTH * 3.0;
                let btn_rect = egui::Rect::from_min_max(
                    egui::pos2(
                        (full_rect.right() - right_inset - controls_w).max(full_rect.left()),
                        full_rect.top() + top_inset,
                    ),
                    egui::pos2(full_rect.right() - right_inset, full_rect.bottom() - 1.0),
                );
                controls_rect = Some(btn_rect);

                // Leave the outer resize margin free on unmaximized windows so dragging
                // the top/left border starts a compositor resize instead of a window move.
                let drag_min_x = full_rect.left()
                    + if is_maximized {
                        0.0
                    } else {
                        WINDOW_RESIZE_EDGE_MARGIN
                    };
                let drag_min_y = full_rect.top()
                    + if is_maximized {
                        0.0
                    } else {
                        WINDOW_RESIZE_EDGE_MARGIN
                    };
                let drag_rect = egui::Rect::from_min_max(
                    egui::pos2(drag_min_x, drag_min_y),
                    egui::pos2(btn_rect.left().max(drag_min_x), full_rect.bottom() - 1.0),
                );
                let drag_resp = ui.interact(
                    drag_rect,
                    egui::Id::new("custom_title_bar_drag"),
                    egui::Sense::click_and_drag(),
                );
                if drag_resp.double_clicked_by(egui::PointerButton::Primary) {
                    want_toggle_maximize = true;
                } else if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                    want_start_drag = true;
                }

                // Paint app icon and ellipsized window title inside the left portion of the bar.
                let title_area = egui::Rect::from_min_max(
                    egui::pos2(full_rect.left() + 8.0, full_rect.top()),
                    egui::pos2(
                        (btn_rect.left() - 6.0).max(full_rect.left() + 8.0),
                        full_rect.bottom() - 1.0,
                    ),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(title_area), |ui| {
                    ui.set_clip_rect(title_area.intersect(ui.clip_rect()));
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let _ = crate::icon::show_app_icon(ui, 16.0);
                        if !hide_text {
                            ui.add(
                                egui::Label::new(RichText::new(&title).color(title_color))
                                    .truncate()
                                    .selectable(false),
                            );
                        }
                    });
                });

                // Paint Minimize, Maximize/Restore, and Close controls on the right.
                let btn_h = btn_rect.height().max(1.0);
                let min_rect = egui::Rect::from_min_size(
                    btn_rect.min,
                    egui::vec2(TITLEBAR_BUTTON_WIDTH, btn_h),
                );
                let max_rect = egui::Rect::from_min_size(
                    egui::pos2(min_rect.right(), btn_rect.top()),
                    egui::vec2(TITLEBAR_BUTTON_WIDTH, btn_h),
                );
                let close_rect = egui::Rect::from_min_size(
                    egui::pos2(max_rect.right(), btn_rect.top()),
                    egui::vec2(TITLEBAR_BUTTON_WIDTH, btn_h),
                );
                if paint_titlebar_control_button(
                    ui,
                    min_rect,
                    TitlebarControl::Minimize,
                    is_focused,
                    !hide_text,
                )
                .clicked()
                {
                    want_minimize = true;
                }
                if paint_titlebar_control_button(
                    ui,
                    max_rect,
                    TitlebarControl::Maximize {
                        maximized: is_maximized,
                    },
                    is_focused,
                    !hide_text,
                )
                .clicked()
                {
                    want_toggle_maximize = true;
                }
                if paint_titlebar_control_button(
                    ui,
                    close_rect,
                    TitlebarControl::Close,
                    is_focused,
                    !hide_text,
                )
                .clicked()
                {
                    want_close = true;
                }
            });

        if !self.allow_close {
            if want_close {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if want_minimize {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            } else if want_toggle_maximize {
                self.toggle_maximize(ctx);
            } else if want_start_drag {
                self.alt_drag.on_compositor_drag_started();
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
        }
        controls_rect
    }

    /// Pre-filters root-viewport input before `egui`'s `begin_pass`:
    /// - Captures `Ctrl+Tab` / `Shift+Ctrl+Tab` before `egui::Memory::Focus::begin_pass`
    ///   sees `Key::Tab` (which ignores `Ctrl` and would otherwise cycle widget focus
    ///   onto tab-bar buttons or sibling controls).
    /// - Intercepts `Alt + Primary` (window move) and `Alt + Secondary` (3x3-grid
    ///   window resize) before `PointerState::begin_pass` runs so widgets never see
    ///   the click/context-menu and `PointerState` cannot stay stuck with a held
    ///   button if the Wayland compositor grabs the pointer without sending a
    ///   matching release event.
    pub(super) fn preprocess_raw_input(
        &mut self,
        ctx: &egui::Context,
        raw_input: &mut egui::RawInput,
    ) {
        if raw_input.viewport_id != egui::ViewportId::ROOT {
            return;
        }
        self.pending_ctrl_tab_delta = 0;
        if self.allow_close {
            return;
        }
        self.pending_ctrl_tab_delta = crate::drain_ctrl_tab_delta(&mut raw_input.events);
        if self.settings_dialog.open
            && !self.has_modal_open()
            && !self.has_active_ime_preedit()
            && !crate::editor_pane::ctx_has_ime_activity(ctx)
        {
            let has_ime_preedit = raw_input.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Ime(egui::ImeEvent::Preedit(s)) if !s.is_empty()
                )
            });
            if !has_ime_preedit && self.pending_ctrl_tab_delta != 0 {
                let delta = std::mem::take(&mut self.pending_ctrl_tab_delta);
                self.settings_dialog.step_tab(ctx, delta);
            }
            self.settings_dialog.preprocess_raw_input(ctx, raw_input);
        }
        if !self.alt_drag.enabled {
            return;
        }
        let is_fullscreen = raw_input
            .viewport()
            .fullscreen
            .or_else(|| ctx.input(|i| i.viewport().fullscreen))
            .unwrap_or(self.is_fullscreen);
        let is_maximized = raw_input
            .viewport()
            .maximized
            .or_else(|| ctx.input(|i| i.viewport().maximized))
            .unwrap_or(self.is_maximized);
        let backend_focused = raw_input.viewport().focused.unwrap_or(raw_input.focused);
        let cancel_egui_drag = self.alt_drag.filter_events(
            &mut raw_input.events,
            AltDragFrameInput {
                modifiers: raw_input.modifiers,
                backend_focused,
                time: raw_input.time,
                is_fullscreen,
                is_maximized,
            },
        );
        if cancel_egui_drag {
            ctx.stop_dragging();
        }
    }

    fn dispatch_pending_alt_drag(&mut self, ctx: &egui::Context) {
        let Some(request) = self.alt_drag.pending.take() else {
            return;
        };
        if self.allow_close || self.is_fullscreen(ctx) {
            return;
        }
        match request {
            AltDragRequest::Move => {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            AltDragRequest::Resize(pos) => {
                if !self.is_maximized(ctx) {
                    let dir = alt_drag_resize_direction(ctx.screen_rect(), pos);
                    ctx.set_cursor_icon(resize_cursor_icon(dir));
                    ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
                }
            }
        }
    }

    /// Handles outer-edge resize cursors, `ViewportCommand::BeginResize`, and a
    /// subtle 1px frame outline when using the in-app borderless window chrome.
    fn handle_window_resize_borders(
        &mut self,
        ctx: &egui::Context,
        controls_rect: Option<egui::Rect>,
    ) {
        if self.is_maximized(ctx) || self.is_fullscreen(ctx) {
            return;
        }

        let screen_rect = ctx.screen_rect();
        let border_color = ctx.style().visuals.widgets.noninteractive.bg_stroke.color;
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("custom_window_border"),
        ));
        painter.rect_stroke(
            screen_rect,
            0.0,
            egui::Stroke::new(1.0_f32, border_color),
            egui::StrokeKind::Inside,
        );

        let (hover_pos, any_down, primary_pressed) = ctx.input(|i| {
            (
                i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()),
                i.pointer.any_down(),
                i.pointer.primary_pressed(),
            )
        });
        // Do not hijack an in-progress drag (e.g., text selection or scrollbar drag)
        // that started inside the window and crossed near an edge.
        if any_down && !primary_pressed {
            return;
        }
        let Some(pos) = hover_pos else {
            return;
        };
        if controls_rect.is_some_and(|r| r.contains(pos)) {
            return;
        }
        // Do not intercept pointer hovers/clicks over floating modals or popups
        // whose edges touch the viewport border.
        if ctx
            .layer_id_at(pos)
            .is_some_and(|id| id.order > egui::Order::Background)
        {
            return;
        }
        if let Some(dir) = window_resize_direction(screen_rect, pos) {
            ctx.set_cursor_icon(resize_cursor_icon(dir));
            if primary_pressed && !self.allow_close {
                self.alt_drag.on_compositor_drag_started();
                ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
            }
        }
    }

    fn show_startup_loading_frame(&mut self, ctx: &egui::Context, palette: &Palette) {
        self.capture_window_size(ctx);
        let titlebar_controls_rect = if self.custom_titlebar {
            self.show_custom_title_bar(ctx, true)
        } else {
            None
        };
        self.show_tab_bar_loading_chrome(ctx);
        CentralPanel::default().show(ctx, |ui| {
            self.show_active_tab_loading_chrome(ui, palette);
        });
        self.has_presented_first_frame = true;
        self.sync_window_title(ctx);
        if self.custom_titlebar {
            self.handle_window_resize_borders(ctx, titlebar_controls_rect);
        }
        self.dispatch_pending_alt_drag(ctx);
    }

    fn show_tab_bar_loading_chrome(&self, ctx: &egui::Context) {
        TopBottomPanel::top("tab_bar").show(ctx, |ui| {
            let h = ui.spacing().interact_size.y;
            ui.allocate_space(egui::vec2(ui.available_width(), h));
        });
    }

    fn show_active_tab_loading_chrome(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let Some(entry) = self.tabs.get_mut(self.active) else {
            return;
        };
        match &mut entry.kind {
            Tab::Launcher(_) | Tab::DeferredFileDiff(_) | Tab::DeferredGitLog(_) => {}
            Tab::FileDiff(file_tab) => {
                file_tab.show_loading_chrome(ui, &self.settings.diff_pane_splits, palette);
            }
            Tab::DirDiff(dir_tab) => dir_tab.show_loading_chrome(ui),
            Tab::GitVcs(vcs_tab) => {
                let was_pending = vcs_tab.has_pending_cli();
                vcs_tab.show_loading_chrome(ui);
                if was_pending && !vcs_tab.has_pending_cli() {
                    entry.window_title = window_title_for_dir(vcs_tab.repo_root());
                }
            }
            Tab::GitLog(log_tab) => {
                log_tab.show_loading_chrome(ui, palette, self.settings.git_log_preview_height);
            }
            Tab::RepoTop(repo_tab) => {
                repo_tab.show_loading_chrome(ui, palette, self.settings.git_log_preview_height);
            }
        }
    }

    fn show_tab_bar(&mut self, ctx: &egui::Context, palette: &Palette) {
        let mut select_idx = None;
        let mut close_idx = None;
        let mut add_launcher = false;
        let mut toggle_settings = false;
        let mut open_about = false;
        let modal_open = self.has_modal_open();
        let update_badge = self.update_manager.tab_bar_badge();
        let active_tab_id = self.tabs.get(self.active).map(|t| t.id);
        let active_changed = self.last_tab_bar_active_id != active_tab_id;
        self.last_tab_bar_active_id = active_tab_id;
        #[cfg(target_os = "macos")]
        let settings_tooltip = "Open or close application settings (Cmd+,)";
        #[cfg(not(target_os = "macos"))]
        let settings_tooltip = "Open or close application settings (Alt+S)";
        TopBottomPanel::top("tab_bar").show(ctx, |ui| {
            ui.add_enabled_ui(!modal_open, |ui| {
                // Allocate right-pinned controls (Settings, Update badge, and `+`)
                // first so opening many background tabs never pushes them off-screen.
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .selectable_label(self.settings_dialog.open, "Settings")
                        .on_hover_text(settings_tooltip)
                        .clicked()
                    {
                        toggle_settings = true;
                    }
                    if let Some(badge) = &update_badge {
                        let (label, color, tooltip) = match badge {
                            TabBarUpdateBadge::UpdateAvailable {
                                current_short,
                                remote_short,
                            } => (
                                "Update available",
                                palette.status_modified,
                                format!(
                                    "New version available ({current_short} -> {remote_short}). Click to open About."
                                ),
                            ),
                            TabBarUpdateBadge::Updating => (
                                "Updating...",
                                palette.status_modified,
                                "In-app update is running. Click to view progress.".to_owned(),
                            ),
                            TabBarUpdateBadge::InstalledPendingRestart => (
                                "Restart to update",
                                palette.status_added,
                                "Update installed. Restart contra to use the new version."
                                    .to_owned(),
                            ),
                        };
                        let btn = Button::new(RichText::new(label).small().color(color))
                            .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.55)))
                            .corner_radius(3.0);
                        if ui.add(btn).on_hover_text(tooltip).clicked() {
                            open_about = true;
                        }
                    }
                    if ui.button("+").on_hover_text("New comparison (Ctrl+N)").clicked() {
                        add_launcher = true;
                    }
                    ui.separator();
                    let strip_width = ui.available_width().max(40.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(strip_width, ui.spacing().interact_size.y),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            egui::ScrollArea::horizontal()
                                .id_salt("tab_bar_scroll")
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                                )
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        for (i, entry) in self.tabs.iter().enumerate() {
                                            let selected = i == self.active;
                                            let resp = ui.selectable_label(
                                                selected,
                                                entry.kind.title(),
                                            );
                                            if selected && active_changed {
                                                resp.scroll_to_me(Some(Align::Center));
                                            }
                                            if resp.clicked() {
                                                select_idx = Some(i);
                                            }
                                            if ui
                                                .add(Button::new("×").frame(false))
                                                .on_hover_text("Close tab (Ctrl+W)")
                                                .clicked()
                                            {
                                                close_idx = Some(i);
                                            }
                                            ui.separator();
                                        }
                                    });
                                });
                        },
                    );
                });
            });
        });
        if !self.allow_close {
            let mut switched_tab = false;
            if let Some(idx) = select_idx {
                if idx != self.active {
                    surrender_focus_and_popups(ctx);
                }
                self.active = idx;
                switched_tab = true;
            }
            if toggle_settings {
                self.toggle_settings_dialog(ctx);
                switched_tab = false;
            } else if open_about {
                self.open_settings_about(ctx);
                switched_tab = false;
            }
            if switched_tab {
                self.activate_current_tab(ctx);
            }
            if let Some(idx) = close_idx {
                surrender_focus_and_popups(ctx);
                self.request_close_tab(ctx, idx);
            }
            if add_launcher && !self.allow_close {
                surrender_focus_and_popups(ctx);
                self.push_launcher_tab();
            }
        }
    }

    fn complete_pending_tab_close(&mut self, ctx: &egui::Context, index: usize) {
        self.force_close_tab(ctx, index);
        if self.pending_quit {
            if self.tabs.iter().any(|t| t.kind.has_unsaved()) {
                ctx.request_repaint();
            } else {
                self.close_window(ctx);
            }
        }
    }

    fn show_unsaved_dialog(&mut self, ctx: &egui::Context) {
        let closing_from_modal = self.pending_close_id.is_some() || self.pending_quit;
        if let Some(tab_id) = self.pending_close_id {
            let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
                self.pending_close_id = None;
                return;
            };
            let is_amend_draft = self.tabs[idx].kind.has_unsaved_amend_draft();
            let (prompt, save_label, discard_label) = if is_amend_draft {
                (
                    "This Git log tab has an unsaved Amend Commit Message draft.",
                    None,
                    "Discard & Close",
                )
            } else {
                (
                    "This comparison tab has unsaved edits.",
                    Some("Save & Close"),
                    "Discard",
                )
            };
            match show_confirm_dialog(ctx, prompt, save_label, discard_label) {
                Some(ConfirmChoice::Save) => {
                    let saved = match &mut self.tabs[idx].kind {
                        Tab::FileDiff(tab) => tab.save_all(),
                        _ => true,
                    };
                    self.pending_close_id = None;
                    if saved {
                        self.complete_pending_tab_close(ctx, idx);
                    } else {
                        self.pending_quit = false;
                        self.active = idx;
                        if !self.has_modal_open() {
                            self.focus_active_file_tab();
                        }
                        ctx.request_repaint();
                    }
                }
                Some(ConfirmChoice::Discard) => {
                    self.pending_close_id = None;
                    self.complete_pending_tab_close(ctx, idx);
                }
                Some(ConfirmChoice::Cancel) => {
                    self.pending_close_id = None;
                    self.focus_active_file_tab();
                    ctx.request_repaint();
                }
                None => {}
            }
        } else if self.pending_quit {
            let has_file_edits = self.tabs.iter().any(|t| t.kind.has_unsaved_file_edits());
            let has_amend_drafts = self.tabs.iter().any(|t| t.kind.has_unsaved_amend_draft());
            if !has_file_edits && !has_amend_drafts {
                self.close_window(ctx);
            } else {
                let (prompt, save_label, discard_label) = match (has_file_edits, has_amend_drafts) {
                    (true, false) => (
                        "One or more tabs have unsaved edits. Quit anyway?",
                        Some("Save All & Quit"),
                        "Discard & Quit",
                    ),
                    (false, true) => (
                        "An Amend Commit Message draft has unsaved edits. Quit anyway?",
                        None,
                        "Discard & Quit",
                    ),
                    (true, true) => (
                        "Tabs have unsaved file edits and an unsaved Amend Commit Message draft. Quit anyway?",
                        Some("Save Files & Discard Draft"),
                        "Discard All & Quit",
                    ),
                    (false, false) => unreachable!(),
                };
                match show_confirm_dialog(ctx, prompt, save_label, discard_label) {
                    Some(ConfirmChoice::Save) => {
                        let mut first_failed = None;
                        for (idx, entry) in self.tabs.iter_mut().enumerate() {
                            if let Tab::FileDiff(file_tab) = &mut entry.kind {
                                if !file_tab.save_all() && first_failed.is_none() {
                                    first_failed = Some(idx);
                                }
                            }
                        }
                        self.pending_quit = false;
                        if let Some(failed_idx) = first_failed {
                            self.active = failed_idx;
                            if !self.has_modal_open() {
                                self.focus_active_file_tab();
                            }
                            ctx.request_repaint();
                        } else {
                            self.close_window(ctx);
                        }
                    }
                    Some(ConfirmChoice::Discard) => {
                        self.close_window(ctx);
                    }
                    Some(ConfirmChoice::Cancel) => {
                        self.pending_quit = false;
                        self.focus_active_file_tab();
                        ctx.request_repaint();
                    }
                    None => {}
                }
            }
        }
        if closing_from_modal && self.allow_close {
            // Keep Settings hidden during the final shutdown frames after it was
            // already suppressed behind the unsaved-changes confirmation modal.
            self.settings_dialog.open = false;
        }
    }
}

#[derive(Clone, Copy)]
enum ConfirmChoice {
    Save,
    Discard,
    Cancel,
}

fn show_confirm_dialog(
    ctx: &egui::Context,
    prompt: &str,
    save_label: Option<&str>,
    discard_label: &str,
) -> Option<ConfirmChoice> {
    let mut choice = None;
    let mut open = true;
    Window::new("Unsaved changes")
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(prompt);
            ui.horizontal(|ui| {
                if let Some(label) = save_label {
                    if ui.button(label).clicked() {
                        choice = Some(ConfirmChoice::Save);
                    }
                }
                if ui.button(discard_label).clicked() {
                    choice = Some(ConfirmChoice::Discard);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(ConfirmChoice::Cancel);
                }
            });
        });
    if choice.is_none() && (!open || ctx.input_mut(crate::escape_shortcut_pressed)) {
        return Some(ConfirmChoice::Cancel);
    }
    choice
}

impl ContraApp {
    fn update_ui(&mut self, ctx: &egui::Context) {
        // Any `ctx.set_fonts` queued during the previous pass has been applied by
        // `begin_pass`, so clear the single-frame hold before polling new events.
        self.pending_font_apply = false;
        self.poll_startup_fonts(ctx, false);
        self.update_manager.poll(ctx);

        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            self.poll_tab_mutations(ctx);
            if self.update_manager.is_updating() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.block_close_for_active_update(ctx);
            } else if let Some(idx) = self.tabs.iter().position(|t| t.kind.has_active_mutation()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.active = idx;
                self.tabs[idx].kind.notify_close_blocked_by_mutation();
                ctx.request_repaint();
            } else {
                self.sync_external_amend_files();
                if self.tabs.iter().any(|t| t.kind.has_unsaved()) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.pending_quit = true;
                }
            }
        }

        let palette = Palette::for_theme(self.settings.theme)
            .with_diff_color_strength(self.settings.diff_color_strength);

        if self.is_waiting_for_startup_fonts() {
            self.pending_ctrl_tab_delta = 0;
            self.show_startup_loading_frame(ctx, &palette);
            return;
        }

        let ime_active_before =
            self.has_active_ime_preedit() || crate::editor_pane::ctx_has_ime_activity(ctx);
        if !self.has_modal_open() && !self.allow_close && !ime_active_before {
            self.handle_window_shortcuts(ctx);
        } else {
            self.pending_ctrl_tab_delta = 0;
        }

        let prefs_before = self.prefs_snapshot();
        self.capture_window_size(ctx);

        let titlebar_controls_rect = if self.custom_titlebar {
            self.show_custom_title_bar(ctx, false)
        } else {
            None
        };
        self.show_tab_bar(ctx, &palette);
        // Materialize a deferred background tab if `self.active` landed on one.
        self.materialize_active_tab(ctx);
        // Re-evaluate after the tab bar so clicking a dirty tab's close button hides
        // the Settings dialog in the same frame the confirmation window opens.
        let modal_open = self.has_modal_open();

        let settings_was_open = self.settings_dialog.open;
        let ui_toolbar_was_open = matches!(
            self.tabs.get(self.active).map(|e| &e.kind),
            Some(Tab::FileDiff(file_tab)) if file_tab.is_ui_toolbar_open()
        );
        if settings_was_open {
            self.font_catalog.ensure_scan_started(ctx);
        }
        self.font_catalog.poll();
        let tab_shortcuts_enabled = !modal_open && !settings_was_open && !self.allow_close;
        let mut dir_action = None;
        let mut git_action = None;
        let mut git_log_action = None;
        let mut repo_top_action = None;
        let mut launched = None;

        // Defer syntect highlighting on Frame 0 so the initial top-level window
        // presents immediately without blocking on grammar compilation.
        let defer_syntax_on_first_frame =
            !self.has_presented_first_frame && self.settings.syntax_highlight;
        let editor_view_opts = EditorViewOptions {
            wrap_lines: self.settings.wrap_lines,
            wrap_width: self.settings.wrap_width,
            show_line_numbers: self.settings.show_line_numbers,
            tab_width: self.settings.tab_width,
            insert_spaces_for_tabs: self.settings.insert_spaces_for_tabs,
            highlight_current_line: self.settings.highlight_current_line,
            syntax_highlight: self.settings.syntax_highlight && !defer_syntax_on_first_frame,
            show_whitespace: self.settings.show_whitespace,
        };
        let external_editor = self.settings.external_editor_config();
        let file_filters_before_tabs = self.settings.file_filters.clone();
        CentralPanel::default().show(ctx, |ui| {
            ui.add_enabled_ui(!modal_open, |ui| {
                if let Some(entry) = self.tabs.get_mut(self.active) {
                    match &mut entry.kind {
                        Tab::Launcher(state) => {
                            launched = show_launcher(ui, state, tab_shortcuts_enabled)
                        }
                        Tab::DeferredFileDiff(_) | Tab::DeferredGitLog(_) => {}
                        Tab::FileDiff(file_tab) => {
                            let mut appearance = DiffAppearance {
                                theme: &mut self.settings.theme,
                                diff_color_strength: &mut self.settings.diff_color_strength,
                                font_family: &mut self.settings.font_family,
                                font_size: &mut self.settings.font_size,
                                wrap_lines: &mut self.settings.wrap_lines,
                                wrap_to_window: &mut self.settings.wrap_to_window,
                                wrap_width: &mut self.settings.wrap_width,
                                syntax_highlight: &mut self.settings.syntax_highlight,
                                pane_splits: &mut self.settings.diff_pane_splits,
                                font_catalog: &self.font_catalog,
                            };
                            file_tab.show(
                                ui,
                                &mut self.settings.file_diff,
                                &mut appearance,
                                &palette,
                                self.font_generation,
                                editor_view_opts,
                                &external_editor,
                                tab_shortcuts_enabled,
                            );
                            if file_tab.take_paths_rebound() && !entry.fixed_window_title {
                                entry.window_title = window_title_for_files(&file_tab.pane_paths());
                            }
                        }
                        Tab::DirDiff(dir_tab) => {
                            dir_action = dir_tab.show(
                                ui,
                                &mut self.settings.dir_diff,
                                &mut self.settings.file_filters,
                                &palette,
                                self.settings.tree_font_size,
                                &external_editor,
                                tab_shortcuts_enabled,
                            )
                        }
                        Tab::GitVcs(vcs_tab) => {
                            let was_pending = vcs_tab.has_pending_cli();
                            git_action = vcs_tab.show(
                                ui,
                                &mut self.settings.git_vcs,
                                &palette,
                                self.settings.tree_font_size,
                                &external_editor,
                                tab_shortcuts_enabled,
                            );
                            if was_pending && !vcs_tab.has_pending_cli() {
                                entry.window_title = window_title_for_dir(vcs_tab.repo_root());
                            }
                        }
                        Tab::GitLog(log_tab) => {
                            git_log_action = log_tab.show(
                                ui,
                                &palette,
                                self.settings.tree_font_size,
                                self.font_generation,
                                &mut self.settings.git_log_preview_height,
                                tab_shortcuts_enabled,
                            );
                            if log_tab.take_repo_changed() {
                                entry.window_title = window_title_for_dir(log_tab.repo_root());
                            }
                        }
                        Tab::RepoTop(repo_tab) => {
                            repo_top_action = repo_tab.show(
                                ui,
                                &palette,
                                self.settings.tree_font_size,
                                self.font_generation,
                                &mut self.settings.git_log_preview_height,
                                tab_shortcuts_enabled,
                            );
                        }
                    }
                }
            });
        });
        if !self.has_presented_first_frame {
            self.has_presented_first_frame = true;
            if defer_syntax_on_first_frame
                && matches!(
                    self.tabs.get(self.active).map(|e| &e.kind),
                    Some(Tab::FileDiff(_))
                )
            {
                ctx.request_repaint();
            }
        }
        let ui_toolbar_is_open = matches!(
            self.tabs.get(self.active).map(|e| &e.kind),
            Some(Tab::FileDiff(file_tab)) if file_tab.is_ui_toolbar_open()
        );
        if ui_toolbar_is_open {
            if !ui_toolbar_was_open {
                self.font_catalog.retry_if_failed(ctx);
            }
            self.font_catalog.ensure_scan_started(ctx);
        }
        let patterns_after_tabs = active_file_filter_patterns(&self.settings.file_filters);
        if patterns_after_tabs != active_file_filter_patterns(&file_filters_before_tabs) {
            self.applied_file_filter_patterns =
                patterns_after_tabs.into_iter().map(str::to_owned).collect();
            let filters = self.settings.file_filters.clone();
            for (idx, entry) in self.tabs.iter_mut().enumerate() {
                if idx != self.active {
                    if let Tab::DirDiff(dir_tab) = &mut entry.kind {
                        dir_tab.set_file_filters(ctx, &filters);
                    }
                }
            }
        }

        let ws_before_dialog = self.settings.file_diff.ignore_whitespace;
        let dialog_status = if !modal_open {
            let status = self.settings_dialog.show(
                ctx,
                &mut self.settings,
                &palette,
                &self.font_catalog,
                &mut self.update_manager,
            );
            if settings_was_open && !self.settings_dialog.open {
                self.focus_active_file_tab();
            }
            status
        } else {
            SettingsDialogStatus::default()
        };
        if self.settings.file_diff.ignore_whitespace != ws_before_dialog {
            let mode = self.settings.file_diff.ignore_whitespace;
            for entry in &mut self.tabs {
                if let Tab::FileDiff(file_tab) = &mut entry.kind {
                    file_tab.set_whitespace_mode(mode);
                }
            }
        }
        if !dialog_status.defer_text_filters {
            let current_text_patterns = active_text_filter_patterns(&self.settings.text_filters);
            if self.settings.trim_blank_lines != self.applied_trim_blank_lines
                || !patterns_eq(&current_text_patterns, &self.applied_text_filter_patterns)
            {
                self.applied_trim_blank_lines = self.settings.trim_blank_lines;
                self.applied_text_filter_patterns =
                    current_text_patterns.into_iter().map(str::to_owned).collect();
                let trim = self.settings.trim_blank_lines;
                let filters = self.settings.text_filters.clone();
                for entry in &mut self.tabs {
                    if let Tab::FileDiff(file_tab) = &mut entry.kind {
                        file_tab.set_text_filter_options(trim, filters.clone());
                    }
                }
            }
        }
        if !dialog_status.defer_file_filters {
            let current_file_patterns = active_file_filter_patterns(&self.settings.file_filters);
            if !patterns_eq(&current_file_patterns, &self.applied_file_filter_patterns) {
                self.applied_file_filter_patterns =
                    current_file_patterns.into_iter().map(str::to_owned).collect();
                let filters = self.settings.file_filters.clone();
                for entry in &mut self.tabs {
                    if let Tab::DirDiff(dir_tab) = &mut entry.kind {
                        dir_tab.set_file_filters(ctx, &filters);
                    }
                }
            }
        }
        if !dialog_status.defer_filetype_mappings
            && self.settings.filetype_mappings != self.applied_filetype_mappings
        {
            self.applied_filetype_mappings = self.settings.filetype_mappings.clone();
            let mappings = self.settings.filetype_mappings.clone();
            for entry in &mut self.tabs {
                if let Tab::FileDiff(file_tab) = &mut entry.kind {
                    file_tab.set_filetype_mappings(&mappings);
                }
            }
            // Refresh open diff views immediately because set_filetype_mappings runs synchronously
            // after CentralPanel has already rendered this frame.
            ctx.request_repaint();
        }

        if self.settings.theme != prefs_before.theme {
            self.settings.theme.apply_to_ctx(ctx);
        }
        self.sync_font_slot(ctx, FontSlot::Editor, &prefs_before.font_family);
        self.sync_font_slot(ctx, FontSlot::Tree, &prefs_before.tree_font_family);
        self.sync_font_slot(ctx, FontSlot::Ui, &prefs_before.ui_font_family);
        if self.settings.ui_font_size.to_bits() != prefs_before.ui_font_size_bits {
            apply_ui_font_size(ctx, self.settings.ui_font_size);
        }
        if self.prefs_snapshot() != prefs_before {
            self.prefs_dirty = true;
            ctx.request_repaint();
        }

        if !self.allow_close {
            if let Some(target) = launched {
                let replace_idx = self.active;
                self.open_target(ctx, target);
                if matches!(self.tabs.get(replace_idx).map(|e| &e.kind), Some(Tab::Launcher(_))) {
                    self.tabs.remove(replace_idx);
                    self.active = self.tabs.len() - 1;
                }
            }
            if let Some(batch) = dir_action {
                let activate = !batch.background && batch.items.len() == 1;
                for action in batch.items {
                    self.open_dir_action_with_activation(ctx, action, activate);
                }
            }
            if let Some(batch) = git_action {
                let activate = !batch.background && batch.items.len() == 1;
                for action in batch.items {
                    self.open_git_action_with_activation(ctx, action, activate);
                }
            }
            if let Some(action) = git_log_action {
                self.open_git_log_diff(ctx, action);
            }
            if let Some(action) = repo_top_action {
                self.open_repo_top_action(ctx, action);
            }
        }

        if self.pending_close_id.is_none() && !self.pending_quit {
            if let Some(entry) = self.tabs.get_mut(self.active) {
                match &mut entry.kind {
                    Tab::FileDiff(file_tab) => file_tab.show_modal(ctx, &palette),
                    Tab::DirDiff(dir_tab) => dir_tab.show_modal(ctx, &palette),
                    Tab::GitVcs(vcs_tab) => vcs_tab.show_modal(ctx, &palette),
                    Tab::GitLog(log_tab) => {
                        let amend_editor_cfg = AmendEditorConfig {
                            font_size: self.settings.font_size,
                            font_generation: self.font_generation,
                            view_opts: editor_view_opts,
                            wrap_to_window: self.settings.wrap_to_window,
                        };
                        log_tab.show_modal(
                            ctx,
                            &palette,
                            self.settings.tree_font_size,
                            amend_editor_cfg,
                            &external_editor,
                        );
                        if log_tab.take_repo_changed() {
                            entry.window_title = window_title_for_dir(log_tab.repo_root());
                        }
                    }
                    Tab::Launcher(_)
                    | Tab::DeferredFileDiff(_)
                    | Tab::DeferredGitLog(_)
                    | Tab::RepoTop(_) => {}
                }
            }
        }
        self.show_unsaved_dialog(ctx);
        if !self.allow_close && !ime_active_before && !self.has_active_ime_preedit() {
            self.handle_zoom_shortcuts(ctx);
        }
        if self.prefs_dirty && !dialog_status.defer_persist {
            self.persist_settings();
        }
        self.sync_window_title(ctx);
        if self.custom_titlebar {
            self.handle_window_resize_borders(ctx, titlebar_controls_rect);
        }
        self.dispatch_pending_alt_drag(ctx);
    }
}

impl eframe::App for ContraApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.pending_font_apply = false;
        self.poll_startup_fonts(ctx, true);
        self.preprocess_raw_input(ctx, raw_input);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update_ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.prefs_dirty || self.window_size_dirty {
            self.persist_settings();
        }
    }
}

/// Maximum time between an unfocused pointer press and the subsequent
/// `WindowFocused(true)` event to promote the press into an Alt+drag.
const UNFOCUSED_ALT_DRAG_WINDOW_SECS: f64 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AltDragButton {
    Primary,
    Secondary,
}

impl AltDragButton {
    fn from_pointer(button: egui::PointerButton) -> Option<Self> {
        match button {
            egui::PointerButton::Primary => Some(Self::Primary),
            egui::PointerButton::Secondary => Some(Self::Secondary),
            _ => None,
        }
    }

    fn to_pointer(self) -> egui::PointerButton {
        match self {
            Self::Primary => egui::PointerButton::Primary,
            Self::Secondary => egui::PointerButton::Secondary,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum AltDragRequest {
    Move,
    Resize(egui::Pos2),
}

#[derive(Clone, Copy, Debug)]
struct UnfocusedPress {
    button: AltDragButton,
    pos: egui::Pos2,
    time: Option<f64>,
}

struct AltDragFrameInput {
    modifiers: Modifiers,
    backend_focused: bool,
    time: Option<f64>,
    is_fullscreen: bool,
    is_maximized: bool,
}

struct AltDragState {
    enabled: bool,
    pending: Option<AltDragRequest>,
    /// Tracks Primary/Secondary presses swallowed by Alt+drag so a matching
    /// release event (if delivered before the compositor grab) is also stripped.
    suppressed_primary: bool,
    suppressed_secondary: bool,
    /// Tracks non-Alt pointer buttons currently held inside the root viewport.
    /// Maintained independently of `egui::PointerState` because `PointerState`
    /// keeps buttons marked down across `PointerGone` and focus loss (e.g.,
    /// after compositor grabs started by custom-titlebar or border-edge drags).
    non_alt_buttons_down: PointerButtonsDown,
    /// Last known focus state of the root window across frames.
    window_focused: bool,
    /// Records a Primary/Secondary press received while unfocused so it can be
    /// promoted to an Alt+drag if focus and `Modifiers::ALT` arrive on a
    /// subsequent frame (Wayland and X11 deliver `MouseInput` before
    /// `Focused(true)` and `ModifiersChanged` on unfocused windows).
    unfocused_press: Option<UnfocusedPress>,
}

impl Default for AltDragState {
    fn default() -> Self {
        Self {
            enabled: false,
            pending: None,
            suppressed_primary: false,
            suppressed_secondary: false,
            non_alt_buttons_down: PointerButtonsDown::default(),
            window_focused: true,
            unfocused_press: None,
        }
    }
}

struct AltDragEventContext {
    frame_modifiers: Modifiers,
    currently_focused: bool,
    final_focused: bool,
    focus_gained_with_alt: bool,
    gained_focus_this_frame: bool,
    time: Option<f64>,
    is_fullscreen: bool,
    is_maximized: bool,
    pending_request: Option<(AltDragButton, AltDragRequest)>,
    promoted_unfocused_press: Option<(AltDragButton, egui::Pos2)>,
}

impl AltDragState {
    fn suppressed_slot_mut(&mut self, button: AltDragButton) -> &mut bool {
        match button {
            AltDragButton::Primary => &mut self.suppressed_primary,
            AltDragButton::Secondary => &mut self.suppressed_secondary,
        }
    }

    fn clear_suppressed(&mut self) {
        self.suppressed_primary = false;
        self.suppressed_secondary = false;
    }

    /// Clears tracked non-Alt pointer buttons and any pending unfocused press
    /// after handing a pointer grab to the compositor (e.g., custom-titlebar
    /// move or border-edge resize), since Wayland compositors commonly omit the
    /// matching button-release event and we must not emit a duplicate drag on
    /// top of an active compositor resize/move.
    fn on_compositor_drag_started(&mut self) {
        self.non_alt_buttons_down.clear();
        self.unfocused_press = None;
    }

    fn start_alt_drag_request(
        &mut self,
        alt_button: AltDragButton,
        pos: egui::Pos2,
        frame: &mut AltDragEventContext,
    ) {
        self.non_alt_buttons_down.set(alt_button.to_pointer(), false);
        *self.suppressed_slot_mut(alt_button) = true;
        match alt_button {
            AltDragButton::Primary => {
                frame.pending_request = Some((alt_button, AltDragRequest::Move));
            }
            AltDragButton::Secondary => {
                if !frame.is_maximized {
                    frame.pending_request = Some((alt_button, AltDragRequest::Resize(pos)));
                }
            }
        }
    }

    fn filter_events(&mut self, events: &mut Vec<egui::Event>, input: AltDragFrameInput) -> bool {
        self.pending = None;

        let mut saw_focus_event = false;
        let mut saw_real_focus_gain = false;
        let mut sim_focused = self.window_focused;
        for event in events.iter() {
            if let egui::Event::WindowFocused(focused) = *event {
                saw_focus_event = true;
                if !sim_focused && focused {
                    saw_real_focus_gain = true;
                }
                sim_focused = focused;
            }
        }
        let final_focused = if saw_focus_event {
            sim_focused
        } else {
            input.backend_focused
        };
        let initial_focused = if saw_focus_event {
            self.window_focused
        } else {
            input.backend_focused
        };

        if let Some(press) = self.unfocused_press {
            let expired = match (press.time, input.time) {
                (Some(start), Some(now)) => {
                    !(0.0..=UNFOCUSED_ALT_DRAG_WINDOW_SECS).contains(&(now - start))
                }
                _ => false,
            };
            if expired || input.is_fullscreen || (!saw_focus_event && final_focused) {
                self.unfocused_press = None;
            }
        }

        let mut frame = AltDragEventContext {
            frame_modifiers: input.modifiers,
            currently_focused: initial_focused,
            final_focused,
            focus_gained_with_alt: saw_real_focus_gain
                && final_focused
                && input.modifiers.matches_exact(Modifiers::ALT),
            gained_focus_this_frame: false,
            time: input.time,
            is_fullscreen: input.is_fullscreen,
            is_maximized: input.is_maximized,
            pending_request: None,
            promoted_unfocused_press: None,
        };

        events.retain(|event| match *event {
            egui::Event::PointerGone => {
                self.clear_suppressed();
                self.non_alt_buttons_down.clear();
                self.unfocused_press = None;
                frame.pending_request = None;
                true
            }
            egui::Event::WindowFocused(false) => {
                frame.currently_focused = false;
                frame.gained_focus_this_frame = false;
                self.non_alt_buttons_down.clear();
                self.unfocused_press = None;
                frame.pending_request = None;
                true
            }
            egui::Event::WindowFocused(true) => {
                self.handle_focus_gained(&mut frame);
                true
            }
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers,
            } => self.handle_pointer_button(pos, button, pressed, modifiers, &mut frame),
            _ => true,
        });

        self.window_focused = final_focused;
        self.pending = frame.pending_request.map(|(_, request)| request);

        if let Some((button, press_pos)) = frame.promoted_unfocused_press {
            // The initial unfocused press passed through to `egui` on an earlier
            // frame; synthesize an off-screen release so `egui::PointerState::down`,
            // `potential_click_id`, and `potential_drag_id` clear cleanly without
            // triggering `clicked()` / `clicked_elsewhere()` on any widget.
            let restore_pos = events
                .iter()
                .rev()
                .find_map(|event| match *event {
                    egui::Event::PointerMoved(pos) => Some(Some(pos)),
                    egui::Event::PointerGone => Some(None),
                    _ => None,
                })
                .unwrap_or(Some(press_pos));
            let cancel_pos = egui::pos2(press_pos.x - 1.0e6, press_pos.y - 1.0e6);
            events.push(egui::Event::PointerMoved(cancel_pos));
            events.push(egui::Event::PointerButton {
                pos: cancel_pos,
                button: button.to_pointer(),
                pressed: false,
                modifiers: Modifiers::NONE,
            });
            match restore_pos {
                Some(pos) => events.push(egui::Event::PointerMoved(pos)),
                None => events.push(egui::Event::PointerGone),
            }
            return true;
        }

        false
    }

    fn handle_focus_gained(&mut self, frame: &mut AltDragEventContext) {
        let was_unfocused = !frame.currently_focused;
        frame.currently_focused = true;
        if was_unfocused {
            frame.gained_focus_this_frame = true;
        }
        let Some(press) = self.unfocused_press.take() else {
            return;
        };
        if frame.final_focused
            && !frame.is_fullscreen
            && frame.frame_modifiers.matches_exact(Modifiers::ALT)
            && !self
                .non_alt_buttons_down
                .any_other_than(press.button.to_pointer())
        {
            self.start_alt_drag_request(press.button, press.pos, frame);
            frame.promoted_unfocused_press = Some((press.button, press.pos));
        }
    }

    fn handle_pointer_button(
        &mut self,
        pos: egui::Pos2,
        button: egui::PointerButton,
        pressed: bool,
        modifiers: Modifiers,
        frame: &mut AltDragEventContext,
    ) -> bool {
        let Some(alt_button) = AltDragButton::from_pointer(button) else {
            self.non_alt_buttons_down.set(button, pressed);
            if pressed {
                self.unfocused_press = None;
            }
            return true;
        };

        if !pressed {
            if self
                .unfocused_press
                .is_some_and(|press| press.button == alt_button)
            {
                self.unfocused_press = None;
            }
            let suppressed = self.suppressed_slot_mut(alt_button);
            if *suppressed {
                *suppressed = false;
                if frame.pending_request.is_some_and(|(b, _)| b == alt_button) {
                    frame.pending_request = None;
                }
                return false;
            }
            self.non_alt_buttons_down.set(button, false);
            return true;
        }

        // On unfocused windows, `egui-winit` stamps `Modifiers::NONE` onto the
        // `PointerButton` event because `ModifiersChanged(ALT)` arrives with or
        // after `WindowFocused(true)`. Only recover `Modifiers::ALT` from
        // `RawInput::modifiers` when this press happened while unfocused or
        // immediately after an unfocused->focused transition in the same frame.
        let can_recover_alt_from_focus = frame.focus_gained_with_alt
            && (!frame.currently_focused || frame.gained_focus_this_frame);
        let alt_only = modifiers.matches_exact(Modifiers::ALT)
            || (can_recover_alt_from_focus && modifiers.is_none());

        // Do not hijack an in-progress non-Alt drag held by another button.
        // Ignore a stale down bit on `button` itself because receiving a fresh
        // press proves its prior release was missed.
        if !frame.is_fullscreen
            && !self.non_alt_buttons_down.any_other_than(button)
            && alt_only
        {
            self.unfocused_press = None;
            self.start_alt_drag_request(alt_button, pos, frame);
            return false;
        }

        // A normal press clears any stale suppression left by a compositor grab
        // that did not deliver a pointer release or leave event.
        *self.suppressed_slot_mut(alt_button) = false;
        if frame.pending_request.is_some_and(|(b, _)| b == alt_button) {
            frame.pending_request = None;
        }
        if !frame.currently_focused
            && !frame.final_focused
            && !frame.is_fullscreen
            && modifiers.is_none()
            && !self.non_alt_buttons_down.any_other_than(button)
        {
            self.unfocused_press = Some(UnfocusedPress {
                button: alt_button,
                pos,
                time: frame.time,
            });
        } else {
            self.unfocused_press = None;
        }
        self.non_alt_buttons_down.set(button, true);
        true
    }
}

#[derive(Clone, Copy, Default)]
struct PointerButtonsDown([bool; 5]);

impl PointerButtonsDown {
    fn index(button: egui::PointerButton) -> usize {
        match button {
            egui::PointerButton::Primary => 0,
            egui::PointerButton::Secondary => 1,
            egui::PointerButton::Middle => 2,
            egui::PointerButton::Extra1 => 3,
            egui::PointerButton::Extra2 => 4,
        }
    }

    fn set(&mut self, button: egui::PointerButton, down: bool) {
        self.0[Self::index(button)] = down;
    }

    fn clear(&mut self) {
        self.0 = [false; 5];
    }

    fn any_other_than(self, button: egui::PointerButton) -> bool {
        let skip = Self::index(button);
        self.0
            .into_iter()
            .enumerate()
            .any(|(idx, down)| idx != skip && down)
    }
}

fn dir_action_pane_specs(action: &DirOpenAction) -> Vec<PaneSpec> {
    let rel = action.rel_path.display().to_string();
    let make_spec = |opt: &Option<PathBuf>, root: &Option<PathBuf>, side_tag: &str| -> PaneSpec {
        let candidate = opt.clone().or_else(|| {
            root.as_deref()
                .and_then(|r| crate::dir_diff::checked_child_path(r, &action.rel_path).ok())
        });
        match candidate {
            Some(path) if std::fs::metadata(&path).is_ok_and(|m| m.file_type().is_file()) => {
                PaneSpec {
                    label: format!("{side_tag}: {rel}"),
                    path: Some(path.clone()),
                    save_path: Some(path.clone()),
                    source: PaneSource::File(path),
                    reload_source: None,
                }
            }
            Some(path) => PaneSpec {
                label: format!("{side_tag}: {rel} (absent)"),
                path: Some(path.clone()),
                save_path: Some(path.clone()),
                source: PaneSource::Empty {
                    notice: Some("File only exists on the other side.".into()),
                    read_only: true,
                },
                reload_source: Some(PaneSource::File(path)),
            },
            None => PaneSpec {
                label: format!("{side_tag}: {rel} (absent)"),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: Some("File only exists on the other side.".into()),
                    read_only: true,
                },
                reload_source: None,
            },
        }
    };
    vec![
        make_spec(&action.left, &action.left_root, "L"),
        make_spec(&action.right, &action.right_root, "R"),
    ]
}

fn surrender_focus_and_popups(ctx: &egui::Context) {
    crate::context_menu::close_any(ctx);
    ctx.memory_mut(|m| {
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
        m.close_popup();
    });
}

fn patterns_eq(current: &[&str], applied: &[String]) -> bool {
    current.len() == applied.len()
        && current
            .iter()
            .zip(applied)
            .all(|(&cur, prev)| cur == prev.as_str())
}

fn user_zoom_bounds(base_scale: f32) -> (f32, f32) {
    let min_zoom = (MIN_UI_ZOOM / base_scale).max(MIN_UI_ZOOM);
    let max_zoom = (MAX_UI_ZOOM / base_scale).min(MAX_UI_ZOOM);
    (min_zoom, max_zoom)
}

fn effective_zoom(base_scale: f32, user_zoom: f32) -> f32 {
    (base_scale * user_zoom).clamp(MIN_UI_ZOOM, MAX_UI_ZOOM)
}

fn step_user_zoom(base_scale: f32, current_user_zoom: f32, delta: f32) -> f32 {
    let (min_zoom, max_zoom) = user_zoom_bounds(base_scale);
    if (delta > 0.0 && current_user_zoom >= max_zoom)
        || (delta < 0.0 && current_user_zoom <= min_zoom)
    {
        return current_user_zoom;
    }
    let clamped_current = current_user_zoom.clamp(min_zoom, max_zoom);
    let stepped = ((clamped_current + delta) * 10.0).round() / 10.0;
    stepped.clamp(min_zoom, max_zoom)
}

