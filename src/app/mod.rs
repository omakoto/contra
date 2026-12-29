use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, CentralPanel, Key, Modifiers, Window};

use crate::diff_view::{DiffAppearance, FileDiffTab, PaneSource, PaneSpec, PrefetchedFileLoad};
use crate::dir_view::{DirDiffTab, DirOpenAction};
use crate::editor_pane::EditorViewOptions;
use crate::external_editor::ExternalEditorConfig;
use crate::filters::{
    active_file_filter_patterns, active_text_filter_patterns, FileFilterRule, TextFilterRule,
};
use crate::fonts::{
    apply_ui_font_size, FontCatalogState, FontSlot, FontSlotLoadResult, FontState, StartupFontEvent,
};
use crate::git_log_view::{AmendEditorConfig, GitLogAction, GitLogOpenDiff, GitLogTab};
use crate::git_vcs::{spawn_deferred_git_diff_scan, GitDiffCliSpec, GitDiffRequest};
use crate::markdown_view::{MarkdownCache, MarkdownViewTab};
use crate::repo_view::{RepoTopOpenAction, RepoTopTab};
use crate::self_update::UpdateManager;
use crate::settings::{
    sanitize_ui_zoom, sanitize_wheel_scroll_speed, DirDiffSettings, FileDiffSettings,
    GitVcsSettings, LoadedSettings, Settings, TabBarPosition, TextGammaSettings, DEFAULT_UI_ZOOM,
    DEFAULT_WHEEL_SCROLL_SPEED, MAX_UI_ZOOM, MIN_UI_ZOOM, MIN_WINDOW_SIZE,
};
use crate::settings_view::{SettingsDialog, SettingsDialogStatus};
use crate::shared_buf::{global_change_seq, BufferRegistry};
use crate::syntax::FiletypeMappingRule;
use crate::theme::{font_alpha_from_coverage, DiffColorStrength, Palette, ThemeId};
use crate::tree_list::TreeOpenBatch;
use crate::vcs_view::{GitOpenAction, GitVcsTab};

mod detached;
mod launch;
mod launcher;
mod tab_bar;
mod titlebar;

#[cfg(test)]
mod tests;

use detached::DetachedTab;
pub use launch::{LaunchTarget, StartupPrefetch};
use launch::{
    build_file_pane_specs, build_git_file_pane_specs, git_entry_specs, window_title_for_dir,
    window_title_for_files, PrefetchedTargetWork,
};
use launcher::{show_launcher, LauncherState};
use tab_bar::TabDrag;
#[cfg(test)]
use titlebar::TitlebarControlRects;
use titlebar::{
    alt_drag_resize_direction, apply_intercepted_border_resize, handle_system_menu_shortcut,
    handle_window_resize_borders as render_window_resize_borders,
    intercept_border_resize_raw_input, is_system_menu_open as is_titlebar_system_menu_open,
    non_primary_buttons_mask, resize_cursor_icon,
    show_custom_title_bar as render_custom_title_bar, titlebar_control_rects, titlebar_height, CustomTitlebarConfig, ResizeBorderOutcome,
    TitlebarAction, WindowShortcutOutcome,
};

const MAIN_TITLEBAR_SCOPE_ID: &str = "custom_title_bar";

#[cfg(target_os = "macos")]
pub(super) const SETTINGS_SHORTCUT_LABEL: &str = "Cmd+,";
#[cfg(not(target_os = "macos"))]
pub(super) const SETTINGS_SHORTCUT_LABEL: &str = "Alt+S";
#[cfg(target_os = "macos")]
pub(super) const RESTORE_TAB_SHORTCUT_LABEL: &str = "Shift+Cmd+T";
#[cfg(not(target_os = "macos"))]
pub(super) const RESTORE_TAB_SHORTCUT_LABEL: &str = "Shift+Ctrl+T";

const MAX_CLOSED_TABS: usize = 50;

/// Scales `InputState::smooth_scroll_delta` at the start of every viewport pass
/// by the configured wheel scroll speed multiplier.
///
/// Running after `InputState::begin_pass` ensures `egui`'s own `MouseWheel`
/// zoom handling (`smooth_scroll_delta_for_zoom`) and `Point` smoothing
/// threshold (`delta.length() < 8.0`) see the unmodified input, while every
/// `ScrollArea` (including popups and detached viewports) receives scaled
/// scroll deltas.
struct WheelScrollSpeedPlugin {
    multiplier: f32,
}

impl Default for WheelScrollSpeedPlugin {
    fn default() -> Self {
        Self {
            multiplier: DEFAULT_WHEEL_SCROLL_SPEED,
        }
    }
}

impl egui::Plugin for WheelScrollSpeedPlugin {
    fn debug_name(&self) -> &'static str {
        "contra::wheel_scroll_speed"
    }

    fn on_begin_pass(&mut self, ctx: &egui::Context) {
        let multiplier = self.multiplier;
        if (multiplier - 1.0).abs() > f32::EPSILON {
            ctx.input_mut(|i| {
                i.smooth_scroll_delta *= multiplier;
            });
        }
    }
}

fn apply_wheel_scroll_speed(ctx: &egui::Context, speed: f32) {
    let multiplier = sanitize_wheel_scroll_speed(speed);
    let plugin = ctx.plugin_or_default::<WheelScrollSpeedPlugin>();
    plugin.lock().multiplier = multiplier;
}

pub(super) struct TabEntry {
    id: u64,
    kind: Tab,
    window_title: String,
    /// When `true`, `window_title` is pinned to a Git repository root and is not
    /// recomputed from individual pane paths after Save As.
    fixed_window_title: bool,
}

enum ClosedTabKind {
    FileDiff {
        title: String,
        specs: Vec<PaneSpec>,
    },
    DeferredFileDiff(DeferredFileDiff),
    DirDiff {
        left: PathBuf,
        right: PathBuf,
    },
    GitVcs {
        request: GitDiffRequest,
        title: String,
    },
    GitVcsDeferred(GitDiffCliSpec),
    GitLog {
        repo_root: PathBuf,
        subdir: Option<PathBuf>,
        title: String,
    },
    DeferredGitLog(DeferredGitLog),
    RepoTop {
        repo_top: PathBuf,
    },
    MarkdownView {
        path: PathBuf,
    },
}

struct ClosedTab {
    id: u64,
    window_title: String,
    fixed_window_title: bool,
    kind: ClosedTabKind,
}

impl ClosedTab {
    fn from_entry(entry: TabEntry) -> Option<Self> {
        let kind = match entry.kind {
            Tab::Launcher(_) => return None,
            Tab::FileDiff(tab) => {
                let (title, specs) = tab.restore_spec();
                ClosedTabKind::FileDiff { title, specs }
            }
            Tab::DeferredFileDiff(deferred) => ClosedTabKind::DeferredFileDiff(deferred),
            Tab::DirDiff(tab) => {
                let (left, right) = tab.roots();
                ClosedTabKind::DirDiff {
                    left: left.to_path_buf(),
                    right: right.to_path_buf(),
                }
            }
            Tab::GitVcs(tab) => match tab.pending_cli() {
                Some(spec) => ClosedTabKind::GitVcsDeferred(spec.clone()),
                None => ClosedTabKind::GitVcs {
                    request: tab.request().clone(),
                    title: tab.title().to_owned(),
                },
            },
            Tab::GitLog(tab) => ClosedTabKind::GitLog {
                repo_root: tab.repo_root().to_path_buf(),
                subdir: tab.subdir().map(Path::to_path_buf),
                title: tab.title().to_owned(),
            },
            Tab::DeferredGitLog(deferred) => ClosedTabKind::DeferredGitLog(deferred),
            Tab::RepoTop(tab) => ClosedTabKind::RepoTop {
                repo_top: tab.repo_top().to_path_buf(),
            },
            Tab::MarkdownView(tab) => ClosedTabKind::MarkdownView {
                path: tab.path().to_path_buf(),
            },
        };
        Some(Self {
            id: entry.id,
            window_title: entry.window_title,
            fixed_window_title: entry.fixed_window_title,
            kind,
        })
    }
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
    MarkdownView(Box<MarkdownViewTab>),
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
            Self::MarkdownView(tab) => tab.title().to_owned(),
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

    fn has_modal_open(&self) -> bool {
        match self {
            Self::FileDiff(file_tab) => file_tab.has_modal_open(),
            Self::DirDiff(dir_tab) => dir_tab.has_modal_open(),
            Self::GitVcs(vcs_tab) => vcs_tab.has_modal_open(),
            Self::GitLog(log_tab) => log_tab.has_modal_open(),
            Self::MarkdownView(md_tab) => md_tab.has_modal_open(),
            Self::Launcher(_)
            | Self::DeferredFileDiff(_)
            | Self::DeferredGitLog(_)
            | Self::RepoTop(_) => false,
        }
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

#[derive(Default)]
struct TabFrameActions {
    launched: Option<LaunchTarget>,
    dir_action: Option<TreeOpenBatch<DirOpenAction>>,
    git_action: Option<TreeOpenBatch<GitOpenAction>>,
    git_log_action: Option<GitLogOpenDiff>,
    repo_top_action: Option<RepoTopOpenAction>,
    open_markdown: Option<PathBuf>,
    detached_dirty_docs: Vec<u64>,
}

impl TabFrameActions {
    fn has_any(&self) -> bool {
        self.launched.is_some()
            || self.dir_action.is_some()
            || self.git_action.is_some()
            || self.git_log_action.is_some()
            || self.repo_top_action.is_some()
            || self.open_markdown.is_some()
            || !self.detached_dirty_docs.is_empty()
    }
}

struct TabRenderContext<'a> {
    settings: &'a mut Settings,
    font_catalog: &'a FontCatalogState,
    palette: &'a Palette,
    font_generation: u64,
    editor_view_opts: EditorViewOptions,
    external_editor: &'a ExternalEditorConfig,
}

fn render_tab_entry(
    ui: &mut egui::Ui,
    entry: &mut TabEntry,
    render: &mut TabRenderContext<'_>,
    markdown_cache: &mut MarkdownCache,
    shortcuts_enabled: bool,
) -> TabFrameActions {
    let mut actions = TabFrameActions::default();
    match &mut entry.kind {
        Tab::Launcher(state) => {
            actions.launched = show_launcher(
                ui,
                state,
                &mut render.settings.recent_git_repo_dirs,
                shortcuts_enabled,
            );
        }
        Tab::DeferredFileDiff(_) | Tab::DeferredGitLog(_) => {}
        Tab::FileDiff(file_tab) => {
            let mut appearance = DiffAppearance {
                theme: &mut render.settings.theme,
                diff_color_strength: &mut render.settings.diff_color_strength,
                font_family: &mut render.settings.font_family,
                font_size: &mut render.settings.font_size,
                wrap_lines: &mut render.settings.wrap_lines,
                wrap_to_window: &mut render.settings.wrap_to_window,
                wrap_width: &mut render.settings.wrap_width,
                syntax_highlight: &mut render.settings.syntax_highlight,
                pane_splits: &mut render.settings.diff_pane_splits,
                font_catalog: render.font_catalog,
                markdown_cache,
            };
            file_tab.show(
                ui,
                &mut render.settings.file_diff,
                &mut appearance,
                render.palette,
                render.font_generation,
                render.editor_view_opts,
                render.external_editor,
                shortcuts_enabled,
            );
            if file_tab.take_paths_rebound() && !entry.fixed_window_title {
                entry.window_title = window_title_for_files(&file_tab.pane_paths());
            }
            actions.detached_dirty_docs = file_tab.take_detached_dirty_docs();
        }
        Tab::DirDiff(dir_tab) => {
            actions.dir_action = dir_tab.show(
                ui,
                &mut render.settings.dir_diff,
                &mut render.settings.file_filters,
                render.palette,
                render.settings.tree_font_size,
                render.external_editor,
                shortcuts_enabled,
            );
            actions.open_markdown = dir_tab.take_open_markdown();
        }
        Tab::GitVcs(vcs_tab) => {
            let was_pending = vcs_tab.has_pending_cli();
            actions.git_action = vcs_tab.show(
                ui,
                &mut render.settings.git_vcs,
                render.palette,
                render.settings.tree_font_size,
                render.external_editor,
                shortcuts_enabled,
            );
            if was_pending && !vcs_tab.has_pending_cli() {
                entry.window_title = window_title_for_dir(vcs_tab.repo_root());
                render.settings.record_recent_git_repo_dir(vcs_tab.repo_root());
            }
            actions.open_markdown = vcs_tab.take_open_markdown();
        }
        Tab::GitLog(log_tab) => {
            match log_tab.show(
                ui,
                render.palette,
                render.settings.tree_font_size,
                render.font_generation,
                &mut render.settings.git_log_preview_height,
                shortcuts_enabled,
            ) {
                Some(GitLogAction::OpenDiff(diff)) => {
                    actions.git_log_action = Some(diff);
                }
                Some(GitLogAction::OpenRepoTop(repo_top)) => {
                    render.settings.record_recent_git_repo_dir(&repo_top);
                    let tab = RepoTopTab::new(
                        ui.ctx(),
                        entry.id,
                        repo_top.clone(),
                        render.settings.repo_frequently_modified_dirs.clone(),
                    );
                    entry.kind = Tab::RepoTop(Box::new(tab));
                    entry.window_title = window_title_for_dir(&repo_top);
                    entry.fixed_window_title = true;
                    surrender_focus_and_popups(ui.ctx());
                    ui.ctx().request_repaint();
                }
                None => {
                    if log_tab.take_repo_changed() {
                        entry.window_title = window_title_for_dir(log_tab.repo_root());
                    }
                }
            }
        }
        Tab::RepoTop(repo_tab) => {
            actions.repo_top_action = repo_tab.show(
                ui,
                render.palette,
                render.settings.tree_font_size,
                render.font_generation,
                &mut render.settings.git_log_preview_height,
                &render.settings.repo_frequently_modified_dirs,
                shortcuts_enabled,
            );
        }
        Tab::MarkdownView(md_tab) => {
            md_tab.show(
                ui,
                markdown_cache,
                render.palette,
                render.external_editor,
                shortcuts_enabled,
            );
        }
    }
    actions
}

fn render_tab_entry_modal(
    ctx: &egui::Context,
    entry: &mut TabEntry,
    render: &TabRenderContext<'_>,
) {
    match &mut entry.kind {
        Tab::FileDiff(file_tab) => file_tab.show_modal(ctx, render.palette),
        Tab::DirDiff(dir_tab) => dir_tab.show_modal(ctx, render.palette),
        Tab::GitVcs(vcs_tab) => vcs_tab.show_modal(ctx, render.palette),
        Tab::GitLog(log_tab) => {
            let amend_editor_cfg = AmendEditorConfig {
                font_size: render.settings.font_size,
                font_generation: render.font_generation,
                view_opts: render.editor_view_opts,
                wrap_to_window: render.settings.wrap_to_window,
            };
            log_tab.show_modal(
                ctx,
                render.palette,
                render.settings.tree_font_size,
                amend_editor_cfg,
                render.external_editor,
            );
            if log_tab.take_repo_changed() {
                entry.window_title = window_title_for_dir(log_tab.repo_root());
            }
        }
        Tab::MarkdownView(md_tab) => md_tab.show_modal(ctx, render.palette),
        Tab::Launcher(_)
        | Tab::DeferredFileDiff(_)
        | Tab::DeferredGitLog(_)
        | Tab::RepoTop(_) => {}
    }
}

fn poll_tab_entry_mutation(ctx: &egui::Context, entry: &mut TabEntry) {
    match &mut entry.kind {
        Tab::DirDiff(dir_tab) => dir_tab.poll_action(ctx),
        Tab::GitLog(log_tab) => log_tab.poll_mutation(ctx),
        Tab::GitVcs(vcs_tab) => vcs_tab.poll_action(ctx),
        _ => {}
    }
}

#[derive(PartialEq, Eq)]
struct PrefsSnapshot {
    theme: ThemeId,
    diff_color_strength: DiffColorStrength,
    text_gamma_bits: [u32; 4],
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
    repo_frequently_modified_dirs: Vec<String>,
    recent_git_repo_dirs: Vec<String>,
    check_for_updates: bool,
    tab_bar_position: TabBarPosition,
    wheel_scroll_speed_bits: u32,
    file_diff: FileDiffSettings,
    dir_diff: DirDiffSettings,
    git_vcs: GitVcsSettings,
    ui_zoom_bits: u32,
    git_log_preview_height_bits: u32,
    diff_pane_splits_bits: [u32; 3],
}

pub(super) const BASE_WINDOW_TITLE: &str = "contra";
const USER_ZOOM_STEP: f32 = 0.1;
const STARTUP_FONT_WAIT_TIMEOUT: Duration = Duration::from_secs(3);
const PERSIST_DEBOUNCE: Duration = Duration::from_millis(300);

pub struct ContraApp {
    next_id: u64,
    tabs: Vec<TabEntry>,
    active: usize,
    detached: Vec<DetachedTab>,
    /// LIFO stack of recently closed non-launcher tabs for "Restore closed tab".
    closed_tabs: Vec<ClosedTab>,
    /// Unified left-to-right ordering of every tracked tab (attached in `tabs`,
    /// detached in `detached`, and restorable in `closed_tabs`), used to insert
    /// reattached and restored tabs at their remembered position after
    /// insertions, removals, and reorders.
    tab_order: Vec<u64>,
    next_detached_viewport_seq: u64,
    /// Active tab id, index, and orientation the tab bar last rendered, used to
    /// scroll the active tab into view when any of them changes (including
    /// keyboard tab reordering).
    last_tab_bar_state: Option<(u64, usize, TabBarPosition)>,
    tab_drag: Option<TabDrag>,
    open_tab_menu_id: Option<egui::Id>,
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
    markdown_cache: MarkdownCache,
    buffer_registry: BufferRegistry,
    startup_fonts_rx: Option<Receiver<StartupFontEvent>>,
    awaiting_startup_fonts: bool,
    startup_font_wait_started: Instant,
    pending_font_apply: bool,
    font_slot_tx: Sender<FontSlotLoadResult>,
    font_slot_rx: Receiver<FontSlotLoadResult>,
    font_slot_req_ids: [u64; 3],
    /// Last committed family for each slot while an asynchronous load is in
    /// flight, restored if the pending load fails.
    font_slot_pending_prev: [Option<Option<String>>; 3],
    font_generation: u64,
    base_scale: f32,
    last_zoom_factor: f32,
    prefs_dirty: bool,
    prefs_persist_at: Option<Instant>,
    window_size_dirty: bool,
    /// Set while the vertical tab bar has been resized but not yet saved.
    tab_bar_width_dirty: bool,
    pending_close_id: Option<u64>,
    pending_quit: bool,
    allow_close: bool,
    is_fullscreen: bool,
    is_maximized: bool,
    custom_titlebar: bool,
    alt_drag: AltDragState,
    pending_ctrl_tab_delta: isize,
    pending_border_resize: Option<egui::viewport::ResizeDirection>,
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
        #[cfg(test)]
        assert!(
            loaded.load_failed,
            "tests must set LoadedSettings::load_failed = true so ContraApp cannot \
             persist to the user's real settings file"
        );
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
        apply_wheel_scroll_speed(ctx, loaded.settings.wheel_scroll_speed);
        let initial_dark = loaded.settings.theme.is_dark();
        loaded.settings.theme.apply_to_ctx_with_gamma(
            ctx,
            loaded.settings.text_gamma.color_gamma(initial_dark),
            loaded.settings.text_gamma.font_coverage_gamma(initial_dark),
        );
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
        let (font_slot_tx, font_slot_rx) = mpsc::channel();
        let mut app = Self {
            next_id: 1,
            tabs: Vec::new(),
            active: 0,
            detached: Vec::new(),
            closed_tabs: Vec::new(),
            tab_order: Vec::new(),
            next_detached_viewport_seq: 1,
            last_tab_bar_state: None,
            tab_drag: None,
            open_tab_menu_id: None,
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
            markdown_cache: MarkdownCache::default(),
            buffer_registry: BufferRegistry::new(),
            startup_fonts_rx: prefetch.fonts,
            awaiting_startup_fonts,
            startup_font_wait_started: Instant::now(),
            pending_font_apply: false,
            font_slot_tx,
            font_slot_rx,
            font_slot_req_ids: [0; 3],
            font_slot_pending_prev: [None, None, None],
            font_generation: 0,
            base_scale,
            last_zoom_factor: initial_zoom,
            prefs_dirty: false,
            prefs_persist_at: None,
            window_size_dirty: false,
            tab_bar_width_dirty: false,
            pending_close_id: None,
            pending_quit: false,
            allow_close: false,
            is_fullscreen: false,
            is_maximized: false,
            custom_titlebar: false,
            alt_drag: AltDragState::default(),
            pending_ctrl_tab_delta: 0,
            pending_border_resize: None,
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
            text_gamma_bits: self.settings.text_gamma.to_bits(),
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
            repo_frequently_modified_dirs: self.settings.repo_frequently_modified_dirs.clone(),
            recent_git_repo_dirs: self.settings.recent_git_repo_dirs.clone(),
            check_for_updates: self.settings.check_for_updates,
            tab_bar_position: self.settings.tab_bar_position,
            wheel_scroll_speed_bits: self.settings.wheel_scroll_speed.to_bits(),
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
                buffer_registry: self.buffer_registry.clone(),
            },
        )
    }

    fn is_waiting_for_startup_fonts(&self) -> bool {
        self.awaiting_startup_fonts || self.pending_font_apply
    }

    fn poll_startup_fonts(&mut self, ctx: &egui::Context, before_begin_pass: bool) {
        let was_awaiting = self.awaiting_startup_fonts;
        let mut changed = false;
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
                            if self.font_slot_req_ids[slot.index()] != 0
                                || self.settings.font_family(slot).as_deref()
                                    != Some(requested_family.as_str())
                            {
                                continue;
                            }
                            match result {
                                Ok(face) => {
                                    self.font_state.set_slot_face(slot, Some(face));
                                    self.settings_dialog.set_font_error(slot, None);
                                    changed = true;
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
        // Bound the initial text-suppression hold so slow font discovery cannot
        // leave the window blank indefinitely; late startup slot events still apply.
        if self.awaiting_startup_fonts {
            let elapsed = self.startup_font_wait_started.elapsed();
            if elapsed >= STARTUP_FONT_WAIT_TIMEOUT {
                self.awaiting_startup_fonts = false;
            } else if !before_begin_pass {
                ctx.request_repaint_after(STARTUP_FONT_WAIT_TIMEOUT - elapsed);
            }
        }
        if changed {
            self.font_state.install(ctx);
            self.font_generation = self.font_generation.wrapping_add(1);
            if was_awaiting && !before_begin_pass {
                // `ctx.set_fonts` takes effect on the next `begin_pass`, so hold text
                // rendering until the following pass uses the newly installed font atlas.
                self.pending_font_apply = true;
            }
        }
        if changed || had_error || (was_awaiting && !self.awaiting_startup_fonts) {
            ctx.request_repaint();
        }
    }

    fn poll_font_slot_loads(&mut self, ctx: &egui::Context) {
        let mut changed = false;
        let mut had_error = false;
        while let Ok(msg) = self.font_slot_rx.try_recv() {
            let idx = msg.slot.index();
            if msg.request_id != self.font_slot_req_ids[idx]
                || self.settings.font_family(msg.slot) != &msg.family
            {
                continue;
            }
            match msg.result {
                Ok(face) => {
                    self.font_slot_pending_prev[idx] = None;
                    self.font_state.set_slot_face(msg.slot, face);
                    self.clear_font_slot_error(msg.slot);
                    if self.saved_settings.font_family(msg.slot)
                        != self.settings.font_family(msg.slot)
                    {
                        self.prefs_dirty = true;
                    }
                    changed = true;
                }
                Err(err) => {
                    if let Some(prev) = self.font_slot_pending_prev[idx].take() {
                        *self.settings.font_family_mut(msg.slot) = prev;
                        if self.saved_settings.font_family(msg.slot)
                            != self.settings.font_family(msg.slot)
                        {
                            self.prefs_dirty = true;
                        }
                    }
                    self.report_font_slot_error(msg.slot, err);
                    had_error = true;
                }
            }
        }
        if changed {
            self.font_state.install(ctx);
            // Re-installing font definitions rebuilds egui's font atlas for every family.
            self.font_generation = self.font_generation.wrapping_add(1);
        }
        if changed || had_error {
            ctx.request_repaint();
        }
    }

    fn all_tabs(&self) -> impl Iterator<Item = &TabEntry> {
        self.tabs
            .iter()
            .chain(self.detached.iter().map(|d| &d.entry))
    }

    fn all_tabs_mut(&mut self) -> impl Iterator<Item = &mut TabEntry> {
        self.tabs
            .iter_mut()
            .chain(self.detached.iter_mut().map(|d| &mut d.entry))
    }

    fn any_visible_file_toolbar_open(&self) -> bool {
        let active_open = matches!(
            self.tabs.get(self.active).map(|e| &e.kind),
            Some(Tab::FileDiff(file_tab)) if file_tab.is_ui_toolbar_open()
        );
        active_open
            || self.detached.iter().any(|d| {
                matches!(&d.entry.kind, Tab::FileDiff(file_tab) if file_tab.is_ui_toolbar_open())
            })
    }

    fn clear_font_slot_error(&mut self, slot: FontSlot) {
        if slot == FontSlot::Editor {
            if let Some(prev_err) = self.settings_dialog.font_error(slot).map(str::to_owned) {
                for entry in self.all_tabs_mut() {
                    if let Tab::FileDiff(file_tab) = &mut entry.kind {
                        file_tab.clear_status_message_if(&prev_err);
                    }
                }
            }
        }
        self.settings_dialog.set_font_error(slot, None);
    }

    fn report_font_slot_error(&mut self, slot: FontSlot, err: String) {
        if slot == FontSlot::Editor {
            if let Some(entry) = self.tabs.get_mut(self.active) {
                if let Tab::FileDiff(file_tab) = &mut entry.kind {
                    file_tab.set_status_message(err.clone());
                }
            }
            for detached in &mut self.detached {
                if let Tab::FileDiff(file_tab) = &mut detached.entry.kind {
                    if file_tab.is_ui_toolbar_open() {
                        file_tab.set_status_message(err.clone());
                    }
                }
            }
        }
        self.settings_dialog.set_font_error(slot, Some(err));
    }

    fn sync_font_slot(&mut self, ctx: &egui::Context, slot: FontSlot, previous: &Option<String>) {
        let current = self.settings.font_family(slot).clone();
        if current == *previous {
            return;
        }
        let idx = slot.index();
        self.font_slot_req_ids[idx] = self.font_slot_req_ids[idx].wrapping_add(1);
        let request_id = self.font_slot_req_ids[idx];
        if current.is_none() {
            self.font_slot_pending_prev[idx] = None;
            self.font_state.set_slot_face(slot, None);
            self.font_state.install(ctx);
            // Re-installing font definitions rebuilds egui's font atlas for every family.
            self.font_generation = self.font_generation.wrapping_add(1);
            self.clear_font_slot_error(slot);
            return;
        }
        // Keep the last committed family until the active request completes so a
        // failed load reverts cleanly even after back-to-back font changes.
        self.font_slot_pending_prev[idx].get_or_insert_with(|| previous.clone());
        let known_fonts = self.font_catalog.fonts_for(slot).map(ToOwned::to_owned);
        crate::fonts::spawn_font_slot_load(
            slot,
            request_id,
            current,
            known_fonts,
            crate::RepaintNotifier::from_ctx(ctx.clone()),
            self.font_slot_tx.clone(),
        );
    }

    fn persist_settings(&mut self) {
        self.prefs_dirty = false;
        self.prefs_persist_at = None;
        if self.settings_read_only {
            return;
        }
        // Keep unvalidated in-flight font selections out of `settings.json` until
        // their background load succeeds; `poll_font_slot_loads` re-marks dirty once
        // the slot commits.
        let mut to_save = self.settings.clone();
        for slot in FontSlot::ALL {
            if let Some(prev) = &self.font_slot_pending_prev[slot.index()] {
                *to_save.font_family_mut(slot) = prev.clone();
            }
        }
        match to_save.save_merged(&self.saved_settings) {
            Ok(()) => {
                self.saved_settings = to_save;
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
            let rect = vp.inner_rect.unwrap_or_else(|| i.content_rect());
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

    fn record_recent_git_repo_dir(&mut self, dir: &Path) {
        if self.settings.record_recent_git_repo_dir(dir) {
            self.prefs_dirty = true;
        }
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
        self.tab_order.push(id);
        if activate {
            self.active = self.tabs.len() - 1;
        }
        self.debug_assert_tab_order_invariant();
    }

    fn remove_closed_tab(&mut self, index: usize) {
        let removed = self.tabs.remove(index);
        self.record_closed_tab(removed);
        self.debug_assert_tab_order_invariant();
    }

    fn record_closed_tab(&mut self, entry: TabEntry) {
        let tab_id = entry.id;
        let Some(closed) = ClosedTab::from_entry(entry) else {
            self.remove_from_tab_order(tab_id);
            return;
        };
        self.closed_tabs.push(closed);
        while self.closed_tabs.len() > MAX_CLOSED_TABS {
            let evicted = self.closed_tabs.remove(0);
            self.remove_from_tab_order(evicted.id);
        }
    }

    fn replace_in_tab_order(&mut self, old_id: u64, new_id: u64) {
        if let Some(slot) = self.tab_order.iter_mut().find(|id| **id == old_id) {
            *slot = new_id;
        } else {
            self.tab_order.push(new_id);
        }
    }

    fn rebuild_closed_tab(&self, ctx: &egui::Context, id: u64, kind: ClosedTabKind) -> Tab {
        match kind {
            ClosedTabKind::FileDiff { title, specs } => {
                Tab::FileDiff(Box::new(self.new_file_diff_tab(ctx, id, title, specs)))
            }
            ClosedTabKind::DeferredFileDiff(deferred) => Tab::DeferredFileDiff(deferred),
            ClosedTabKind::DirDiff { left, right } => Tab::DirDiff(Box::new(DirDiffTab::new(
                ctx,
                id,
                left,
                right,
                &self.settings.dir_diff,
                &self.settings.file_filters,
            ))),
            ClosedTabKind::GitVcs { request, title } => Tab::GitVcs(Box::new(
                GitVcsTab::new(ctx, id, request, &self.settings.git_vcs).with_custom_title(title),
            )),
            ClosedTabKind::GitVcsDeferred(spec) => {
                let placeholder = spec.placeholder_request();
                let handle = spawn_deferred_git_diff_scan(
                    crate::RepaintNotifier::from_ctx(ctx.clone()),
                    spec.clone(),
                );
                Tab::GitVcs(Box::new(GitVcsTab::new_with_scan(
                    id,
                    placeholder,
                    Some(spec),
                    handle,
                    &self.settings.git_vcs,
                )))
            }
            ClosedTabKind::GitLog {
                repo_root,
                subdir,
                title,
            } => Tab::GitLog(Box::new(
                GitLogTab::new(ctx, id, repo_root, subdir).with_custom_title(title),
            )),
            ClosedTabKind::DeferredGitLog(deferred) => Tab::DeferredGitLog(deferred),
            ClosedTabKind::RepoTop { repo_top } => Tab::RepoTop(Box::new(RepoTopTab::new(
                ctx,
                id,
                repo_top,
                self.settings.repo_frequently_modified_dirs.clone(),
            ))),
            ClosedTabKind::MarkdownView { path } => Tab::MarkdownView(Box::new(
                MarkdownViewTab::new_with_registry(ctx, id, path, self.buffer_registry.clone()),
            )),
        }
    }

    /// Reopens the most recently closed non-launcher tab at its remembered
    /// position in the tab strip. Returns `true` when a tab was restored.
    pub(super) fn restore_closed_tab(&mut self, ctx: &egui::Context, activate: bool) -> bool {
        let Some(closed) = self.closed_tabs.pop() else {
            return false;
        };
        if activate {
            surrender_focus_and_popups(ctx);
            if self.tab_drag.take().is_some() {
                ctx.stop_dragging();
            }
        }
        let old_id = closed.id;
        let new_id = self.alloc_id();
        let insert_idx = self.reattach_insert_index(old_id);
        let kind = self.rebuild_closed_tab(ctx, new_id, closed.kind);
        self.tabs.insert(
            insert_idx,
            TabEntry {
                id: new_id,
                kind,
                window_title: closed.window_title,
                fixed_window_title: closed.fixed_window_title,
            },
        );
        self.replace_in_tab_order(old_id, new_id);
        if activate {
            self.active = insert_idx;
            self.activate_current_tab(ctx);
        } else if insert_idx <= self.active && self.tabs.len() > 1 {
            self.active += 1;
        }
        self.debug_assert_tab_order_invariant();
        ctx.request_repaint();
        true
    }

    pub(super) fn remove_from_tab_order(&mut self, tab_id: u64) {
        self.tab_order.retain(|&id| id != tab_id);
    }

    /// Computes the index in `self.tabs` where a detached or closed tab should
    /// be reinserted so it returns to its remembered position relative to the
    /// currently attached tabs.
    pub(super) fn reattach_insert_index(&self, tab_id: u64) -> usize {
        let mut insert_idx = 0;
        for &id in &self.tab_order {
            if id == tab_id {
                return insert_idx;
            }
            if self.tabs.get(insert_idx).is_some_and(|t| t.id == id) {
                insert_idx += 1;
            }
        }
        self.tabs.len()
    }

    /// Updates `tab_order` when an attached tab is moved before or after
    /// `anchor_id`, preserving the relative positions of detached and closed tabs.
    pub(super) fn move_tab_in_order(&mut self, moved_id: u64, anchor_id: u64, insert_after: bool) {
        let Some(from_pos) = self.tab_order.iter().position(|&id| id == moved_id) else {
            return;
        };
        self.tab_order.remove(from_pos);
        if let Some(anchor_pos) = self.tab_order.iter().position(|&id| id == anchor_id) {
            let insert_pos = if insert_after {
                anchor_pos + 1
            } else {
                anchor_pos
            };
            self.tab_order.insert(insert_pos, moved_id);
        } else {
            self.tab_order.push(moved_id);
        }
    }

    #[cfg(debug_assertions)]
    pub(super) fn debug_assert_tab_order_invariant(&self) {
        debug_assert_eq!(
            self.tab_order.len(),
            self.tabs.len() + self.detached.len() + self.closed_tabs.len(),
            "tab_order length must match attached + detached + closed tabs"
        );
        let mut attached_idx = 0;
        for &id in &self.tab_order {
            if self.tabs.get(attached_idx).is_some_and(|t| t.id == id) {
                attached_idx += 1;
            } else {
                debug_assert!(
                    self.detached.iter().any(|d| d.entry.id == id)
                        || self.closed_tabs.iter().any(|c| c.id == id),
                    "every non-attached tab_order id must belong to a detached or closed tab"
                );
            }
        }
        debug_assert_eq!(
            attached_idx,
            self.tabs.len(),
            "attached tabs must appear in tab_order in the same order as self.tabs"
        );
        debug_assert!(
            self.detached
                .iter()
                .all(|d| self.tab_order.contains(&d.entry.id)),
            "every detached tab must appear in tab_order"
        );
        debug_assert!(
            self.closed_tabs
                .iter()
                .all(|c| self.tab_order.contains(&c.id)),
            "every closed tab must appear in tab_order"
        );
    }

    #[cfg(not(debug_assertions))]
    pub(super) fn debug_assert_tab_order_invariant(&self) {}

    /// Converts a deferred background tab (`FileDiff` or `GitLog`) into its live
    /// tab, deferring all file/Git I/O and worker thread creation until needed.
    fn materialize_tab_entry(&self, ctx: &egui::Context, entry: &mut TabEntry) {
        if !matches!(
            entry.kind,
            Tab::DeferredFileDiff(_) | Tab::DeferredGitLog(_)
        ) {
            return;
        }
        let id = entry.id;
        let prev = std::mem::replace(&mut entry.kind, Tab::Launcher(LauncherState::default()));
        entry.kind = match prev {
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

    fn materialize_active_tab(&mut self, ctx: &egui::Context) {
        let is_deferred = matches!(
            self.tabs.get(self.active).map(|e| &e.kind),
            Some(Tab::DeferredFileDiff(_) | Tab::DeferredGitLog(_))
        );
        if !is_deferred {
            return;
        }
        let mut entry = std::mem::replace(
            &mut self.tabs[self.active],
            TabEntry {
                id: 0,
                kind: Tab::Launcher(LauncherState::default()),
                window_title: String::new(),
                fixed_window_title: true,
            },
        );
        self.materialize_tab_entry(ctx, &mut entry);
        self.tabs[self.active] = entry;
    }

    fn activate_current_tab(&mut self, ctx: &egui::Context) {
        self.materialize_active_tab(ctx);
        self.focus_active_file_tab();
    }

    fn push_launcher_tab(&mut self) {
        self.push_launcher_tab_with_activation(true);
    }

    fn push_launcher_tab_with_activation(&mut self, activate: bool) {
        let id = self.alloc_id();
        self.push_tab_with_activation(
            id,
            Tab::Launcher(LauncherState::default()),
            BASE_WINDOW_TITLE.into(),
            true,
            activate,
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
        let tab_modal = self
            .tabs
            .get(self.active)
            .is_some_and(|entry| entry.kind.has_modal_open());
        self.pending_close_id.is_some() || self.pending_quit || tab_modal
    }

    fn has_active_ime_preedit(&self) -> bool {
        self.tabs
            .get(self.active)
            .is_some_and(|entry| entry.kind.has_active_ime_preedit())
    }

    fn open_target_with_prefetch(
        &mut self,
        ctx: &egui::Context,
        target: LaunchTarget,
        prefetched: PrefetchedTargetWork,
    ) {
        self.open_target_with_activation(ctx, target, prefetched, true);
    }

    fn open_target_with_activation(
        &mut self,
        ctx: &egui::Context,
        target: LaunchTarget,
        prefetched: PrefetchedTargetWork,
        activate: bool,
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
                self.push_tab_with_activation(
                    id,
                    Tab::FileDiff(Box::new(tab)),
                    window_title,
                    fixed_window_title,
                    activate,
                );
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
                self.push_tab_with_activation(
                    id,
                    Tab::DirDiff(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
            }
            (
                _,
                PrefetchedTargetWork::GitScan {
                    request,
                    pending_cli,
                    handle,
                },
            ) => {
                if pending_cli.is_none() {
                    self.record_recent_git_repo_dir(&request.repo_root);
                }
                let tab = GitVcsTab::new_with_scan(
                    id,
                    *request,
                    pending_cli,
                    handle,
                    &self.settings.git_vcs,
                );
                self.push_tab_with_activation(
                    id,
                    Tab::GitVcs(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
            }
            (
                _,
                PrefetchedTargetWork::GitLog {
                    repo_root,
                    subdir,
                    handle,
                },
            ) => {
                self.record_recent_git_repo_dir(&repo_root);
                let tab = GitLogTab::new_with_stream(id, repo_root, subdir, handle);
                self.push_tab_with_activation(
                    id,
                    Tab::GitLog(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
            }
            #[cfg(test)]
            (
                _,
                PrefetchedTargetWork::RepoTop { repo_top, handle },
            ) => {
                self.record_recent_git_repo_dir(&repo_top);
                let tab = RepoTopTab::new_with_scan(id, repo_top, handle);
                self.push_tab_with_activation(
                    id,
                    Tab::RepoTop(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
            }
            (
                _,
                PrefetchedTargetWork::MarkdownLoad { path, handle },
            ) => {
                let tab = MarkdownViewTab::new_with_load(
                    id,
                    path,
                    handle,
                    self.buffer_registry.clone(),
                );
                self.push_tab_with_activation(
                    id,
                    Tab::MarkdownView(Box::new(tab)),
                    window_title,
                    false,
                    activate,
                );
            }
            (LaunchTarget::Empty, _) => self.push_tab_with_activation(
                id,
                Tab::Launcher(LauncherState::default()),
                window_title,
                true,
                activate,
            ),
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
                self.push_tab_with_activation(
                    id,
                    Tab::FileDiff(Box::new(tab)),
                    window_title,
                    false,
                    activate,
                );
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
                self.push_tab_with_activation(
                    id,
                    Tab::DirDiff(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
            }
            (LaunchTarget::GitLog { repo_root, subdir }, _) => {
                self.record_recent_git_repo_dir(&repo_root);
                let tab = GitLogTab::new(ctx, id, repo_root, subdir);
                self.push_tab_with_activation(
                    id,
                    Tab::GitLog(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
            }
            (LaunchTarget::RepoTop { repo_top }, _) => {
                self.record_recent_git_repo_dir(&repo_top);
                let tab = RepoTopTab::new(
                    ctx,
                    id,
                    repo_top,
                    self.settings.repo_frequently_modified_dirs.clone(),
                );
                self.push_tab_with_activation(
                    id,
                    Tab::RepoTop(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
            }
            #[cfg(test)]
            (LaunchTarget::GitDiff(request), _) => {
                self.record_recent_git_repo_dir(&request.repo_root);
                let tab = GitVcsTab::new(ctx, id, request, &self.settings.git_vcs);
                self.push_tab_with_activation(
                    id,
                    Tab::GitVcs(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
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
                self.push_tab_with_activation(
                    id,
                    Tab::GitVcs(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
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
                self.push_tab_with_activation(
                    id,
                    Tab::FileDiff(Box::new(tab)),
                    window_title,
                    true,
                    activate,
                );
            }
            (LaunchTarget::Markdown { path }, _) => {
                let tab = MarkdownViewTab::new_with_registry(
                    ctx,
                    id,
                    path,
                    self.buffer_registry.clone(),
                );
                self.push_tab_with_activation(
                    id,
                    Tab::MarkdownView(Box::new(tab)),
                    window_title,
                    false,
                    activate,
                );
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

    fn open_git_log_diff(&mut self, ctx: &egui::Context, action: GitLogOpenDiff, activate: bool) {
        let id = self.alloc_id();
        let window_title = window_title_for_dir(&action.request.repo_root);
        let tab = GitVcsTab::new(ctx, id, action.request, &self.settings.git_vcs);
        self.push_tab_with_activation(id, Tab::GitVcs(Box::new(tab)), window_title, true, activate);
        if !activate {
            ctx.request_repaint();
        }
    }

    fn open_repo_top_action(
        &mut self,
        ctx: &egui::Context,
        action: RepoTopOpenAction,
        allow_activate: bool,
    ) {
        match action {
            RepoTopOpenAction::GitLog {
                rel_path,
                repo_root,
                background,
            } => {
                let id = self.alloc_id();
                let window_title = window_title_for_dir(&repo_root);
                let title = format!("log: {}", rel_path.display());
                let activate = allow_activate && !background;
                let kind = if !activate {
                    Tab::DeferredGitLog(DeferredGitLog { title, repo_root })
                } else {
                    let tab = GitLogTab::new(ctx, id, repo_root, None).with_custom_title(title);
                    Tab::GitLog(Box::new(tab))
                };
                self.push_tab_with_activation(id, kind, window_title, true, activate);
                if !activate {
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
                self.push_tab_with_activation(
                    id,
                    Tab::GitVcs(Box::new(tab)),
                    window_title,
                    true,
                    allow_activate,
                );
                if !allow_activate {
                    ctx.request_repaint();
                }
            }
        }
    }

    fn sync_external_amend_files(&mut self) {
        for entry in self.all_tabs_mut() {
            if let Tab::GitLog(log_tab) = &mut entry.kind {
                log_tab.sync_external_amend_file();
            }
        }
    }

    /// Drains completed background Git mutation channels across all tabs (including
    /// inactive and detached ones) so finished operations never block tab or window
    /// close checks.
    fn poll_tab_mutations(&mut self, ctx: &egui::Context) {
        for entry in self.all_tabs_mut() {
            poll_tab_entry_mutation(ctx, entry);
        }
    }

    fn request_close_tab(&mut self, ctx: &egui::Context, index: usize) {
        if self.allow_close {
            return;
        }
        self.poll_tab_mutations(ctx);
        let closing_quits_app = self.tabs.len() == 1
            && (self.detached.is_empty()
                || matches!(self.tabs.first().map(|e| &e.kind), Some(Tab::Launcher(_))));
        if closing_quits_app && self.update_manager.is_updating() {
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
        let tab_id = entry.id;
        if self.tab_has_exclusive_unsaved(index) {
            self.pending_close_id = Some(tab_id);
        } else {
            self.force_close_tab(ctx, index);
        }
    }

    pub(super) fn tab_has_exclusive_unsaved_against(
        entry: &TabEntry,
        other_editable_docs: &HashSet<u64>,
    ) -> bool {
        if entry.kind.has_unsaved_amend_draft() {
            return true;
        }
        match &entry.kind {
            Tab::FileDiff(file_tab) => file_tab
                .dirty_doc_ids()
                .into_iter()
                .any(|doc_id| !other_editable_docs.contains(&doc_id)),
            _ => false,
        }
    }

    pub(super) fn collect_editable_doc_ids<'a>(
        entries: impl Iterator<Item = &'a TabEntry>,
        exclude_tab_id: Option<u64>,
    ) -> HashSet<u64> {
        entries
            .filter(|t| exclude_tab_id.is_none_or(|skip| t.id != skip))
            .filter_map(|t| match &t.kind {
                Tab::FileDiff(ft) => Some(ft.editable_doc_ids()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn tab_has_exclusive_unsaved(&self, index: usize) -> bool {
        let Some(entry) = self.tabs.get(index) else {
            return false;
        };
        let other_editable = Self::collect_editable_doc_ids(self.all_tabs(), Some(entry.id));
        Self::tab_has_exclusive_unsaved_against(entry, &other_editable)
    }

    pub(super) fn cleanup_discarded_buffers(
        &mut self,
        ctx: &egui::Context,
        closed_dirty_docs: Vec<u64>,
    ) {
        if closed_dirty_docs.is_empty() {
            return;
        }
        let remaining_editable = Self::collect_editable_doc_ids(self.all_tabs(), None);
        let discarded: HashSet<u64> = closed_dirty_docs
            .into_iter()
            .filter(|id| !remaining_editable.contains(id))
            .collect();
        if discarded.is_empty() {
            return;
        }
        for &doc_id in &discarded {
            self.buffer_registry.evict_doc(doc_id);
        }
        for entry in self.all_tabs_mut() {
            if let Tab::MarkdownView(md_tab) = &mut entry.kind {
                if md_tab
                    .shared_doc_id()
                    .is_some_and(|id| discarded.contains(&id))
                {
                    md_tab.detach_and_reload(ctx);
                }
            }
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

    fn open_settings_dialog(&mut self, ctx: &egui::Context) {
        surrender_focus_and_popups(ctx);
        self.font_catalog.retry_if_failed(ctx);
        self.settings_dialog.open();
    }

    fn toggle_settings_dialog(&mut self, ctx: &egui::Context) {
        if self.settings_dialog.open {
            surrender_focus_and_popups(ctx);
            self.settings_dialog.close();
            self.activate_current_tab(ctx);
        } else {
            self.open_settings_dialog(ctx);
        }
    }

    fn is_system_menu_open(&self, ctx: &egui::Context) -> bool {
        self.custom_titlebar
            && is_titlebar_system_menu_open(ctx, egui::Id::new(MAIN_TITLEBAR_SCOPE_ID))
    }

    fn handle_window_shortcuts(&mut self, ctx: &egui::Context) -> WindowShortcutOutcome {
        let mut ctrl_tab_delta = std::mem::take(&mut self.pending_ctrl_tab_delta);
        // Also consume Ctrl+Tab / Shift+Ctrl+Tab directly from InputState for
        // callers that invoke `handle_window_shortcuts` without `raw_input_hook`.
        ctx.input_mut(|i| {
            ctrl_tab_delta =
                ctrl_tab_delta.saturating_add(crate::drain_ctrl_tab_delta(&mut i.events));
        });

        if self.custom_titlebar
            && handle_system_menu_shortcut(ctx, egui::Id::new(MAIN_TITLEBAR_SCOPE_ID))
        {
            return WindowShortcutOutcome {
                open_system_menu: true,
                suppress_resize: false,
            };
        }

        #[derive(Clone, Copy)]
        enum WinAction {
            Quit,
            NewTab,
            CloseTab,
            RestoreTab,
            DetachTab,
            ToggleFullscreen,
            ToggleMaximize,
            ToggleSettings,
            OpenShortcuts,
            SelectTab(usize),
        }
        #[derive(Clone, Copy)]
        enum RepeatWinAction {
            StepTab(isize),
            MoveTab(isize),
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
            (CMD_SHIFT, Key::T, WinAction::RestoreTab),
            (ALT, Key::Enter, WinAction::DetachTab),
            (NONE, Key::F11, WinAction::ToggleFullscreen),
            (ALT, Key::X, WinAction::ToggleMaximize),
            SETTINGS_SHORTCUT,
            (CMD_SHIFT, Key::Slash, WinAction::OpenShortcuts),
            (CMD_SHIFT, Key::Questionmark, WinAction::OpenShortcuts),
            (CMD, Key::Questionmark, WinAction::OpenShortcuts),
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
        const REPEAT_BINDINGS: &[(Modifiers, Key, RepeatWinAction)] = &[
            (CMD_ALT, Key::PageUp, RepeatWinAction::StepTab(-1)),
            (CMD_ALT, Key::PageDown, RepeatWinAction::StepTab(1)),
            (CMD, Key::PageUp, RepeatWinAction::StepTab(-1)),
            (CMD, Key::PageDown, RepeatWinAction::StepTab(1)),
            (CMD_ALT_SHIFT, Key::PageUp, RepeatWinAction::MoveTab(-1)),
            (CMD_ALT_SHIFT, Key::PageDown, RepeatWinAction::MoveTab(1)),
            (CMD_SHIFT, Key::PageUp, RepeatWinAction::MoveTab(-1)),
            (CMD_SHIFT, Key::PageDown, RepeatWinAction::MoveTab(1)),
        ];
        let active_bindings = if self.settings_dialog.open {
            SETTINGS_OPEN_BINDINGS
        } else {
            BINDINGS
        };
        let action = ctx.input_mut(|i| crate::consume_exact_binding(i, active_bindings));
        let mut suppress_resize = false;
        match action {
            Some(WinAction::Quit) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                suppress_resize = true;
            }
            Some(WinAction::NewTab) => {
                surrender_focus_and_popups(ctx);
                self.push_launcher_tab();
            }
            Some(WinAction::CloseTab) => {
                let closing_last = self.tabs.len() <= 1;
                surrender_focus_and_popups(ctx);
                self.request_close_tab(ctx, self.active);
                suppress_resize = closing_last || self.pending_close_id.is_some();
            }
            Some(WinAction::RestoreTab) => {
                self.restore_closed_tab(ctx, true);
            }
            Some(WinAction::DetachTab) => {
                self.detach_tab(ctx, self.active);
            }
            Some(WinAction::ToggleFullscreen) => {
                crate::context_menu::close_any(ctx);
                self.toggle_fullscreen(ctx);
                suppress_resize = self.is_fullscreen;
            }
            Some(WinAction::ToggleMaximize) => {
                crate::context_menu::close_any(ctx);
                self.toggle_maximize(ctx);
                suppress_resize = self.is_maximized;
            }
            Some(WinAction::ToggleSettings) => self.toggle_settings_dialog(ctx),
            Some(WinAction::OpenShortcuts) => {
                surrender_focus_and_popups(ctx);
                self.font_catalog.retry_if_failed(ctx);
                self.settings_dialog.open_shortcuts();
            }
            Some(WinAction::SelectTab(idx)) if idx < self.tabs.len() && idx != self.active => {
                surrender_focus_and_popups(ctx);
                self.active = idx;
                self.activate_current_tab(ctx);
            }
            Some(WinAction::SelectTab(_)) => {}
            None => {
                let repeat_actions = if self.settings_dialog.open {
                    Vec::new()
                } else {
                    ctx.input_mut(|i| crate::drain_exact_bindings(i, REPEAT_BINDINGS))
                };
                if !repeat_actions.is_empty() {
                    for repeat_action in repeat_actions {
                        match repeat_action {
                            RepeatWinAction::StepTab(delta) => {
                                self.step_active_tab(ctx, delta, false);
                            }
                            RepeatWinAction::MoveTab(delta) if self.tabs.len() > 1 => {
                                let max_idx = self.tabs.len().saturating_sub(1) as isize;
                                let target =
                                    (self.active as isize + delta).clamp(0, max_idx) as usize;
                                if target != self.active {
                                    self.move_tab(self.active, target);
                                    self.focus_active_file_tab();
                                }
                            }
                            RepeatWinAction::MoveTab(_) => {}
                        }
                    }
                } else if ctrl_tab_delta != 0
                    && !self.is_system_menu_open(ctx)
                    && !self.is_tab_menu_open(ctx)
                {
                    if self.settings_dialog.open {
                        self.settings_dialog.step_tab(ctx, ctrl_tab_delta);
                    } else {
                        self.step_active_tab(ctx, ctrl_tab_delta, true);
                    }
                }
            }
        }
        WindowShortcutOutcome {
            open_system_menu: false,
            suppress_resize,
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
        let actions = ctx.input_mut(|i| crate::drain_exact_bindings(i, ZOOM_BINDINGS));
        if actions.is_empty() {
            return;
        }
        let mut zoom = sanitize_ui_zoom(self.settings.ui_zoom);
        for action in actions {
            zoom = match action {
                ZoomAction::Reset => DEFAULT_UI_ZOOM,
                ZoomAction::In => step_user_zoom(self.base_scale, zoom, USER_ZOOM_STEP),
                ZoomAction::Out => step_user_zoom(self.base_scale, zoom, -USER_ZOOM_STEP),
            };
        }
        let effective = effective_zoom(self.base_scale, zoom);
        ctx.set_zoom_factor(effective);
        if zoom.to_bits() != self.settings.ui_zoom.to_bits() {
            self.settings.ui_zoom = zoom;
            self.prefs_dirty = true;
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
            if !self.detached.is_empty() {
                if matches!(self.tabs[0].kind, Tab::Launcher(_)) {
                    // Closing the last blank launcher tab while detached windows
                    // remain open initiates the normal quit flow (checking
                    // detached tabs for unsaved changes and active mutations).
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    // Replace a non-launcher last tab with a blank launcher so
                    // closing a diff in the main window does not kill open
                    // detached windows.
                    let dirty_docs = match &self.tabs[0].kind {
                        Tab::FileDiff(ft) => ft.dirty_doc_ids(),
                        _ => Vec::new(),
                    };
                    self.remove_closed_tab(0);
                    self.cleanup_discarded_buffers(ctx, dirty_docs);
                    self.push_launcher_tab();
                    ctx.request_repaint();
                }
                return;
            }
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
        let dirty_docs = match &self.tabs[index].kind {
            Tab::FileDiff(ft) => ft.dirty_doc_ids(),
            _ => Vec::new(),
        };
        self.remove_closed_tab(index);
        self.cleanup_discarded_buffers(ctx, dirty_docs);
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

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.is_fullscreen = !self.is_fullscreen(ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.is_fullscreen));
    }

    fn restore_window(&mut self, ctx: &egui::Context) {
        if self.is_fullscreen(ctx) {
            self.is_fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if self.is_maximized(ctx) {
            self.is_maximized = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
        }
    }

    fn maximize_window(&mut self, ctx: &egui::Context) {
        if self.is_fullscreen(ctx) {
            self.is_fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        self.is_maximized = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
    }

    fn toggle_maximize(&mut self, ctx: &egui::Context) {
        if self.is_fullscreen(ctx) {
            self.maximize_window(ctx);
        } else {
            self.is_maximized = !self.is_maximized(ctx);
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
        }
    }

    fn show_custom_title_bar(
        &mut self,
        ctx: &egui::Context,
        hide_text: bool,
        open_system_menu: bool,
        resize_started: bool,
    ) {
        let title = self.active_window_title().to_owned();
        #[cfg(target_os = "macos")]
        let close_shortcut = "Cmd+Q";
        #[cfg(not(target_os = "macos"))]
        let close_shortcut = "Ctrl+Q";
        let outcome = render_custom_title_bar(
            ctx,
            CustomTitlebarConfig {
                scope_id: egui::Id::new(MAIN_TITLEBAR_SCOPE_ID),
                title: &title,
                is_fullscreen: self.is_fullscreen(ctx),
                is_maximized: self.is_maximized(ctx),
                hide_text,
                open_system_menu,
                resize_started,
                allow_settings: !self.has_modal_open(),
                close_tooltip: "Close (Ctrl+Q)",
                close_menu_label: "Close",
                close_menu_shortcut: Some(close_shortcut),
            },
        );
        if !self.allow_close {
            match outcome.action {
                Some(TitlebarAction::Restore) => self.restore_window(ctx),
                Some(TitlebarAction::Minimize) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                Some(TitlebarAction::Maximize) => self.maximize_window(ctx),
                Some(TitlebarAction::ToggleMaximize) => {
                    self.toggle_maximize(ctx);
                }
                Some(TitlebarAction::ToggleFullscreen) => {
                    self.toggle_fullscreen(ctx);
                }
                Some(TitlebarAction::OpenSettings) if !self.has_modal_open() => {
                    self.open_settings_dialog(ctx);
                }
                Some(TitlebarAction::Close) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Some(TitlebarAction::StartDrag) => {
                    self.alt_drag.on_compositor_drag_started();
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                Some(TitlebarAction::OpenSettings) | None => {}
            }
        }
        let _ = outcome.controls_rects;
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
        self.pending_border_resize = None;
        if self.allow_close {
            return;
        }
        self.pending_ctrl_tab_delta = crate::drain_ctrl_tab_delta(&mut raw_input.events);
        // An open tab or system menu handles its own navigation keys, so keep Settings
        // from claiming them first.
        if self.settings_dialog.open
            && !self.is_tab_menu_open(ctx)
            && !self.is_system_menu_open(ctx)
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
        let mut alt_drag_consumed = false;
        if self.alt_drag.enabled {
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
                alt_drag_consumed = true;
            }
        }
        // Run after `alt_drag.filter_events` so `Alt+Primary` on an outer edge is
        // handled as an Alt-drag move instead of triggering a border resize.
        if self.custom_titlebar && !alt_drag_consumed && self.alt_drag.pending.is_none() {
            let initial_mask = ctx.input(|i| non_primary_buttons_mask(&i.pointer));
            if let Some(dir) = intercept_border_resize_raw_input(
                titlebar_height(ctx),
                raw_input,
                ctx.content_rect(),
                initial_mask,
                is_maximized,
                is_fullscreen,
                self.alt_drag.enabled,
                |pos| {
                    ctx.layer_id_at(pos)
                        .is_some_and(|id| id.order > egui::Order::Background)
                },
            ) {
                self.pending_border_resize = Some(dir);
            }
        }
    }

    fn dispatch_pending_alt_drag(&mut self, ctx: &egui::Context) {
        let Some(request) = self.alt_drag.pending.take() else {
            return;
        };
        dispatch_alt_drag_request(
            ctx,
            request,
            self.allow_close,
            self.is_fullscreen(ctx),
            self.is_maximized(ctx),
        );
    }

    fn handle_window_resize_borders(
        &mut self,
        ctx: &egui::Context,
        suppress_resize: bool,
    ) -> ResizeBorderOutcome {
        let intercepted = self.pending_border_resize.take();
        let is_maximized = self.is_maximized(ctx);
        let is_fullscreen = self.is_fullscreen(ctx);
        let can_start = !suppress_resize
            && !self.allow_close
            && !is_maximized
            && !is_fullscreen
            && !ctx.input(|i| i.viewport().close_requested());
        let controls_rects =
            titlebar_control_rects(ctx, ctx.content_rect(), is_maximized, is_fullscreen);
        let mut outcome = render_window_resize_borders(
            ctx,
            egui::Id::new(MAIN_TITLEBAR_SCOPE_ID),
            is_maximized,
            is_fullscreen,
            !can_start || intercepted.is_some(),
            controls_rects,
        );
        if let Some(dir) = intercepted {
            // Defer `stop_dragging` and `BeginResize` until after `begin_pass`
            // so any preserved prior `Primary` release completes first and
            // same-frame close/maximize/fullscreen requests are respected.
            if can_start {
                apply_intercepted_border_resize(ctx, dir, &mut outcome);
                self.alt_drag.on_compositor_drag_started();
            }
        } else if outcome.started {
            self.alt_drag.on_compositor_drag_started();
        }
        outcome
    }

    fn show_startup_loading_frame(&mut self, ctx: &egui::Context, palette: &Palette) {
        self.capture_window_size(ctx);
        let resize_outcome = if self.custom_titlebar {
            self.handle_window_resize_borders(ctx, false)
        } else {
            ResizeBorderOutcome::default()
        };
        let resize_cursor = resize_outcome.cursor;
        if self.custom_titlebar {
            self.show_custom_title_bar(ctx, true, false, resize_outcome.started);
        }
        self.show_tab_bar_loading_chrome(ctx);
        CentralPanel::default().show(ctx, |ui| {
            self.show_active_tab_loading_chrome(ui, palette);
        });
        self.has_presented_first_frame = true;
        self.sync_window_title(ctx);
        if let Some(cursor) = resize_cursor {
            ctx.set_cursor_icon(cursor);
        }
        self.dispatch_pending_alt_drag(ctx);
    }

    fn show_active_tab_loading_chrome(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let mut resolved_vcs_root = None;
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
                    let root = vcs_tab.repo_root().to_path_buf();
                    entry.window_title = window_title_for_dir(&root);
                    resolved_vcs_root = Some(root);
                }
            }
            Tab::GitLog(log_tab) => {
                log_tab.show_loading_chrome(ui, palette, self.settings.git_log_preview_height);
            }
            Tab::RepoTop(repo_tab) => {
                repo_tab.show_loading_chrome(ui, palette, self.settings.git_log_preview_height);
            }
            Tab::MarkdownView(md_tab) => {
                md_tab.show_loading_chrome(ui);
            }
        }
        if let Some(root) = resolved_vcs_root {
            self.record_recent_git_repo_dir(&root);
        }
    }

    fn complete_pending_tab_close(&mut self, ctx: &egui::Context, index: usize) {
        self.force_close_tab(ctx, index);
        if self.pending_quit {
            if self.all_tabs().any(|t| t.kind.has_unsaved()) {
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
            match show_tab_unsaved_dialog(ctx, &mut self.tabs[idx]) {
                TabCloseConfirmOutcome::Pending => {}
                TabCloseConfirmOutcome::Close => {
                    self.pending_close_id = None;
                    self.complete_pending_tab_close(ctx, idx);
                }
                TabCloseConfirmOutcome::SaveFailed => {
                    self.pending_close_id = None;
                    self.pending_quit = false;
                    self.active = idx;
                    if !self.has_modal_open() {
                        self.focus_active_file_tab();
                    }
                    ctx.request_repaint();
                }
                TabCloseConfirmOutcome::Cancelled => {
                    self.pending_close_id = None;
                    self.focus_active_file_tab();
                    ctx.request_repaint();
                }
            }
        } else if self.pending_quit {
            let has_file_edits = self.all_tabs().any(|t| t.kind.has_unsaved_file_edits());
            let has_amend_drafts = self.all_tabs().any(|t| t.kind.has_unsaved_amend_draft());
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
                        let mut first_failed_main = None;
                        let mut first_failed_detached_vp = None;
                        let mut conflicted_docs = HashSet::new();
                        for (idx, entry) in self.tabs.iter_mut().enumerate() {
                            if let Tab::FileDiff(file_tab) = &mut entry.kind {
                                if !file_tab.save_all_skipping_docs(&mut conflicted_docs)
                                    && first_failed_main.is_none()
                                {
                                    first_failed_main = Some(idx);
                                }
                            }
                        }
                        for detached in &mut self.detached {
                            // Clear any pre-existing per-tab close modal so a Save As
                            // dialog opened by `save_all()` is not hidden behind it.
                            detached.pending_close = false;
                            if let Tab::FileDiff(file_tab) = &mut detached.entry.kind {
                                if !file_tab.save_all_skipping_docs(&mut conflicted_docs)
                                    && first_failed_detached_vp.is_none()
                                {
                                    first_failed_detached_vp = Some(detached.viewport_id);
                                }
                            }
                        }
                        self.pending_quit = false;
                        if let Some(failed_idx) = first_failed_main {
                            self.active = failed_idx;
                            if !self.has_modal_open() {
                                self.focus_active_file_tab();
                            }
                            ctx.request_repaint();
                        } else if let Some(vp_id) = first_failed_detached_vp {
                            focus_viewport(ctx, vp_id);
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum TabCloseConfirmOutcome {
    Pending,
    Close,
    SaveFailed,
    Cancelled,
}

fn show_tab_unsaved_dialog(ctx: &egui::Context, entry: &mut TabEntry) -> TabCloseConfirmOutcome {
    let is_amend_draft = entry.kind.has_unsaved_amend_draft();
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
            let saved = match &mut entry.kind {
                Tab::FileDiff(tab) => tab.save_all(),
                _ => true,
            };
            if saved {
                TabCloseConfirmOutcome::Close
            } else {
                TabCloseConfirmOutcome::SaveFailed
            }
        }
        Some(ConfirmChoice::Discard) => TabCloseConfirmOutcome::Close,
        Some(ConfirmChoice::Cancel) => TabCloseConfirmOutcome::Cancelled,
        None => TabCloseConfirmOutcome::Pending,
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
    fn propagate_file_filters_excluding(&mut self, ctx: &egui::Context, skip_tab_id: u64) {
        let patterns = active_file_filter_patterns(&self.settings.file_filters);
        self.applied_file_filter_patterns = patterns.into_iter().map(str::to_owned).collect();
        let filters = self.settings.file_filters.clone();
        for entry in self.all_tabs_mut() {
            if entry.id != skip_tab_id {
                if let Tab::DirDiff(dir_tab) = &mut entry.kind {
                    dir_tab.set_file_filters(ctx, &filters);
                }
            }
        }
    }

    fn apply_tab_frame_actions(
        &mut self,
        ctx: &egui::Context,
        actions: TabFrameActions,
        replace_active_launcher: bool,
    ) {
        let allow_activate = replace_active_launcher || !self.has_modal_open();
        let active_before = self.active;
        let tabs_before_len = self.tabs.len();
        let active_id_before = self.tabs.get(self.active).map(|e| e.id);
        let mut focus_main = false;
        if let Some(target) = actions.launched {
            let replace_idx = self.active;
            self.open_target_with_activation(
                ctx,
                target,
                PrefetchedTargetWork::None,
                allow_activate,
            );
            if replace_active_launcher
                && matches!(
                    self.tabs.get(replace_idx).map(|e| &e.kind),
                    Some(Tab::Launcher(_))
                )
            {
                self.remove_closed_tab(replace_idx);
                self.active = self.tabs.len() - 1;
            }
            focus_main = true;
        }
        if let Some(batch) = actions.dir_action {
            let activate = allow_activate && !batch.background && batch.items.len() == 1;
            if !batch.background && !batch.items.is_empty() {
                focus_main = true;
            }
            for action in batch.items {
                self.open_dir_action_with_activation(ctx, action, activate);
            }
        }
        if let Some(batch) = actions.git_action {
            let activate = allow_activate && !batch.background && batch.items.len() == 1;
            if !batch.background && !batch.items.is_empty() {
                focus_main = true;
            }
            for action in batch.items {
                self.open_git_action_with_activation(ctx, action, activate);
            }
        }
        if let Some(action) = actions.git_log_action {
            self.open_git_log_diff(ctx, action, allow_activate);
            focus_main = true;
        }
        if let Some(action) = actions.repo_top_action {
            if !matches!(action, RepoTopOpenAction::GitLog { background: true, .. }) {
                focus_main = true;
            }
            self.open_repo_top_action(ctx, action, allow_activate);
        }
        if let Some(path) = actions.open_markdown {
            self.open_target_with_activation(
                ctx,
                LaunchTarget::Markdown { path },
                PrefetchedTargetWork::None,
                allow_activate,
            );
            focus_main = true;
        }
        if !actions.detached_dirty_docs.is_empty() {
            self.cleanup_discarded_buffers(ctx, actions.detached_dirty_docs);
        }
        if self.active != active_before {
            surrender_focus_and_popups(ctx);
        }
        if !replace_active_launcher && focus_main {
            focus_main_window(ctx);
        }
        // `show_tab_bar` and `CentralPanel` already ran this frame, so schedule a
        // repaint whenever the tab strip or active tab identity changed (including
        // replacing a sole launcher tab where length, index, and title stay equal).
        if self.tabs.len() != tabs_before_len
            || self.tabs.get(self.active).map(|e| e.id) != active_id_before
        {
            ctx.request_repaint();
        }
    }

    fn update_ui(&mut self, ctx: &egui::Context) {
        // Any `ctx.set_fonts` queued during the previous pass has been applied by
        // `begin_pass`, so clear the single-frame hold before polling new events.
        self.pending_font_apply = false;
        // Only poll startup fonts before rendering while still on the loading
        // chrome; active-pass completions are polled after all viewports render so
        // `font_generation` never advances ahead of `egui`'s font atlas swap.
        if self.is_waiting_for_startup_fonts() {
            self.poll_startup_fonts(ctx, false);
        }
        self.update_manager.poll(ctx);

        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            self.poll_tab_mutations(ctx);
            if self.update_manager.is_updating() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                focus_main_window(ctx);
                self.block_close_for_active_update(ctx);
            } else if let Some(idx) = self.tabs.iter().position(|t| t.kind.has_active_mutation()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                focus_main_window(ctx);
                self.active = idx;
                self.tabs[idx].kind.notify_close_blocked_by_mutation();
                ctx.request_repaint();
            } else if let Some(detached) = self
                .detached
                .iter_mut()
                .find(|d| d.entry.kind.has_active_mutation())
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                focus_viewport(ctx, detached.viewport_id);
                detached.entry.kind.notify_close_blocked_by_mutation();
                ctx.request_repaint();
            } else {
                self.sync_external_amend_files();
                if self.all_tabs().any(|t| t.kind.has_unsaved()) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    focus_main_window(ctx);
                    self.pending_quit = true;
                }
            }
        }

        let palette = Palette::for_theme(self.settings.theme)
            .with_diff_color_strength(self.settings.diff_color_strength)
            .with_text_color_gamma(
                self.settings
                    .text_gamma
                    .color_gamma(self.settings.theme.is_dark()),
            );

        if self.is_waiting_for_startup_fonts() {
            self.pending_ctrl_tab_delta = 0;
            self.show_startup_loading_frame(ctx, &palette);
            return;
        }

        let ime_active_before =
            self.has_active_ime_preedit() || crate::editor_pane::ctx_has_ime_activity(ctx);
        let shortcut_outcome =
            if !self.has_modal_open() && !self.allow_close && !ime_active_before {
                self.handle_window_shortcuts(ctx)
            } else {
                self.pending_ctrl_tab_delta = 0;
                WindowShortcutOutcome::default()
            };
        let open_system_menu = shortcut_outcome.open_system_menu;

        let prefs_before = self.prefs_snapshot();
        let text_gamma_before: TextGammaSettings = self.settings.text_gamma;
        self.capture_window_size(ctx);

        let resize_outcome = if self.custom_titlebar {
            self.handle_window_resize_borders(ctx, shortcut_outcome.suppress_resize)
        } else {
            ResizeBorderOutcome::default()
        };
        let resize_cursor = resize_outcome.cursor;
        if self.custom_titlebar {
            self.show_custom_title_bar(ctx, false, open_system_menu, resize_outcome.started);
        }
        self.show_tab_bar(ctx, &palette);
        // Materialize a deferred background tab if `self.active` landed on one.
        self.materialize_active_tab(ctx);
        // Re-evaluate after the tab bar so clicking a dirty tab's close button hides
        // the Settings dialog in the same frame the confirmation window opens.
        let modal_open = self.has_modal_open();

        let settings_was_open = self.settings_dialog.open;
        let ui_toolbar_was_open = self.any_visible_file_toolbar_open();
        if settings_was_open {
            self.font_catalog.ensure_scan_started(ctx);
        }
        self.font_catalog.poll();
        // Keys pressed while a tab or system menu is open or a tab is being dragged
        // must not act on the active tab's content behind it.
        let tab_shortcuts_enabled = !modal_open
            && !settings_was_open
            && !self.allow_close
            && !self.is_tab_menu_open(ctx)
            && !self.is_system_menu_open(ctx)
            && self.tab_drag.is_none();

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
        let file_filters_before_main = self.settings.file_filters.clone();
        let shared_seq_before_main = global_change_seq();
        let mut main_tab_actions = TabFrameActions::default();
        let active_tab_id = self.tabs.get(self.active).map(|e| e.id);
        CentralPanel::default().show(ctx, |ui| {
            ui.add_enabled_ui(!modal_open, |ui| {
                if let Some(entry) = self.tabs.get_mut(self.active) {
                    let mut render_ctx = TabRenderContext {
                        settings: &mut self.settings,
                        font_catalog: &self.font_catalog,
                        palette: &palette,
                        font_generation: self.font_generation,
                        editor_view_opts,
                        external_editor: &external_editor,
                    };
                    main_tab_actions = render_tab_entry(
                        ui,
                        entry,
                        &mut render_ctx,
                        &mut self.markdown_cache,
                        tab_shortcuts_enabled,
                    );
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
        let patterns_after_main = active_file_filter_patterns(&self.settings.file_filters);
        if patterns_after_main != active_file_filter_patterns(&file_filters_before_main) {
            if let Some(tab_id) = active_tab_id {
                self.propagate_file_filters_excluding(ctx, tab_id);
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
            for entry in self.all_tabs_mut() {
                if let Tab::FileDiff(file_tab) = &mut entry.kind {
                    file_tab.set_whitespace_mode(mode);
                }
            }
        }

        if self.pending_close_id.is_none() && !self.pending_quit {
            if let Some(entry) = self.tabs.get_mut(self.active) {
                let render_ctx = TabRenderContext {
                    settings: &mut self.settings,
                    font_catalog: &self.font_catalog,
                    palette: &palette,
                    font_generation: self.font_generation,
                    editor_view_opts,
                    external_editor: &external_editor,
                };
                render_tab_entry_modal(ctx, entry, &render_ctx);
            }
        }
        self.show_unsaved_dialog(ctx);
        if global_change_seq() != shared_seq_before_main {
            if self.tabs.len() > 1 {
                ctx.request_repaint_of(egui::ViewportId::ROOT);
            }
            for detached in &self.detached {
                ctx.request_repaint_of(detached.viewport_id);
            }
        }

        let shared_seq_before_detached = global_change_seq();
        let detached_summary =
            self.show_detached_windows(ctx, &palette, editor_view_opts, &external_editor);
        if global_change_seq() != shared_seq_before_detached {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            for detached in &self.detached {
                ctx.request_repaint_of(detached.viewport_id);
            }
        }
        if let Some(changed_id) = detached_summary.file_filters_changed_by {
            self.propagate_file_filters_excluding(ctx, changed_id);
        }

        if self.any_visible_file_toolbar_open() {
            if !ui_toolbar_was_open {
                self.font_catalog.retry_if_failed(ctx);
            }
            self.font_catalog.ensure_scan_started(ctx);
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
                for entry in self.all_tabs_mut() {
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
                for entry in self.all_tabs_mut() {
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
            for entry in self.all_tabs_mut() {
                if let Tab::FileDiff(file_tab) = &mut entry.kind {
                    file_tab.set_filetype_mappings(&mappings);
                }
            }
            // Refresh open diff views immediately because set_filetype_mappings runs synchronously
            // after CentralPanel has already rendered this frame.
            ctx.request_repaint();
        }

        let dark_before = prefs_before.theme.is_dark();
        let dark_after = self.settings.theme.is_dark();
        let color_gamma_before = text_gamma_before.color_gamma(dark_before);
        let color_gamma_after = self.settings.text_gamma.color_gamma(dark_after);
        let font_gamma_before = text_gamma_before.font_coverage_gamma(dark_before);
        let font_gamma_after = self.settings.text_gamma.font_coverage_gamma(dark_after);
        let font_alpha_before = font_alpha_from_coverage(font_gamma_before);
        let font_alpha_after = font_alpha_from_coverage(font_gamma_after);
        if self.settings.theme != prefs_before.theme
            || color_gamma_after.to_bits() != color_gamma_before.to_bits()
            || font_alpha_after != font_alpha_before
        {
            self.settings.theme.apply_to_ctx_with_gamma(
                ctx,
                color_gamma_after,
                font_gamma_after,
            );
        }
        if font_alpha_after != font_alpha_before {
            // Changing `text_alpha_from_coverage` rebuilds egui's font texture atlas on the next
            // pass, invalidating glyph UVs baked into cached galleys across all views.
            self.font_generation = self.font_generation.wrapping_add(1);
        }
        self.sync_font_slot(ctx, FontSlot::Editor, &prefs_before.font_family);
        self.sync_font_slot(ctx, FontSlot::Tree, &prefs_before.tree_font_family);
        self.sync_font_slot(ctx, FontSlot::Ui, &prefs_before.ui_font_family);
        if self.settings.ui_font_size.to_bits() != prefs_before.ui_font_size_bits {
            apply_ui_font_size(ctx, self.settings.ui_font_size);
        }
        if self.settings.wheel_scroll_speed.to_bits() != prefs_before.wheel_scroll_speed_bits {
            apply_wheel_scroll_speed(ctx, self.settings.wheel_scroll_speed);
        }
        if self.prefs_snapshot() != prefs_before {
            self.prefs_dirty = true;
            ctx.request_repaint();
        }
        // Poll async font loads after all viewports finish rendering and after
        // `sync_font_slot` has processed any new selection so `font_generation`
        // stays locked to `begin_pass`'s atlas update and error reverts do not
        // re-trigger a load.
        self.poll_startup_fonts(ctx, false);
        self.poll_font_slot_loads(ctx);

        if !self.allow_close {
            self.apply_tab_frame_actions(ctx, main_tab_actions, true);
            for actions in detached_summary.tab_actions {
                self.apply_tab_frame_actions(ctx, actions, false);
            }
            let allow_main_activate = !self.has_modal_open();
            for _ in 0..detached_summary.new_tab_count {
                if allow_main_activate {
                    surrender_focus_and_popups(ctx);
                }
                self.push_launcher_tab_with_activation(allow_main_activate);
            }
            if detached_summary.new_tab_count > 0 {
                focus_main_window(ctx);
            }
            let mut restored_any = false;
            for _ in 0..detached_summary.restore_tab_count {
                if !self.restore_closed_tab(ctx, allow_main_activate) {
                    break;
                }
                restored_any = true;
            }
            if restored_any {
                focus_main_window(ctx);
            }
            if allow_main_activate {
                if detached_summary.open_settings {
                    self.open_settings_dialog(ctx);
                    focus_main_window(ctx);
                } else if detached_summary.toggle_settings {
                    self.toggle_settings_dialog(ctx);
                    if self.settings_dialog.open {
                        focus_main_window(ctx);
                    }
                } else if detached_summary.open_shortcuts {
                    surrender_focus_and_popups(ctx);
                    self.font_catalog.retry_if_failed(ctx);
                    self.settings_dialog.open_shortcuts();
                    focus_main_window(ctx);
                }
            }
            if detached_summary.request_quit {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        if !self.allow_close && !ime_active_before && !self.has_active_ime_preedit() {
            self.handle_zoom_shortcuts(ctx);
        }
        if self.prefs_dirty && !dialog_status.defer_persist {
            let now = Instant::now();
            let deadline = *self.prefs_persist_at.get_or_insert(now + PERSIST_DEBOUNCE);
            if now >= deadline {
                self.persist_settings();
            } else {
                ctx.request_repaint_after(deadline.saturating_duration_since(now));
            }
        } else {
            self.prefs_persist_at = None;
        }
        self.sync_window_title(ctx);
        if let Some(cursor) = resize_cursor {
            ctx.set_cursor_icon(cursor);
        }
        self.dispatch_pending_alt_drag(ctx);
    }
}

impl eframe::App for ContraApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.pending_font_apply = false;
        self.poll_startup_fonts(ctx, true);
        self.poll_font_slot_loads(ctx);
        self.preprocess_raw_input(ctx, raw_input);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update_ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.prefs_dirty || self.window_size_dirty || self.tab_bar_width_dirty {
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
        self.pending = None;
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
                path: None,
                save_path: None,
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

fn focus_viewport(ctx: &egui::Context, vp_id: egui::ViewportId) {
    if ctx.input_for(vp_id, |i| i.viewport().minimized) == Some(true) {
        ctx.send_viewport_cmd_to(vp_id, egui::ViewportCommand::Minimized(false));
    }
    ctx.send_viewport_cmd_to(vp_id, egui::ViewportCommand::Focus);
}

fn focus_main_window(ctx: &egui::Context) {
    focus_viewport(ctx, egui::ViewportId::ROOT);
}

fn dispatch_alt_drag_request(
    ctx: &egui::Context,
    request: AltDragRequest,
    allow_close: bool,
    is_fullscreen: bool,
    is_maximized: bool,
) {
    if allow_close || is_fullscreen {
        return;
    }
    match request {
        AltDragRequest::Move => {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        AltDragRequest::Resize(pos) => {
            if !is_maximized {
                let dir = alt_drag_resize_direction(ctx.content_rect(), pos);
                ctx.set_cursor_icon(resize_cursor_icon(dir));
                ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
            }
        }
    }
}

fn surrender_focus_and_popups(ctx: &egui::Context) {
    crate::context_menu::close_any(ctx);
    ctx.memory_mut(|m| {
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
    });
    egui::Popup::close_all(ctx);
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

