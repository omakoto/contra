use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use eframe::egui::{
    self, Align, Button, CentralPanel, Key, Layout, Modifiers, RichText, ScrollArea, TextEdit,
    TopBottomPanel, Ui, Window,
};

use crate::diff_view::{
    prefetch_file_load, DiffAppearance, FileDiffTab, PaneSource, PaneSpec, PrefetchedFileLoad,
};
use crate::dir_diff::{spawn_dir_scan_with_notifier, DirCompareOptions, DirScanHandle};
use crate::dir_view::{DirDiffTab, DirOpenAction};
use crate::editor_pane::EditorViewOptions;
use crate::filters::{
    active_file_filter_patterns, active_text_filter_patterns, CompiledFileFilters, FileFilterRule,
    TextFilterRule,
};
use crate::fonts::{
    apply_ui_font_size, spawn_startup_font_load, FontCatalogState, FontSlot, FontState,
    StartupFontLoad,
};
use crate::git_log::{spawn_git_log_stream, GitLogStreamHandle};
use crate::git_log_view::{AmendEditorConfig, GitLogOpenDiff, GitLogTab};
use crate::git_vcs::{
    find_repo_root, git_blob_spec, repo_relative_path, spawn_deferred_git_diff_scan,
    try_find_repo_root, GitDiffCliSpec, GitDiffRequest, GitEntry, GitScanHandle, GitSide,
    GitStatusKind,
};
use crate::settings::{
    sanitize_ui_zoom, DirDiffSettings, FileDiffSettings, GitVcsSettings, LoadedSettings, Settings,
    DEFAULT_UI_ZOOM, MAX_UI_ZOOM, MIN_UI_ZOOM, MIN_WINDOW_SIZE,
};
use crate::settings_view::{SettingsDialog, SettingsDialogStatus};
use crate::syntax::FiletypeMappingRule;
use crate::theme::{DiffColorStrength, Palette, ThemeId};
use crate::vcs_view::{GitOpenAction, GitVcsTab};
use crate::normalize_path;

#[cfg(test)]
use crate::git_vcs::spawn_git_scan_with_notifier;

#[derive(Clone, Debug)]
pub enum LaunchTarget {
    Empty,
    Files {
        paths: Vec<PathBuf>,
        labels: Vec<String>,
        output: Option<PathBuf>,
    },
    Dirs {
        left: PathBuf,
        right: PathBuf,
    },
    GitLog {
        repo_root: PathBuf,
        subdir: Option<PathBuf>,
    },
    #[cfg(test)]
    GitDiff(GitDiffRequest),
    GitDiffDeferred(GitDiffCliSpec),
    GitFile {
        repo_root: PathBuf,
        rel_path: PathBuf,
        abs_path: PathBuf,
        left_label: Option<String>,
        right_label: Option<String>,
    },
}

/// Background work started before `eframe::run_native()` so file loading,
/// directory/Git scanning, and Wayland DPI detection overlap with window and
/// OpenGL initialization.
pub struct StartupPrefetch {
    notifier: crate::RepaintNotifier,
    pub(crate) dpi: crate::dpi::PrefetchedScale,
    fonts: Option<Receiver<StartupFontLoad>>,
    work: PrefetchedTargetWork,
}

enum PrefetchedTargetWork {
    None,
    FileLoad {
        title: String,
        specs: Vec<PaneSpec>,
        load: Option<PrefetchedFileLoad>,
        fixed_window_title: bool,
    },
    DirScan {
        options: DirCompareOptions,
        handle: DirScanHandle,
    },
    GitScan {
        request: Box<GitDiffRequest>,
        pending_cli: Option<GitDiffCliSpec>,
        handle: GitScanHandle,
    },
    GitLog {
        repo_root: PathBuf,
        subdir: Option<PathBuf>,
        handle: GitLogStreamHandle,
    },
}

impl StartupPrefetch {
    #[cfg(test)]
    pub fn empty() -> Self {
        Self {
            notifier: crate::RepaintNotifier::new(),
            dpi: crate::dpi::PrefetchedScale::default(),
            fonts: None,
            work: PrefetchedTargetWork::None,
        }
    }

    pub fn start(target: &LaunchTarget, settings: &Settings, may_use_wayland: bool) -> Self {
        let notifier = crate::RepaintNotifier::new();
        let dpi = crate::dpi::spawn_wayland_scale_prefetch(may_use_wayland);
        let fonts = spawn_startup_font_load(
            notifier.clone(),
            [
                settings.font_family.clone(),
                settings.tree_font_family.clone(),
                settings.ui_font_family.clone(),
            ],
        );
        let work = match target {
            LaunchTarget::Empty => PrefetchedTargetWork::None,
            LaunchTarget::Files {
                paths,
                labels,
                output,
            } => {
                let (title, specs) = build_file_pane_specs(paths, labels, output.as_ref());
                let load = prefetch_file_load(notifier.clone(), &specs);
                PrefetchedTargetWork::FileLoad {
                    title,
                    specs,
                    load,
                    fixed_window_title: false,
                }
            }
            LaunchTarget::GitFile {
                repo_root,
                rel_path,
                abs_path,
                left_label,
                right_label,
            } => {
                let (title, specs) = build_git_file_pane_specs(
                    repo_root,
                    rel_path,
                    abs_path,
                    left_label.as_deref(),
                    right_label.as_deref(),
                );
                let load = prefetch_file_load(notifier.clone(), &specs);
                PrefetchedTargetWork::FileLoad {
                    title,
                    specs,
                    load,
                    fixed_window_title: true,
                }
            }
            LaunchTarget::Dirs { left, right } => {
                let options = DirCompareOptions {
                    quick_stat: settings.dir_diff.quick_stat,
                    file_filters: Arc::new(CompiledFileFilters::compile(&settings.file_filters)),
                };
                let handle = spawn_dir_scan_with_notifier(
                    notifier.clone(),
                    left.clone(),
                    right.clone(),
                    options.clone(),
                );
                PrefetchedTargetWork::DirScan { options, handle }
            }
            LaunchTarget::GitLog { repo_root, subdir } => {
                let handle =
                    spawn_git_log_stream(notifier.clone(), repo_root.clone(), subdir.clone());
                PrefetchedTargetWork::GitLog {
                    repo_root: repo_root.clone(),
                    subdir: subdir.clone(),
                    handle,
                }
            }
            #[cfg(test)]
            LaunchTarget::GitDiff(request) => {
                let handle = spawn_git_scan_with_notifier(notifier.clone(), request.clone());
                PrefetchedTargetWork::GitScan {
                    request: Box::new(request.clone()),
                    pending_cli: None,
                    handle,
                }
            }
            LaunchTarget::GitDiffDeferred(spec) => {
                let request = spec.placeholder_request();
                let handle = spawn_deferred_git_diff_scan(notifier.clone(), spec.clone());
                PrefetchedTargetWork::GitScan {
                    request: Box::new(request),
                    pending_cli: Some(spec.clone()),
                    handle,
                }
            }
        };
        Self {
            notifier,
            dpi,
            fonts,
            work,
        }
    }
}

impl LaunchTarget {
    pub fn from_cli(
        paths: Vec<PathBuf>,
        labels: Vec<String>,
        output: Option<PathBuf>,
    ) -> Result<Self, String> {
        let cwd = std::env::current_dir().ok();
        Self::from_cli_with_cwd(paths, labels, output, cwd.as_deref())
    }

    /// Opens the Git commit log for an existing directory inside a Git repository,
    /// scoping commits to the directory when it is a subdirectory of the repo root.
    fn git_log_for_dir(dir: &Path) -> Result<Self, String> {
        if dir.as_os_str().is_empty() {
            return Err("Repository path must not be empty.".into());
        }
        if !dir.exists() {
            return Err(format!("Path does not exist: {}", dir.display()));
        }
        if !dir.is_dir() {
            return Err(format!(
                "Git log requires a Git repository directory: {}",
                dir.display()
            ));
        }
        let repo_root = find_repo_root(dir)?;
        let canon_target = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let subdir = repo_relative_path(&repo_root, &canon_target)
            .ok()
            .filter(|rel| !rel.as_os_str().is_empty() && rel != Path::new("."));
        Ok(Self::GitLog { repo_root, subdir })
    }

    fn reject_file_diff_options(labels: &[String], output: Option<&PathBuf>) -> Result<(), String> {
        if !labels.is_empty() || output.is_some() {
            return Err("-L/--label and -o/--output require file comparison paths.".into());
        }
        Ok(())
    }

    fn validate_file_diff_options(
        pane_count: usize,
        labels: &[String],
        output: Option<&PathBuf>,
    ) -> Result<(), String> {
        if labels.len() > pane_count {
            return Err(format!(
                "Too many -L/--label options ({} given for {pane_count} panes).",
                labels.len()
            ));
        }
        if let Some(out) = output {
            if out.as_os_str().is_empty() {
                return Err("Output path must not be empty.".into());
            }
            if out.is_dir() {
                return Err(format!("Output path is a directory: {}", out.display()));
            }
        }
        Ok(())
    }

    /// Resolves CLI paths into a `LaunchTarget`, using `cwd` to detect whether a
    /// zero-argument invocation should open the Git commit log for the enclosing
    /// repository root or fall back to the empty launcher.
    pub fn from_cli_with_cwd(
        paths: Vec<PathBuf>,
        labels: Vec<String>,
        output: Option<PathBuf>,
        cwd: Option<&Path>,
    ) -> Result<Self, String> {
        if paths.iter().any(|p| p.as_os_str().is_empty()) {
            return Err("File and folder paths must not be empty.".into());
        }
        match paths.len() {
            0 => {
                Self::reject_file_diff_options(&labels, output.as_ref())?;
                if let Some(repo_root) = cwd.and_then(try_find_repo_root) {
                    Ok(Self::GitLog {
                        repo_root,
                        subdir: None,
                    })
                } else {
                    Ok(Self::Empty)
                }
            }
            1 => {
                let p = paths.into_iter().next().unwrap();
                if !p.exists() {
                    return Err(format!("Path does not exist: {}", p.display()));
                }
                if p.is_dir() {
                    Self::reject_file_diff_options(&labels, output.as_ref())?;
                    Self::git_log_for_dir(&p)
                } else {
                    if output.is_some() {
                        return Err(
                            "-o/--output is only supported when comparing 2 or 3 files.".into(),
                        );
                    }
                    if labels.len() > 2 {
                        return Err(format!(
                            "Too many -L/--label options ({} given for 2 panes).",
                            labels.len()
                        ));
                    }
                    let mut label_iter = labels.into_iter();
                    let (left_label, right_label) = match (label_iter.next(), label_iter.next()) {
                        (None, None) => (None, None),
                        (Some(only), None) => (None, Some(only)),
                        (Some(left), Some(right)) => (Some(left), Some(right)),
                        (None, Some(_)) => unreachable!(),
                    };
                    let repo_root = find_repo_root(&p)?;
                    let rel_path = repo_relative_path(&repo_root, &p)?;
                    Ok(Self::GitFile {
                        repo_root,
                        rel_path,
                        abs_path: p,
                        left_label,
                        right_label,
                    })
                }
            }
            2 => {
                let a = &paths[0];
                let b = &paths[1];
                match (a.is_dir(), b.is_dir()) {
                    (true, true) => {
                        Self::reject_file_diff_options(&labels, output.as_ref())?;
                        Ok(Self::Dirs {
                            left: paths[0].clone(),
                            right: paths[1].clone(),
                        })
                    }
                    (false, false) => {
                        Self::validate_file_diff_options(2, &labels, output.as_ref())?;
                        Ok(Self::Files {
                            paths,
                            labels,
                            output,
                        })
                    }
                    _ => Err("Cannot compare a directory with a regular file.".into()),
                }
            }
            3 => {
                if paths.iter().any(|p| p.is_dir()) {
                    return Err("3-way comparison is supported for files only.".into());
                }
                Self::validate_file_diff_options(3, &labels, output.as_ref())?;
                Ok(Self::Files {
                    paths,
                    labels,
                    output,
                })
            }
            _ => Err("Expected 0 to 3 paths.".into()),
        }
    }

    pub fn window_title(&self) -> String {
        let cwd = std::env::current_dir().ok();
        let home = home_dir();
        self.window_title_with_env(cwd.as_deref(), home.as_deref())
    }

    fn window_title_with_env(&self, cwd: Option<&Path>, home: Option<&Path>) -> String {
        let dir = match self {
            Self::Empty => None,
            Self::Files { paths, .. } => common_parent_of_files(paths, cwd),
            Self::Dirs { left, right } => {
                let norm = [normalize_path(left, cwd), normalize_path(right, cwd)];
                common_parent_of_dirs(&norm)
            }
            Self::GitLog {
                repo_root: root, ..
            }
            | Self::GitFile {
                repo_root: root, ..
            } => Some(normalize_path(root, cwd)),
            #[cfg(test)]
            Self::GitDiff(req) => Some(normalize_path(&req.repo_root, cwd)),
            Self::GitDiffDeferred(spec) => Some(normalize_path(&spec.initial_repo_root(), cwd)),
        };
        format_window_title(dir.as_deref(), home)
    }
}

struct TabEntry {
    id: u64,
    kind: Tab,
    window_title: String,
    /// When `true`, `window_title` is pinned to a Git repository root and is not
    /// recomputed from individual pane paths after Save As.
    fixed_window_title: bool,
}

enum Tab {
    Launcher(LauncherState),
    FileDiff(Box<FileDiffTab>),
    DirDiff(Box<DirDiffTab>),
    GitVcs(Box<GitVcsTab>),
    GitLog(Box<GitLogTab>),
}

impl Tab {
    fn title(&self) -> String {
        match self {
            Self::Launcher(_) => "New Comparison".into(),
            Self::FileDiff(tab) => tab.title(),
            Self::DirDiff(tab) => tab.title().to_owned(),
            Self::GitVcs(tab) => tab.title().to_owned(),
            Self::GitLog(tab) => tab.title().to_owned(),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LauncherMode {
    TwoWayFile,
    ThreeWayFile,
    TwoWayDir,
    GitRepo,
}

struct LauncherState {
    mode: LauncherMode,
    path_a: String,
    path_b: String,
    path_c: String,
    output: String,
    error: Option<String>,
}

impl Default for LauncherState {
    fn default() -> Self {
        Self {
            mode: LauncherMode::TwoWayFile,
            path_a: String::new(),
            path_b: String::new(),
            path_c: String::new(),
            output: String::new(),
            error: None,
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
    file_diff: FileDiffSettings,
    dir_diff: DirDiffSettings,
    git_vcs: GitVcsSettings,
    ui_zoom_bits: u32,
    git_log_preview_height_bits: u32,
}

const BASE_WINDOW_TITLE: &str = "contra";
const USER_ZOOM_STEP: f32 = 0.1;

pub struct ContraApp {
    next_id: u64,
    tabs: Vec<TabEntry>,
    active: usize,
    settings: Settings,
    saved_settings: Settings,
    applied_file_filter_patterns: Vec<String>,
    applied_text_filter_patterns: Vec<String>,
    applied_trim_blank_lines: bool,
    applied_filetype_mappings: Vec<FiletypeMappingRule>,
    settings_read_only: bool,
    settings_dialog: SettingsDialog,
    font_catalog: FontCatalogState,
    font_state: FontState,
    startup_fonts_rx: Option<Receiver<StartupFontLoad>>,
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
    last_window_title: String,
    has_presented_first_frame: bool,
}

const WINDOW_RESIZE_EDGE_MARGIN: f32 = 4.0;
const WINDOW_RESIZE_CORNER_MARGIN: f32 = 10.0;
/// Top/right inset applied to unmaximized titlebar controls so the outer 3pt
/// edge stays available for North/East/NorthEast resizing while `controls_rect`
/// still protects the 3..4pt overlap against accidental `BeginResize` hits.
const TITLEBAR_RESIZE_INSET: f32 = 3.0;
const TITLEBAR_BUTTON_WIDTH: f32 = 34.0;
const TITLEBAR_MIN_HEIGHT: f32 = 28.0;

#[derive(Clone, Copy)]
enum TitlebarControl {
    Minimize,
    Maximize { maximized: bool },
    Close,
}

fn window_resize_direction(
    rect: egui::Rect,
    pos: egui::Pos2,
) -> Option<egui::viewport::ResizeDirection> {
    use egui::viewport::ResizeDirection;

    if !rect.contains(pos)
        || rect.width() <= 2.0 * WINDOW_RESIZE_EDGE_MARGIN
        || rect.height() <= 2.0 * WINDOW_RESIZE_EDGE_MARGIN
    {
        return None;
    }
    let near_left = pos.x - rect.left() <= WINDOW_RESIZE_EDGE_MARGIN;
    let near_right = rect.right() - pos.x <= WINDOW_RESIZE_EDGE_MARGIN;
    let near_top = pos.y - rect.top() <= WINDOW_RESIZE_EDGE_MARGIN;
    let near_bottom = rect.bottom() - pos.y <= WINDOW_RESIZE_EDGE_MARGIN;
    if !(near_left || near_right || near_top || near_bottom) {
        return None;
    }

    let left = near_left || ((near_top || near_bottom) && pos.x - rect.left() <= WINDOW_RESIZE_CORNER_MARGIN);
    let right =
        near_right || ((near_top || near_bottom) && rect.right() - pos.x <= WINDOW_RESIZE_CORNER_MARGIN);
    let top = near_top || ((near_left || near_right) && pos.y - rect.top() <= WINDOW_RESIZE_CORNER_MARGIN);
    let bottom = near_bottom
        || ((near_left || near_right) && rect.bottom() - pos.y <= WINDOW_RESIZE_CORNER_MARGIN);

    match (left, right, top, bottom) {
        (true, false, true, false) => Some(ResizeDirection::NorthWest),
        (false, true, true, false) => Some(ResizeDirection::NorthEast),
        (true, false, false, true) => Some(ResizeDirection::SouthWest),
        (false, true, false, true) => Some(ResizeDirection::SouthEast),
        (true, false, false, false) => Some(ResizeDirection::West),
        (false, true, false, false) => Some(ResizeDirection::East),
        (false, false, true, false) => Some(ResizeDirection::North),
        (false, false, false, true) => Some(ResizeDirection::South),
        _ => None,
    }
}

fn resize_cursor_icon(dir: egui::viewport::ResizeDirection) -> egui::CursorIcon {
    use egui::viewport::ResizeDirection;

    match dir {
        ResizeDirection::North | ResizeDirection::South => egui::CursorIcon::ResizeVertical,
        ResizeDirection::East | ResizeDirection::West => egui::CursorIcon::ResizeHorizontal,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => egui::CursorIcon::ResizeNwSe,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => egui::CursorIcon::ResizeNeSw,
    }
}

fn paint_titlebar_control_button(
    ui: &mut Ui,
    rect: egui::Rect,
    control: TitlebarControl,
    is_focused: bool,
) -> egui::Response {
    let (id_salt, tooltip) = match control {
        TitlebarControl::Minimize => ("custom_title_bar_min", "Minimize"),
        TitlebarControl::Maximize { maximized: true } => ("custom_title_bar_max", "Restore (Alt+X)"),
        TitlebarControl::Maximize { maximized: false } => {
            ("custom_title_bar_max", "Maximize (Alt+X)")
        }
        TitlebarControl::Close => ("custom_title_bar_close", "Close (Ctrl+Q)"),
    };
    let resp = ui
        .interact(rect, egui::Id::new(id_salt), egui::Sense::click())
        .on_hover_text(tooltip);

    let visuals = ui.visuals();
    let is_close = matches!(control, TitlebarControl::Close);
    let bg = if resp.is_pointer_button_down_on() {
        if is_close {
            egui::Color32::from_rgb(190, 44, 44)
        } else {
            visuals.widgets.active.weak_bg_fill
        }
    } else if resp.hovered() {
        if is_close {
            egui::Color32::from_rgb(220, 62, 62)
        } else {
            visuals.widgets.hovered.weak_bg_fill
        }
    } else {
        egui::Color32::TRANSPARENT
    };
    if bg != egui::Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 0.0, bg);
    }

    let icon_color = if is_close && (resp.hovered() || resp.is_pointer_button_down_on()) {
        egui::Color32::WHITE
    } else if is_focused || resp.hovered() {
        visuals.strong_text_color()
    } else {
        visuals.weak_text_color()
    };
    let stroke = egui::Stroke::new(1.25_f32, icon_color);
    let c = rect.center();
    let painter = ui.painter();

    match control {
        TitlebarControl::Minimize => {
            painter.line_segment(
                [egui::pos2(c.x - 4.5, c.y + 1.0), egui::pos2(c.x + 4.5, c.y + 1.0)],
                stroke,
            );
        }
        TitlebarControl::Maximize { maximized: false } => {
            painter.rect_stroke(
                egui::Rect::from_center_size(c, egui::vec2(9.0, 9.0)),
                0.0,
                stroke,
                egui::StrokeKind::Middle,
            );
        }
        TitlebarControl::Maximize { maximized: true } => {
            let front = egui::Rect::from_center_size(
                egui::pos2(c.x - 1.0, c.y + 1.0),
                egui::vec2(7.0, 7.0),
            );
            painter.rect_stroke(front, 0.0, stroke, egui::StrokeKind::Middle);
            let back = front.translate(egui::vec2(2.0, -2.0));
            painter.line_segment([egui::pos2(back.left(), back.top()), back.right_top()], stroke);
            painter.line_segment(
                [back.right_top(), egui::pos2(back.right(), back.bottom())],
                stroke,
            );
        }
        TitlebarControl::Close => {
            let r = 4.0;
            painter.line_segment(
                [egui::pos2(c.x - r, c.y - r), egui::pos2(c.x + r, c.y + r)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x - r, c.y + r), egui::pos2(c.x + r, c.y - r)],
                stroke,
            );
        }
    }
    resp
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
        let mut app = Self {
            next_id: 1,
            tabs: Vec::new(),
            active: 0,
            settings: loaded.settings,
            saved_settings,
            applied_file_filter_patterns,
            applied_text_filter_patterns,
            applied_trim_blank_lines,
            applied_filetype_mappings,
            settings_read_only: loaded.load_failed,
            settings_dialog,
            font_catalog: FontCatalogState::default(),
            font_state,
            startup_fonts_rx: prefetch.fonts,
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
            last_window_title: String::new(),
            has_presented_first_frame: false,
        };
        app.poll_startup_fonts(ctx);
        app.open_target_with_prefetch(ctx, initial, prefetch.work);
        app.last_window_title = app.active_window_title().to_owned();
        app
    }

    pub fn with_custom_titlebar(mut self, enabled: bool) -> Self {
        self.custom_titlebar = enabled;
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
            file_diff: self.settings.file_diff,
            dir_diff: self.settings.dir_diff,
            git_vcs: self.settings.git_vcs,
            ui_zoom_bits: self.settings.ui_zoom.to_bits(),
            git_log_preview_height_bits: self.settings.git_log_preview_height.to_bits(),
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

    fn poll_startup_fonts(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.startup_fonts_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(loaded) => {
                self.startup_fonts_rx = None;
                let mut changed = false;
                let mut had_error = false;
                if let Some(fallback) = loaded.fallback {
                    self.font_state.set_fallback(Some(fallback));
                    changed = true;
                }
                for (slot, entry) in FontSlot::ALL.into_iter().zip(loaded.slots) {
                    let Some((requested_family, result)) = entry else {
                        continue;
                    };
                    // Skip applying a startup face if the user already changed this slot.
                    if self.settings.font_family(slot).as_deref() != Some(requested_family.as_str())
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
                if changed {
                    self.font_state.install(ctx);
                    self.font_generation = self.font_generation.wrapping_add(1);
                }
                if changed || had_error {
                    ctx.request_repaint();
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.startup_fonts_rx = None;
            }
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
        self.tabs.push(TabEntry {
            id,
            kind,
            window_title,
            fixed_window_title,
        });
        self.active = self.tabs.len() - 1;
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
            Tab::Launcher(_) => false,
        });
        self.pending_close_id.is_some() || self.pending_quit || tab_modal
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

    fn open_dir_action(&mut self, ctx: &egui::Context, action: DirOpenAction) {
        let id = self.alloc_id();
        let present_paths: Vec<PathBuf> = action
            .left
            .iter()
            .chain(action.right.iter())
            .cloned()
            .collect();
        let window_title = window_title_for_files(&present_paths);
        let rel = action.rel_path.display().to_string();
        let make_spec = |opt: Option<PathBuf>, side_tag: &str| -> PaneSpec {
            match opt {
                Some(path) => PaneSpec {
                    label: format!("{side_tag}: {rel}"),
                    path: Some(path.clone()),
                    save_path: Some(path.clone()),
                    source: PaneSource::File(path),
                    reload_source: None,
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
        let specs = vec![make_spec(action.left, "L"), make_spec(action.right, "R")];
        let tab = self.new_file_diff_tab(ctx, id, rel, specs);
        self.push_tab(id, Tab::FileDiff(Box::new(tab)), window_title, false);
    }

    fn open_git_action(&mut self, ctx: &egui::Context, action: GitOpenAction) {
        let id = self.alloc_id();
        let GitOpenAction { left, right, entry } = action;
        let window_title = window_title_for_dir(&entry.repo_root);
        let title = entry.tree_path.display().to_string();
        let specs = git_entry_specs(&left, &right, &entry);
        let tab = self.new_file_diff_tab(ctx, id, title, specs);
        self.push_tab(id, Tab::FileDiff(Box::new(tab)), window_title, true);
    }

    fn open_git_log_diff(&mut self, ctx: &egui::Context, action: GitLogOpenDiff) {
        let id = self.alloc_id();
        let window_title = window_title_for_dir(&action.request.repo_root);
        let tab = GitVcsTab::new(ctx, id, action.request, &self.settings.git_vcs);
        self.push_tab(id, Tab::GitVcs(Box::new(tab)), window_title, true);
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

    fn handle_window_shortcuts(&mut self, ctx: &egui::Context) {
        #[derive(Clone, Copy)]
        enum WinAction {
            Quit,
            NewTab,
            CloseTab,
            ToggleFullscreen,
            ToggleMaximize,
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
        const BINDINGS: &[(Modifiers, Key, WinAction)] = &[
            (CMD, Key::Q, WinAction::Quit),
            (CMD, Key::N, WinAction::NewTab),
            (CMD, Key::W, WinAction::CloseTab),
            (NONE, Key::F11, WinAction::ToggleFullscreen),
            (ALT, Key::X, WinAction::ToggleMaximize),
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
                self.push_launcher_tab();
            }
            Some(WinAction::CloseTab) => self.request_close_tab(ctx, self.active),
            Some(WinAction::ToggleFullscreen) => {
                self.is_fullscreen = !self.is_fullscreen(ctx);
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.is_fullscreen));
            }
            Some(WinAction::ToggleMaximize) => self.toggle_maximize(ctx),
            Some(WinAction::OpenShortcuts) => {
                surrender_focus_and_popups(ctx);
                self.font_catalog.retry_if_failed(ctx);
                self.settings_dialog.open_shortcuts();
            }
            Some(WinAction::StepTab(delta)) if !self.tabs.is_empty() => {
                let max_idx = self.tabs.len().saturating_sub(1) as isize;
                let next = (self.active as isize + delta).clamp(0, max_idx) as usize;
                if next != self.active {
                    self.active = next;
                    self.focus_active_file_tab();
                }
            }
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
                self.active = idx;
                self.focus_active_file_tab();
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
        self.focus_active_file_tab();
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
    fn show_custom_title_bar(&mut self, ctx: &egui::Context) -> Option<egui::Rect> {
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
                        ui.add(
                            egui::Label::new(RichText::new(&title).color(title_color))
                                .truncate()
                                .selectable(false),
                        );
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
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
        }
        controls_rect
    }

    /// Handles outer-edge resize cursors, `ViewportCommand::BeginResize`, and a
    /// subtle 1px frame outline when using the in-app borderless window chrome.
    fn handle_window_resize_borders(
        &self,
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
                ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
            }
        }
    }

    fn show_tab_bar(&mut self, ctx: &egui::Context) {
        let mut select_idx = None;
        let mut close_idx = None;
        let mut add_launcher = false;
        let mut toggle_settings = false;
        let modal_open = self.has_modal_open();
        TopBottomPanel::top("tab_bar").show(ctx, |ui| {
            ui.add_enabled_ui(!modal_open, |ui| {
                ui.horizontal(|ui| {
                    for (i, entry) in self.tabs.iter().enumerate() {
                        let selected = i == self.active;
                        if ui.selectable_label(selected, entry.kind.title()).clicked() {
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
                    if ui.button("+").on_hover_text("New comparison (Ctrl+N)").clicked() {
                        add_launcher = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .selectable_label(self.settings_dialog.open, "Settings")
                            .on_hover_text(
                                "Open or close application settings (theme, fonts, editor, filters, shortcuts)",
                            )
                            .clicked()
                        {
                            toggle_settings = true;
                        }
                    });
                });
            });
        });
        if !self.allow_close {
            let mut switched_tab = false;
            if let Some(idx) = select_idx {
                self.active = idx;
                switched_tab = true;
            }
            if toggle_settings {
                if self.settings_dialog.open {
                    self.settings_dialog.open = false;
                    switched_tab = true;
                } else {
                    surrender_focus_and_popups(ctx);
                    self.font_catalog.retry_if_failed(ctx);
                    self.settings_dialog.open();
                }
            }
            if switched_tab {
                self.focus_active_file_tab();
            }
            if let Some(idx) = close_idx {
                self.request_close_tab(ctx, idx);
            }
            if add_launcher && !self.allow_close {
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
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            self.poll_tab_mutations(ctx);
            if let Some(idx) = self.tabs.iter().position(|t| t.kind.has_active_mutation()) {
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

        if !self.has_modal_open() && !self.allow_close {
            self.handle_window_shortcuts(ctx);
        }

        let prefs_before = self.prefs_snapshot();
        self.capture_window_size(ctx);

        let titlebar_controls_rect = if self.custom_titlebar {
            self.show_custom_title_bar(ctx)
        } else {
            None
        };
        self.show_tab_bar(ctx);
        // Re-evaluate after the tab bar so clicking a dirty tab's close button hides
        // the Settings dialog in the same frame the confirmation window opens.
        let modal_open = self.has_modal_open();

        let palette = Palette::for_theme(self.settings.theme)
            .with_diff_color_strength(self.settings.diff_color_strength);
        let settings_was_open = self.settings_dialog.open;
        let ui_toolbar_was_open = matches!(
            self.tabs.get(self.active).map(|e| &e.kind),
            Some(Tab::FileDiff(file_tab)) if file_tab.is_ui_toolbar_open()
        );
        if settings_was_open {
            self.font_catalog.ensure_scan_started(ctx);
        }
        self.poll_startup_fonts(ctx);
        self.font_catalog.poll();
        let tab_shortcuts_enabled = !modal_open && !settings_was_open && !self.allow_close;
        let mut dir_action = None;
        let mut git_action = None;
        let mut git_log_action = None;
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
            if let Some(action) = dir_action {
                self.open_dir_action(ctx, action);
            }
            if let Some(action) = git_action {
                self.open_git_action(ctx, action);
            }
            if let Some(action) = git_log_action {
                self.open_git_log_diff(ctx, action);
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
                    Tab::Launcher(_) => {}
                }
            }
        }
        self.show_unsaved_dialog(ctx);
        if !self.allow_close {
            self.handle_zoom_shortcuts(ctx);
        }
        if self.prefs_dirty && !dialog_status.defer_persist {
            self.persist_settings();
        }
        self.sync_window_title(ctx);
        if self.custom_titlebar {
            self.handle_window_resize_borders(ctx, titlebar_controls_rect);
        }
    }
}

impl eframe::App for ContraApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update_ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.prefs_dirty || self.window_size_dirty {
            self.persist_settings();
        }
    }
}

fn surrender_focus_and_popups(ctx: &egui::Context) {
    ctx.memory_mut(|m| {
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
        m.close_popup();
    });
}

fn show_launcher(ui: &mut Ui, state: &mut LauncherState, allow_enter: bool) -> Option<LaunchTarget> {
    let mut launch = None;
    ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.set_max_width(560.0);
                if crate::icon::show_app_icon(ui, 56.0).is_some() {
                    ui.add_space(10.0);
                }
                ui.heading("contra — New Comparison");
                ui.add_space(12.0);
                let mut mode_clicked = false;
                ui.horizontal(|ui| {
                    mode_clicked |= ui
                        .selectable_value(&mut state.mode, LauncherMode::TwoWayFile, "2-way File")
                        .clicked();
                    mode_clicked |= ui
                        .selectable_value(
                            &mut state.mode,
                            LauncherMode::ThreeWayFile,
                            "3-way File",
                        )
                        .clicked();
                    mode_clicked |= ui
                        .selectable_value(
                            &mut state.mode,
                            LauncherMode::TwoWayDir,
                            "Directory Diff",
                        )
                        .clicked();
                    mode_clicked |= ui
                        .selectable_value(&mut state.mode, LauncherMode::GitRepo, "Git Log")
                        .clicked();
                });
                ui.add_space(12.0);

                match state.mode {
                    LauncherMode::TwoWayFile => {
                        path_row(ui, "Left file:", &mut state.path_a);
                        path_row(ui, "Right file:", &mut state.path_b);
                    }
                    LauncherMode::ThreeWayFile => {
                        path_row(ui, "Left file:", &mut state.path_a);
                        path_row(ui, "Middle / Base:", &mut state.path_b);
                        path_row(ui, "Right file:", &mut state.path_c);
                        path_row(ui, "Output (optional):", &mut state.output);
                    }
                    LauncherMode::TwoWayDir => {
                        path_row(ui, "Left folder:", &mut state.path_a);
                        path_row(ui, "Right folder:", &mut state.path_b);
                    }
                    LauncherMode::GitRepo => {
                        path_row(ui, "Repo path:", &mut state.path_a);
                    }
                }

                ui.add_space(12.0);
                let submit = ui.button("Compare").clicked()
                    || (allow_enter && !mode_clicked && ui.input(|i| i.key_pressed(Key::Enter)));
                if submit {
                    let trimmed = |s: &str| PathBuf::from(s.trim());
                    let result = match state.mode {
                        LauncherMode::TwoWayFile => LaunchTarget::from_cli(
                            vec![trimmed(&state.path_a), trimmed(&state.path_b)],
                            vec![],
                            None,
                        ),
                        LauncherMode::ThreeWayFile => {
                            let out = (!state.output.trim().is_empty())
                                .then(|| trimmed(&state.output));
                            LaunchTarget::from_cli(
                                vec![
                                    trimmed(&state.path_a),
                                    trimmed(&state.path_b),
                                    trimmed(&state.path_c),
                                ],
                                vec![],
                                out,
                            )
                        }
                        LauncherMode::TwoWayDir => {
                            let l = trimmed(&state.path_a);
                            let r = trimmed(&state.path_b);
                            if !l.is_dir() || !r.is_dir() {
                                Err("Both paths must be existing directories.".into())
                            } else {
                                Ok(LaunchTarget::Dirs { left: l, right: r })
                            }
                        }
                        LauncherMode::GitRepo => {
                            if state.path_a.trim().is_empty() {
                                find_repo_root(Path::new(".")).map(|repo_root| {
                                    LaunchTarget::GitLog {
                                        repo_root,
                                        subdir: None,
                                    }
                                })
                            } else {
                                LaunchTarget::git_log_for_dir(&trimmed(&state.path_a))
                            }
                        }
                    };
                    match result {
                        Ok(target) => {
                            state.error = None;
                            launch = Some(target);
                        }
                        Err(err) => state.error = Some(err),
                    }
                }
                if let Some(err) = &state.error {
                    ui.add_space(8.0);
                    ui.colored_label(ui.visuals().error_fg_color, err);
                }
            });
            ui.add_space(16.0);
        });
    launch
}

fn path_row(ui: &mut Ui, label: &str, value: &mut String) {
    ui.horizontal(|ui| {
        ui.add_sized([120.0, 22.0], egui::Label::new(RichText::new(label)));
        ui.add(TextEdit::singleline(value).desired_width(420.0));
    });
    ui.add_space(4.0);
}

fn build_git_pane_spec(
    side: &GitSide,
    repo_root: &std::path::Path,
    path_in_side: &std::path::Path,
    present: bool,
    syntax_hint: &std::path::Path,
    worktree_match: Option<PathBuf>,
) -> PaneSpec {
    match side {
        GitSide::Worktree => {
            let abs_work = repo_root.join(path_in_side);
            let (source, reload_source) = match std::fs::metadata(&abs_work) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
                    PaneSource::Empty {
                        notice: Some("Deleted in working tree.".into()),
                        read_only: false,
                    },
                    Some(PaneSource::File(abs_work.clone())),
                ),
                _ => (PaneSource::File(abs_work.clone()), None),
            };
            PaneSpec {
                label: path_in_side.display().to_string(),
                path: Some(abs_work.clone()),
                save_path: Some(abs_work),
                source,
                reload_source,
            }
        }
        GitSide::Tree { .. } | GitSide::Index => {
            let side_label = side.label();
            let prefix = side.blob_prefix().unwrap_or_default();
            let path_display = path_in_side.display();
            let missing_notice = format!("File does not exist in {side_label}.");
            let blob_source = PaneSource::GitBlob {
                repo_root: repo_root.to_path_buf(),
                spec: git_blob_spec(&prefix, path_in_side),
                syntax_hint: syntax_hint.to_path_buf(),
                missing_notice: missing_notice.clone(),
                worktree_match,
            };
            let (source, reload_source) = if present {
                (blob_source, None)
            } else {
                (
                    PaneSource::Empty {
                        notice: Some(missing_notice),
                        read_only: true,
                    },
                    Some(blob_source),
                )
            };
            PaneSpec {
                label: format!("{side_label}:{path_display}"),
                path: None,
                save_path: None,
                source,
                reload_source,
            }
        }
    }
}

fn build_file_pane_specs(
    paths: &[PathBuf],
    labels: &[String],
    output: Option<&PathBuf>,
) -> (String, Vec<PaneSpec>) {
    let count = paths.len();
    let mut specs = Vec::with_capacity(count);
    let mut names = Vec::with_capacity(count);
    for (i, path) in paths.iter().enumerate() {
        let label = labels
            .get(i)
            .cloned()
            .unwrap_or_else(|| crate::path_display_name(path));
        names.push(label.clone());
        let save_path = if count == 3 && i == 1 {
            output.cloned().or_else(|| Some(path.clone()))
        } else if count == 2 && i == 1 && output.is_some() {
            output.cloned()
        } else {
            Some(path.clone())
        };
        let (source, reload_source) = match std::fs::metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
                PaneSource::Empty {
                    notice: Some(format!("New file (does not exist yet): {}", path.display())),
                    read_only: false,
                },
                Some(PaneSource::File(path.clone())),
            ),
            _ => (PaneSource::File(path.clone()), None),
        };
        specs.push(PaneSpec {
            label,
            path: Some(path.clone()),
            save_path,
            source,
            reload_source,
        });
    }
    (names.join(" | "), specs)
}

fn build_git_file_pane_specs(
    repo_root: &Path,
    rel_path: &Path,
    abs_path: &Path,
    left_label: Option<&str>,
    right_label: Option<&str>,
) -> (String, Vec<PaneSpec>) {
    let rel_display = rel_path.display().to_string();
    let left_label = left_label
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HEAD:{rel_display}"));
    let right_label = right_label
        .map(str::to_owned)
        .unwrap_or_else(|| rel_display.clone());
    let specs = vec![
        PaneSpec {
            label: left_label,
            path: None,
            save_path: None,
            source: PaneSource::GitBlob {
                repo_root: repo_root.to_path_buf(),
                spec: git_blob_spec("HEAD:", rel_path),
                syntax_hint: abs_path.to_path_buf(),
                missing_notice: "File does not exist in HEAD.".into(),
                worktree_match: None,
            },
            reload_source: None,
        },
        PaneSpec {
            label: right_label,
            path: Some(abs_path.to_path_buf()),
            save_path: Some(abs_path.to_path_buf()),
            source: PaneSource::File(abs_path.to_path_buf()),
            reload_source: None,
        },
    ];
    (format!("HEAD <> {rel_display}"), specs)
}

fn git_entry_specs(left: &GitSide, right: &GitSide, entry: &GitEntry) -> Vec<PaneSpec> {
    let abs_work = entry.abs_worktree_path();
    if entry.kind == GitStatusKind::Conflicted && right.is_worktree() {
        let rel = &entry.rel_path;
        let rel_display = rel.display();
        let mut merged = build_git_pane_spec(
            right,
            &entry.repo_root,
            rel,
            entry.right_present,
            &abs_work,
            None,
        );
        merged.label = format!("MERGED ({rel_display})");
        return vec![
            PaneSpec {
                label: format!("OURS (:2:{rel_display})"),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: entry.repo_root.clone(),
                    spec: git_blob_spec(":2:", rel),
                    syntax_hint: abs_work.clone(),
                    missing_notice: "No 'ours' stage (:2:) blob.".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
            merged,
            PaneSpec {
                label: format!("THEIRS (:3:{rel_display})"),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: entry.repo_root.clone(),
                    spec: git_blob_spec(":3:", rel),
                    syntax_hint: abs_work,
                    missing_notice: "No 'theirs' stage (:3:) blob.".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
        ];
    }

    let left_hint = entry.repo_root.join(entry.left_path());
    let left_spec = build_git_pane_spec(
        left,
        &entry.repo_root,
        entry.left_path(),
        entry.left_present,
        &left_hint,
        None,
    );
    let right_worktree_match =
        (!right.is_worktree() && entry.right_present && !entry.right_is_symlink)
            .then(|| abs_work.clone());
    let right_spec = build_git_pane_spec(
        right,
        &entry.repo_root,
        &entry.rel_path,
        entry.right_present,
        &abs_work,
        right_worktree_match,
    );
    vec![left_spec, right_spec]
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn common_parent_of_dirs(dirs: &[PathBuf]) -> Option<PathBuf> {
    fn components_of(p: &Path) -> Vec<Component<'_>> {
        p.components()
            .filter(|c| !matches!(c, Component::CurDir))
            .collect()
    }
    let mut iter = dirs.iter();
    let first = iter.next()?;
    let mut prefix = components_of(first);
    let mut all_relative_non_parent =
        !matches!(prefix.first(), Some(Component::RootDir | Component::Prefix(_) | Component::ParentDir));
    for dir in iter {
        let comps = components_of(dir);
        if matches!(
            comps.first(),
            Some(Component::RootDir | Component::Prefix(_) | Component::ParentDir)
        ) {
            all_relative_non_parent = false;
        }
        let common_len = prefix
            .iter()
            .zip(comps.iter())
            .take_while(|(a, b)| **a == **b)
            .count();
        prefix.truncate(common_len);
        if prefix.is_empty() && !all_relative_non_parent {
            return None;
        }
    }
    if prefix.is_empty() {
        all_relative_non_parent.then(|| PathBuf::from("."))
    } else {
        Some(prefix.iter().collect())
    }
}

fn common_parent_of_files(paths: &[PathBuf], cwd: Option<&Path>) -> Option<PathBuf> {
    let parents: Vec<PathBuf> = paths
        .iter()
        .map(|p| {
            let norm = normalize_path(p, cwd);
            let parent = norm.parent().unwrap_or(&norm);
            if parent.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                parent.to_path_buf()
            }
        })
        .collect();
    common_parent_of_dirs(&parents)
}

fn format_window_title(dir: Option<&Path>, home: Option<&Path>) -> String {
    let Some(dir) = dir else {
        return BASE_WINDOW_TITLE.into();
    };
    let display = if let Some(home) = home.filter(|h| h.is_absolute()) {
        let norm_home = normalize_path(home, None);
        if norm_home.parent().is_some() {
            if let Ok(rel) = dir.strip_prefix(&norm_home) {
                if rel.as_os_str().is_empty() {
                    "~".into()
                } else {
                    Path::new("~").join(rel).display().to_string()
                }
            } else {
                dir.display().to_string()
            }
        } else {
            dir.display().to_string()
        }
    } else {
        dir.display().to_string()
    };
    format!("{BASE_WINDOW_TITLE} [{display}]")
}

fn window_title_for_dir(dir: &Path) -> String {
    let cwd = std::env::current_dir().ok();
    let home = home_dir();
    let norm = normalize_path(dir, cwd.as_deref());
    format_window_title(Some(&norm), home.as_deref())
}

fn window_title_for_files(paths: &[PathBuf]) -> String {
    let cwd = std::env::current_dir().ok();
    let home = home_dir();
    let dir = common_parent_of_files(paths, cwd.as_deref());
    format_window_title(dir.as_deref(), home.as_deref())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_zoom_steps_relative_to_base_scale_without_dead_boundary_steps() {
        let base = 1.5;
        let zoomed_in = step_user_zoom(base, 1.0, USER_ZOOM_STEP);
        assert!((zoomed_in - 1.1).abs() < 1e-6);
        let zoomed_back = step_user_zoom(base, zoomed_in, -USER_ZOOM_STEP);
        assert!((zoomed_back - 1.0).abs() < 1e-6);

        let max_zoom = MAX_UI_ZOOM / base;
        let clamped_high = step_user_zoom(base, max_zoom, USER_ZOOM_STEP);
        assert!((clamped_high - max_zoom).abs() < 1e-6);
        let stepped_down = step_user_zoom(base, clamped_high, -USER_ZOOM_STEP);
        assert!(stepped_down < clamped_high);
        assert!((base * stepped_down) < MAX_UI_ZOOM);

        // At base_scale=1.0, zoom caps cleanly at [MIN_UI_ZOOM, MAX_UI_ZOOM] (0.1..=4.0).
        assert!((step_user_zoom(1.0, 0.2, -USER_ZOOM_STEP) - MIN_UI_ZOOM).abs() < 1e-6);
        assert!((step_user_zoom(1.0, MIN_UI_ZOOM, -USER_ZOOM_STEP) - MIN_UI_ZOOM).abs() < 1e-6);
        assert!((step_user_zoom(1.0, 3.9, USER_ZOOM_STEP) - MAX_UI_ZOOM).abs() < 1e-6);
        assert!((step_user_zoom(1.0, MAX_UI_ZOOM, USER_ZOOM_STEP) - MAX_UI_ZOOM).abs() < 1e-6);

        // Pressing zoom further into an already-saturated direction leaves an out-of-range
        // persisted zoom untouched, while stepping inward responds immediately with no dead step.
        assert_eq!(
            step_user_zoom(base, MAX_UI_ZOOM, USER_ZOOM_STEP).to_bits(),
            MAX_UI_ZOOM.to_bits()
        );
        assert_eq!(
            step_user_zoom(0.5, MIN_UI_ZOOM, -USER_ZOOM_STEP).to_bits(),
            MIN_UI_ZOOM.to_bits()
        );
        let stepped_from_overshoot = step_user_zoom(base, MAX_UI_ZOOM, -USER_ZOOM_STEP);
        assert!((base * stepped_from_overshoot) < MAX_UI_ZOOM);
    }

    #[test]
    fn contra_app_initializes_zoom_factor_from_base_scale_and_persisted_zoom() {
        let ctx = egui::Context::default();
        let _app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.5);
        assert_eq!(ctx.zoom_factor(), 1.5);
        assert!(!ctx.options(|o| o.zoom_with_keyboard));

        let ctx_saved = egui::Context::default();
        let mut loaded_saved = test_loaded_settings();
        loaded_saved.settings.ui_zoom = 1.2;
        let _app_saved = ContraApp::new(&ctx_saved, LaunchTarget::Empty, loaded_saved, 1.5);
        assert!((ctx_saved.zoom_factor() - 1.8).abs() < 1e-5);

        // Effective zoom is capped at MAX_UI_ZOOM even when base_scale * ui_zoom exceeds it.
        let ctx_capped = egui::Context::default();
        let mut loaded_capped = test_loaded_settings();
        loaded_capped.settings.ui_zoom = MAX_UI_ZOOM;
        let _app_capped = ContraApp::new(&ctx_capped, LaunchTarget::Empty, loaded_capped, 1.5);
        assert!((ctx_capped.zoom_factor() - MAX_UI_ZOOM).abs() < 1e-5);

        for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let ctx = egui::Context::default();
            let _app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), invalid);
            assert_eq!(ctx.zoom_factor(), 1.0);
        }
    }

    #[test]
    fn zoom_shortcuts_scale_reset_and_mark_persisted_zoom_dirty() {
        let ctx = egui::Context::default();
        let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.5);

        let send_ctrl_key = |ctx: &egui::Context, app: &mut ContraApp, key: Key| {
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::COMMAND,
                }],
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                app.handle_zoom_shortcuts(ctx);
            });
            // Run one follow-up pass so Context::begin_pass applies queued set_zoom_factor.
            let _ = ctx.run(egui::RawInput::default(), |_| {});
        };

        send_ctrl_key(&ctx, &mut app, Key::Equals);
        assert!((ctx.zoom_factor() - 1.65).abs() < 1e-5);
        assert!((app.settings.ui_zoom - 1.1).abs() < 1e-6);
        assert!(app.prefs_dirty);

        app.prefs_dirty = false;
        send_ctrl_key(&ctx, &mut app, Key::Minus);
        assert!((ctx.zoom_factor() - 1.5).abs() < 1e-5);
        assert!((app.settings.ui_zoom - 1.0).abs() < 1e-6);
        assert!(app.prefs_dirty);

        app.prefs_dirty = false;
        send_ctrl_key(&ctx, &mut app, Key::Minus);
        assert!((ctx.zoom_factor() - 1.35).abs() < 1e-5);
        assert!((app.settings.ui_zoom - 0.9).abs() < 1e-6);
        assert!(app.prefs_dirty);

        app.prefs_dirty = false;
        send_ctrl_key(&ctx, &mut app, Key::Num0);
        assert!((ctx.zoom_factor() - 1.5).abs() < 1e-5);
        assert!((app.settings.ui_zoom - DEFAULT_UI_ZOOM).abs() < 1e-6);
        assert!(app.prefs_dirty);

        // Resetting again when already at default does not re-dirty settings.
        app.prefs_dirty = false;
        send_ctrl_key(&ctx, &mut app, Key::Num0);
        assert!(!app.prefs_dirty);

        // AltGr+0 (Ctrl+Alt+0, e.g. typing `}` on European keyboards) must not reset zoom.
        app.settings.ui_zoom = 1.2;
        ctx.set_zoom_factor(effective_zoom(1.5, 1.2));
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        app.prefs_dirty = false;
        let altgr_zero = egui::RawInput {
            events: vec![
                egui::Event::Key {
                    key: Key::Num0,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::COMMAND.plus(Modifiers::ALT),
                },
                egui::Event::Text("}".into()),
            ],
            ..Default::default()
        };
        let _ = ctx.run(altgr_zero, |ctx| {
            app.handle_zoom_shortcuts(ctx);
        });
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        assert!((app.settings.ui_zoom - 1.2).abs() < 1e-6);
        assert!(!app.prefs_dirty);
    }

    #[test]
    fn capture_window_size_skips_stale_inner_rect_on_zoom_transition_frame() {
        let ctx = egui::Context::default();
        let mut loaded = test_loaded_settings();
        loaded.settings.window_size = [1200.0, 800.0];
        let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.0);

        // Queue a zoom change from 1.0 -> 2.0 (takes effect in begin_pass of the next frame).
        ctx.set_zoom_factor(2.0);

        // Simulate the transition frame where egui-winit computed `vp.inner_rect` at the old
        // zoom (1.0 -> 1200x800 points) before `begin_pass` switched `zoom_factor` to 2.0.
        let mut stale_input = egui::RawInput::default();
        stale_input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .inner_rect = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1200.0, 800.0),
        ));
        let _ = ctx.run(stale_input, |ctx| {
            app.capture_window_size(ctx);
        });
        assert_eq!(app.settings.window_size, [1200.0, 800.0]);
        assert!(!app.window_size_dirty);

        // On the following steady-state frame (`inner_rect` computed at zoom 2.0 -> 700x450 pts
        // for a 1400x900 logical window), resizing is captured accurately.
        let mut steady_input = egui::RawInput::default();
        steady_input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .inner_rect = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(700.0, 450.0),
        ));
        let _ = ctx.run(steady_input, |ctx| {
            app.capture_window_size(ctx);
        });
        assert_eq!(app.settings.window_size, [1400.0, 900.0]);
        assert!(app.window_size_dirty);
    }

    #[test]
    fn tab_navigation_move_and_fullscreen_shortcuts_work() {
        let ctx = egui::Context::default();
        let loaded = LoadedSettings {
            settings: Settings::default(),
            load_failed: false,
        };
        let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.0);
        app.push_launcher_tab();
        app.push_launcher_tab();
        let ids: Vec<u64> = app.tabs.iter().map(|t| t.id).collect();
        assert_eq!(app.active, 2);

        let send = |ctx: &egui::Context, app: &mut ContraApp, modifiers: Modifiers, key: Key| {
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                app.handle_window_shortcuts(ctx);
            });
        };

        // Ctrl+Alt+PageUp / PageDown step across tabs.
        let cmd_alt = Modifiers::COMMAND.plus(Modifiers::ALT);
        send(&ctx, &mut app, cmd_alt, Key::PageUp);
        assert_eq!(app.active, 1);
        send(&ctx, &mut app, cmd_alt, Key::PageDown);
        assert_eq!(app.active, 2);

        // Shift+Ctrl+Alt+PageUp / PageDown reorder the active tab.
        let cmd_alt_shift = cmd_alt.plus(Modifiers::SHIFT);
        send(&ctx, &mut app, cmd_alt_shift, Key::PageUp);
        assert_eq!(app.active, 1);
        assert_eq!(app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), vec![ids[0], ids[2], ids[1]]);
        send(&ctx, &mut app, cmd_alt_shift, Key::PageDown);
        assert_eq!(app.active, 2);
        assert_eq!(app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), ids);

        // F11 toggles fullscreen state.
        assert!(!app.is_fullscreen);
        send(&ctx, &mut app, Modifiers::NONE, Key::F11);
        assert!(app.is_fullscreen);
        send(&ctx, &mut app, Modifiers::NONE, Key::F11);
        assert!(!app.is_fullscreen);

        // Alt+X toggles maximized state, and exits fullscreen into maximized when fullscreen.
        assert!(!app.is_maximized);
        send(&ctx, &mut app, Modifiers::ALT, Key::X);
        assert!(app.is_maximized);
        send(&ctx, &mut app, Modifiers::ALT, Key::X);
        assert!(!app.is_maximized);
        send(&ctx, &mut app, Modifiers::NONE, Key::F11);
        assert!(app.is_fullscreen);
        send(&ctx, &mut app, Modifiers::ALT, Key::X);
        assert!(!app.is_fullscreen);
        assert!(app.is_maximized);

        // Ctrl+? (Shift+Ctrl+/) opens Settings directly on the Shortcuts tab; plain Ctrl+/ does not.
        let cmd_shift = Modifiers::COMMAND.plus(Modifiers::SHIFT);
        assert!(!app.settings_dialog.open);
        send(&ctx, &mut app, Modifiers::COMMAND, Key::Slash);
        assert!(!app.settings_dialog.open);

        for (mods, key) in [
            (cmd_shift, Key::Slash),
            (cmd_shift, Key::Questionmark),
            (Modifiers::COMMAND, Key::Questionmark),
        ] {
            app.settings_dialog = SettingsDialog::default();
            send(&ctx, &mut app, mods, key);
            assert!(app.settings_dialog.open);
            assert!(app.settings_dialog.is_shortcuts_tab_active());
        }

        // Pressing Shift+Ctrl+/ while Settings is open on another tab switches to Shortcuts,
        // while tab-management shortcuts (Ctrl+N, Ctrl+W, Alt+1..0) are blocked behind Settings.
        app.settings_dialog = SettingsDialog::default();
        app.settings_dialog.open();
        let tab_count_before = app.tabs.len();
        send(&ctx, &mut app, Modifiers::COMMAND, Key::N);
        assert_eq!(app.tabs.len(), tab_count_before);
        send(&ctx, &mut app, Modifiers::COMMAND, Key::W);
        assert_eq!(app.tabs.len(), tab_count_before);
        assert!(!app.settings_dialog.is_shortcuts_tab_active());
        send(&ctx, &mut app, cmd_shift, Key::Slash);
        assert!(app.settings_dialog.open);
        assert!(app.settings_dialog.is_shortcuts_tab_active());
        app.settings_dialog.open = false;

        // Escape dismisses the unsaved-changes confirmation dialog.
        app.pending_quit = true;
        assert!(app.has_modal_open());
        let esc_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(esc_input, |ctx| {
            app.show_unsaved_dialog(ctx);
        });
        assert!(!app.pending_quit);
        assert!(!app.has_modal_open());
    }

    #[test]
    fn git_entry_specs_pairs_renamed_paths_and_sets_right_worktree_match() {
        let entry = GitEntry {
            repo_root: PathBuf::from("/repo"),
            tree_path: PathBuf::from("src/new.rs"),
            rel_path: PathBuf::from("src/new.rs"),
            orig_path: Some(PathBuf::from("src/old.rs")),
            status_code: "R95".into(),
            similarity: Some(95),
            kind: GitStatusKind::Renamed,
            left_present: true,
            right_present: true,
            right_is_symlink: false,
        };
        let left = GitSide::Tree {
            rev: "abc1234".into(),
            label: "abc1234".into(),
        };
        let right = GitSide::Tree {
            rev: "def5678".into(),
            label: "def5678".into(),
        };
        let specs = git_entry_specs(&left, &right, &entry);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].label, "abc1234:src/old.rs");
        assert!(specs[0].save_path.is_none());
        assert_eq!(specs[1].label, "def5678:src/new.rs");
        assert!(specs[1].save_path.is_none());
        assert!(matches!(
            specs[0].source,
            PaneSource::GitBlob {
                worktree_match: None,
                ..
            }
        ));
        assert!(matches!(
            &specs[1].source,
            PaneSource::GitBlob {
                worktree_match: Some(p),
                ..
            } if p == std::path::Path::new("/repo/src/new.rs")
        ));

        // Added files on the right also allow worktree matching (both Tree and Index).
        let added = GitEntry {
            repo_root: PathBuf::from("/repo"),
            tree_path: PathBuf::from("src/added.rs"),
            rel_path: PathBuf::from("src/added.rs"),
            orig_path: None,
            status_code: "A".into(),
            similarity: None,
            kind: GitStatusKind::Added,
            left_present: false,
            right_present: true,
            right_is_symlink: false,
        };
        let added_specs = git_entry_specs(&left, &GitSide::Index, &added);
        assert!(matches!(
            added_specs[0].source,
            PaneSource::Empty { read_only: true, .. }
        ));
        assert!(matches!(
            &added_specs[1].source,
            PaneSource::GitBlob {
                worktree_match: Some(p),
                ..
            } if p == std::path::Path::new("/repo/src/added.rs")
        ));

        // Deleted files and right-side symlinks never set worktree_match.
        let deleted = GitEntry {
            repo_root: PathBuf::from("/repo"),
            tree_path: PathBuf::from("src/gone.rs"),
            rel_path: PathBuf::from("src/gone.rs"),
            orig_path: None,
            status_code: "D".into(),
            similarity: None,
            kind: GitStatusKind::Deleted,
            left_present: true,
            right_present: false,
            right_is_symlink: false,
        };
        let deleted_specs = git_entry_specs(&left, &right, &deleted);
        assert!(matches!(
            deleted_specs[1].source,
            PaneSource::Empty { read_only: true, .. }
        ));
        assert!(matches!(
            deleted_specs[1].reload_source,
            Some(PaneSource::GitBlob {
                worktree_match: None,
                ..
            })
        ));

        let symlink_entry = GitEntry {
            repo_root: PathBuf::from("/repo"),
            tree_path: PathBuf::from("link.txt"),
            rel_path: PathBuf::from("link.txt"),
            orig_path: None,
            status_code: "T".into(),
            similarity: None,
            kind: GitStatusKind::Modified,
            left_present: true,
            right_present: true,
            right_is_symlink: true,
        };
        let sym_specs = git_entry_specs(&left, &right, &symlink_entry);
        assert!(matches!(
            sym_specs[1].source,
            PaneSource::GitBlob {
                worktree_match: None,
                ..
            }
        ));
    }

    #[test]
    fn alt_x_maximize_does_not_insert_x_into_focused_editable_pane() {
        let dir = tempfile::tempdir().unwrap();
        // Use paths that do not exist yet so both panes open synchronously as editable
        // empty buffers without waiting on the background file loader thread.
        let left_path = dir.path().join("left.txt");
        let right_path = dir.path().join("right.txt");

        let ctx = egui::Context::default();
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::Files {
                paths: vec![left_path, right_path],
                labels: Vec::new(),
                output: None,
            },
            LoadedSettings {
                settings: Settings::default(),
                load_failed: false,
            },
            1.0,
        );
        let run_frame = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                app.handle_window_shortcuts(ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    let palette = Palette::for_theme(app.settings.theme)
                        .with_diff_color_strength(app.settings.diff_color_strength);
                    let ext_editor = app.settings.external_editor_config();
                    let view_opts = crate::editor_pane::EditorViewOptions::default();
                    let mut appearance = crate::diff_view::DiffAppearance {
                        theme: &mut app.settings.theme,
                        diff_color_strength: &mut app.settings.diff_color_strength,
                        font_family: &mut app.settings.font_family,
                        font_size: &mut app.settings.font_size,
                        syntax_highlight: &mut app.settings.syntax_highlight,
                        wrap_lines: &mut app.settings.wrap_lines,
                        wrap_to_window: &mut app.settings.wrap_to_window,
                        wrap_width: &mut app.settings.wrap_width,
                        font_catalog: &app.font_catalog,
                    };
                    if let Tab::FileDiff(tab) = &mut app.tabs[0].kind {
                        tab.show(
                            ui,
                            &mut app.settings.file_diff,
                            &mut appearance,
                            &palette,
                            app.font_generation,
                            view_opts,
                            &ext_editor,
                            true,
                        );
                    }
                });
            });
        };

        // Run initial frames so the editable right pane finishes loading and acquires focus.
        run_frame(&ctx, &mut app, Vec::new());
        run_frame(&ctx, &mut app, Vec::new());

        // Simulate `egui-winit` emitting both `Event::Key(X, ALT)` and `Event::Text("x")`.
        run_frame(
            &ctx,
            &mut app,
            vec![
                egui::Event::Key {
                    key: Key::X,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::ALT,
                },
                egui::Event::Text("x".into()),
            ],
        );

        assert!(app.is_maximized);
        assert!(!app.tabs[0].kind.has_unsaved());

        // Confirm the pane actually had focus and accepts ordinary text on the next frame.
        run_frame(&ctx, &mut app, vec![egui::Event::Text("q".into())]);
        assert!(app.tabs[0].kind.has_unsaved());
    }

    #[test]
    fn window_title_formats_git_repo_and_nearest_common_parent_dirs() {
        let cwd = Path::new("/home/omakoto/src/meldrs");
        let home = Path::new("/home/omakoto");

        assert_eq!(
            LaunchTarget::Empty.window_title_with_env(Some(cwd), Some(home)),
            "contra"
        );
        assert_eq!(
            LaunchTarget::GitLog {
                repo_root: PathBuf::from("/home/omakoto/src/meldrs"),
                subdir: None,
            }
            .window_title_with_env(Some(cwd), Some(home)),
            "contra [~/src/meldrs]"
        );
        assert_eq!(
            LaunchTarget::GitLog {
                repo_root: PathBuf::from("/home/omakoto/src/meldrs"),
                subdir: Some(PathBuf::from("src")),
            }
            .window_title_with_env(Some(cwd), Some(home)),
            "contra [~/src/meldrs]"
        );
        assert_eq!(
            LaunchTarget::GitDiff(GitDiffRequest::status(PathBuf::from("/android/main/f/b")))
                .window_title_with_env(Some(cwd), Some(home)),
            "contra [/android/main/f/b]"
        );
        assert_eq!(
            LaunchTarget::GitFile {
                repo_root: PathBuf::from("/home/omakoto"),
                rel_path: PathBuf::from("notes.txt"),
                abs_path: PathBuf::from("/home/omakoto/notes.txt"),
                left_label: None,
                right_label: None,
            }
            .window_title_with_env(Some(cwd), Some(home)),
            "contra [~]"
        );

        // Sibling directories inside and outside HOME (avoiding false prefix match on home name).
        assert_eq!(
            LaunchTarget::Dirs {
                left: PathBuf::from("."),
                right: PathBuf::from("../other"),
            }
            .window_title_with_env(Some(cwd), Some(home)),
            "contra [~/src]"
        );
        assert_eq!(
            LaunchTarget::Dirs {
                left: PathBuf::from("/home/omakoto2/a"),
                right: PathBuf::from("/home/omakoto2/b"),
            }
            .window_title_with_env(Some(cwd), Some(home)),
            "contra [/home/omakoto2]"
        );

        // Files in same dir, nested subdirs, 3-way, and sharing only root `/`.
        assert_eq!(
            LaunchTarget::Files {
                paths: vec![PathBuf::from("a.txt"), PathBuf::from("b.txt")],
                labels: Vec::new(),
                output: None,
            }
            .window_title_with_env(Some(cwd), Some(home)),
            "contra [~/src/meldrs]"
        );
        assert_eq!(
            LaunchTarget::Files {
                paths: vec![
                    PathBuf::from("/home/omakoto/proj/src/a.rs"),
                    PathBuf::from("/home/omakoto/proj/tests/b.rs"),
                    PathBuf::from("/home/omakoto/proj/benches/c.rs"),
                ],
                labels: Vec::new(),
                output: None,
            }
            .window_title_with_env(Some(cwd), Some(home)),
            "contra [~/proj]"
        );
        assert_eq!(
            LaunchTarget::Files {
                paths: vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/var/b.txt")],
                labels: Vec::new(),
                output: None,
            }
            .window_title_with_env(Some(cwd), Some(home)),
            "contra [/]"
        );

        // Edge cases: HOME=/ does not abbreviate paths, trailing slash on HOME, home=None,
        // `..` clamped above `/`, and relative `.` vs `sub` when cwd is unavailable.
        assert_eq!(
            format_window_title(Some(Path::new("/etc/foo")), Some(Path::new("/"))),
            "contra [/etc/foo]"
        );
        assert_eq!(
            format_window_title(
                Some(Path::new("/home/omakoto/src")),
                Some(Path::new("/home/omakoto/"))
            ),
            "contra [~/src]"
        );
        assert_eq!(
            format_window_title(Some(Path::new("/home/omakoto/src")), None),
            "contra [/home/omakoto/src]"
        );
        assert_eq!(
            normalize_path(Path::new("/../../tmp/a"), None),
            PathBuf::from("/tmp/a")
        );
        assert_eq!(
            LaunchTarget::Files {
                paths: vec![PathBuf::from("a.txt"), PathBuf::from("sub/b.txt")],
                labels: Vec::new(),
                output: None,
            }
            .window_title_with_env(None, Some(home)),
            "contra [.]"
        );
        assert_eq!(
            LaunchTarget::Dirs {
                left: PathBuf::from("."),
                right: PathBuf::from("sub"),
            }
            .window_title_with_env(None, Some(home)),
            "contra [.]"
        );
    }

    #[test]
    fn sync_window_title_updates_viewport_only_when_active_tab_title_changes() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let left_path = dir.path().join("a.txt");
        let right_path = dir.path().join("b.txt");
        let loaded = LoadedSettings {
            settings: Settings::default(),
            load_failed: false,
        };
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::Files {
                paths: vec![left_path, right_path],
                labels: Vec::new(),
                output: None,
            },
            loaded,
            1.0,
        );
        let expected_files_title = window_title_for_dir(dir.path());
        assert_eq!(app.active_window_title(), expected_files_title);

        let collect_title_cmds = |ctx: &egui::Context, app: &mut ContraApp| -> Vec<String> {
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                app.sync_window_title(ctx);
            });
            output
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| {
                    v.commands
                        .iter()
                        .filter_map(|cmd| match cmd {
                            egui::ViewportCommand::Title(t) => Some(t.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        };

        // Initial title matches startup ViewportBuilder title, so no redundant command is emitted.
        assert!(collect_title_cmds(&ctx, &mut app).is_empty());

        // Switching to a new launcher tab emits `"contra"`.
        app.push_launcher_tab();
        assert_eq!(collect_title_cmds(&ctx, &mut app), vec!["contra".to_owned()]);
        // Staying on the same tab emits nothing.
        assert!(collect_title_cmds(&ctx, &mut app).is_empty());

        // Opening a two-sided and single-sided dir action computes the right parent dir title.
        let sub_a = dir.path().join("dir_a/sub");
        let sub_b = dir.path().join("dir_b/sub");
        app.open_dir_action(
            &ctx,
            DirOpenAction {
                rel_path: PathBuf::from("sub/f.txt"),
                left: Some(sub_a.join("f.txt")),
                right: Some(sub_b.join("f.txt")),
            },
        );
        assert_eq!(
            collect_title_cmds(&ctx, &mut app),
            vec![expected_files_title.clone()]
        );
        app.open_dir_action(
            &ctx,
            DirOpenAction {
                rel_path: PathBuf::from("sub/only.txt"),
                left: Some(sub_a.join("only.txt")),
                right: None,
            },
        );
        assert_eq!(
            collect_title_cmds(&ctx, &mut app),
            vec![window_title_for_dir(&sub_a)]
        );

        // Opening a git action uses the entry's repo_root (e.g. submodule root).
        let submod_root = dir.path().join("submod");
        app.open_git_action(
            &ctx,
            GitOpenAction {
                left: GitSide::Tree {
                    rev: "HEAD".into(),
                    label: "HEAD".into(),
                },
                right: GitSide::Worktree,
                entry: GitEntry {
                    repo_root: submod_root.clone(),
                    tree_path: PathBuf::from("submod/file.rs"),
                    rel_path: PathBuf::from("file.rs"),
                    orig_path: None,
                    status_code: "M".into(),
                    similarity: None,
                    kind: GitStatusKind::Modified,
                    left_present: true,
                    right_present: true,
                    right_is_symlink: false,
                },
            },
        );
        assert_eq!(
            collect_title_cmds(&ctx, &mut app),
            vec![window_title_for_dir(&submod_root)]
        );

        // Closing non-last tabs restores the remaining tab's title; closing the last
        // tab requests window close without resetting the title to `"contra"`.
        while app.tabs.len() > 1 {
            app.force_close_tab(&ctx, app.tabs.len() - 1);
        }
        assert_eq!(
            collect_title_cmds(&ctx, &mut app),
            vec![expected_files_title]
        );
        let close_output = ctx.run(egui::RawInput::default(), |ctx| {
            app.force_close_tab(ctx, 0);
            app.sync_window_title(ctx);
        });
        assert!(app.allow_close);
        assert!(root_viewport_cmds(&close_output)
            .contains(&egui::ViewportCommand::Close));
        assert!(!root_viewport_cmds(&close_output)
            .iter()
            .any(|cmd| matches!(cmd, egui::ViewportCommand::Title(_))));
    }

    fn test_loaded_settings() -> LoadedSettings {
        LoadedSettings {
            settings: Settings::default(),
            load_failed: true,
        }
    }

    fn key_press_event(key: Key, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn primary_click_events(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ]
    }

    fn run_app_frame(
        ctx: &egui::Context,
        app: &mut ContraApp,
        events: Vec<egui::Event>,
        close_requested: bool,
    ) -> egui::FullOutput {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        if close_requested {
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .events
                .push(egui::ViewportEvent::Close);
        }
        ctx.run(input, |ctx| {
            app.update_ui(ctx);
        })
    }

    fn root_viewport_cmds(output: &egui::FullOutput) -> &[egui::ViewportCommand] {
        output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.commands.as_slice())
            .unwrap_or(&[])
    }

    fn find_label_center(shapes: &[egui::epaint::ClippedShape], label: &str) -> Option<egui::Pos2> {
        fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(ts) if ts.galley.text() == label => {
                    Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
                }
                egui::epaint::Shape::Vec(list) => list.iter().find_map(|s| visit(s, label)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| visit(&cs.shape, label))
    }

    #[test]
    fn closing_last_clean_tab_closes_app_via_shortcut_and_tab_bar_button() {
        // Closing a single Launcher tab with Ctrl+W closes the app cleanly.
        let ctx = egui::Context::default();
        let mut launcher_app =
            ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
        let out = run_app_frame(
            &ctx,
            &mut launcher_app,
            vec![key_press_event(Key::W, Modifiers::COMMAND)],
            false,
        );
        assert!(launcher_app.allow_close);
        assert!(root_viewport_cmds(&out).contains(&egui::ViewportCommand::Close));
        let confirm_out = run_app_frame(&ctx, &mut launcher_app, Vec::new(), true);
        assert!(!root_viewport_cmds(&confirm_out).contains(&egui::ViewportCommand::CancelClose));

        // With two tabs open, closing the first tab keeps the app open; clicking the
        // remaining tab's close button closes the app.
        let dir = tempfile::tempdir().unwrap();
        let ctx2 = egui::Context::default();
        let mut app = ContraApp::new(
            &ctx2,
            LaunchTarget::Files {
                paths: vec![dir.path().join("a.txt"), dir.path().join("b.txt")],
                labels: Vec::new(),
                output: None,
            },
            test_loaded_settings(),
            1.0,
        );
        app.push_launcher_tab();
        assert_eq!(app.tabs.len(), 2);

        let first_close = run_app_frame(
            &ctx2,
            &mut app,
            vec![key_press_event(Key::W, Modifiers::COMMAND)],
            false,
        );
        assert_eq!(app.tabs.len(), 1);
        assert!(!app.allow_close);
        assert!(!root_viewport_cmds(&first_close).contains(&egui::ViewportCommand::Close));

        let close_btn = find_label_center(&first_close.shapes, "×")
            .expect("tab bar close button should be rendered");
        let last_close = run_app_frame(&ctx2, &mut app, primary_click_events(close_btn), false);
        assert!(app.allow_close);
        assert!(root_viewport_cmds(&last_close).contains(&egui::ViewportCommand::Close));
        let confirm_out = run_app_frame(&ctx2, &mut app, Vec::new(), true);
        assert!(!root_viewport_cmds(&confirm_out).contains(&egui::ViewportCommand::CancelClose));
    }

    #[test]
    fn closing_last_dirty_tab_prompts_and_handles_cancel_failed_save_and_discard() {
        let dir = tempfile::tempdir().unwrap();
        let left_path = dir.path().join("left.txt");
        let right_path = dir.path().join("right.txt");
        std::fs::write(&left_path, "left\n").unwrap();
        std::fs::write(&right_path, "right\n").unwrap();

        let ctx = egui::Context::default();
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::Files {
                paths: vec![left_path, right_path.clone()],
                labels: Vec::new(),
                output: None,
            },
            test_loaded_settings(),
            1.0,
        );
        let mut loaded = false;
        for _ in 0..200 {
            let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
            if matches!(&app.tabs[0].kind, Tab::FileDiff(tab) if !tab.is_loading()) {
                loaded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(loaded, "file diff tab should finish loading");
        // Run one extra frame so the loaded editable right pane acquires focus.
        let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
        let _ = run_app_frame(&ctx, &mut app, vec![egui::Event::Text("X".into())], false);
        assert!(app.tabs[0].kind.has_unsaved());

        // Ctrl+W on the last dirty tab opens confirmation instead of closing.
        let prompt_out = run_app_frame(
            &ctx,
            &mut app,
            vec![key_press_event(Key::W, Modifiers::COMMAND)],
            false,
        );
        assert!(app.pending_close_id.is_some());
        assert!(!app.allow_close);
        assert!(!root_viewport_cmds(&prompt_out).contains(&egui::ViewportCommand::Close));

        // Escape cancels closing and keeps the tab and app open.
        let cancel_out = run_app_frame(
            &ctx,
            &mut app,
            vec![key_press_event(Key::Escape, Modifiers::NONE)],
            false,
        );
        assert!(app.pending_close_id.is_none());
        assert!(!app.allow_close);
        assert!(!root_viewport_cmds(&cancel_out).contains(&egui::ViewportCommand::Close));

        // External disk modification makes "Save & Close" fail and open a conflict modal
        // without closing the app (even if an OS close request also set pending_quit).
        std::fs::write(&right_path, "modified externally on disk!\n").unwrap();
        let _ = run_app_frame(
            &ctx,
            &mut app,
            vec![key_press_event(Key::W, Modifiers::COMMAND)],
            false,
        );
        // Send an overlapping OS close request while the tab-close modal is open.
        let prompt_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
        assert!(app.pending_close_id.is_some());
        assert!(app.pending_quit);
        let save_pos = find_label_center(&prompt_out.shapes, "Save & Close")
            .expect("Save & Close button should be visible");
        let failed_save_out =
            run_app_frame(&ctx, &mut app, primary_click_events(save_pos), false);
        assert!(app.pending_close_id.is_none());
        assert!(!app.pending_quit);
        assert!(!app.allow_close);
        assert!(app.has_modal_open());
        assert!(!root_viewport_cmds(&failed_save_out).contains(&egui::ViewportCommand::Close));

        // Dismiss the conflict modal, trigger tab close again, then send an OS close request
        // while the tab-close prompt is open and confirm Discard closes the app cleanly
        // without triggering a second quit prompt.
        let _ = run_app_frame(
            &ctx,
            &mut app,
            vec![key_press_event(Key::Escape, Modifiers::NONE)],
            false,
        );
        assert!(!app.has_modal_open());
        let _ = run_app_frame(
            &ctx,
            &mut app,
            vec![key_press_event(Key::W, Modifiers::COMMAND)],
            false,
        );
        let prompt_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
        assert!(app.pending_close_id.is_some());
        assert!(app.pending_quit);
        let discard_pos = find_label_center(&prompt_out.shapes, "Discard")
            .expect("Discard button should be visible");
        let discard_out = run_app_frame(&ctx, &mut app, primary_click_events(discard_pos), false);
        assert!(app.allow_close);
        assert!(app.pending_close_id.is_none());
        assert!(!app.pending_quit);
        assert!(root_viewport_cmds(&discard_out).contains(&egui::ViewportCommand::Close));

        let shutdown_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
        assert!(!root_viewport_cmds(&shutdown_out).contains(&egui::ViewportCommand::CancelClose));
        assert!(!app.pending_quit);
    }

    #[test]
    fn closing_last_dirty_tab_with_save_and_close_saves_then_closes_app() {
        let dir = tempfile::tempdir().unwrap();
        let left_path = dir.path().join("left.txt");
        let right_path = dir.path().join("right.txt");

        let ctx = egui::Context::default();
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::Files {
                paths: vec![left_path, right_path.clone()],
                labels: Vec::new(),
                output: None,
            },
            test_loaded_settings(),
            1.0,
        );
        // Non-existent files open synchronously; run two frames so the right pane gets focus.
        let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
        let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
        let _ = run_app_frame(&ctx, &mut app, vec![egui::Event::Text("saved!".into())], false);
        assert!(app.tabs[0].kind.has_unsaved());

        let _ = run_app_frame(
            &ctx,
            &mut app,
            vec![key_press_event(Key::W, Modifiers::COMMAND)],
            false,
        );
        // Run one follow-up frame so the newly opened egui::Window finishes its initial sizing pass.
        let prompt_out = run_app_frame(&ctx, &mut app, Vec::new(), false);
        let save_pos = find_label_center(&prompt_out.shapes, "Save & Close")
            .expect("Save & Close button should be visible");
        let save_out = run_app_frame(&ctx, &mut app, primary_click_events(save_pos), false);
        assert!(app.allow_close);
        assert!(app.pending_close_id.is_none());
        assert!(root_viewport_cmds(&save_out).contains(&egui::ViewportCommand::Close));
        assert_eq!(std::fs::read_to_string(&right_path).unwrap(), "saved!");

        let shutdown_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
        assert!(!root_viewport_cmds(&shutdown_out).contains(&egui::ViewportCommand::CancelClose));
    }

    #[test]
    fn discarding_only_dirty_tab_with_pending_quit_completes_shutdown_across_multiple_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::Files {
                paths: vec![dir.path().join("left.txt"), dir.path().join("right.txt")],
                labels: Vec::new(),
                output: None,
            },
            test_loaded_settings(),
            1.0,
        );
        let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
        let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
        let _ = run_app_frame(&ctx, &mut app, vec![egui::Event::Text("edit".into())], false);
        assert!(app.tabs[0].kind.has_unsaved());

        // Add a second clean tab while keeping the dirty tab active.
        app.push_launcher_tab();
        app.active = 0;
        assert_eq!(app.tabs.len(), 2);

        // Open tab-close modal for the dirty tab, then trigger an OS close request.
        let _ = run_app_frame(
            &ctx,
            &mut app,
            vec![key_press_event(Key::W, Modifiers::COMMAND)],
            false,
        );
        let prompt_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
        assert!(app.pending_close_id.is_some());
        assert!(app.pending_quit);

        // Discarding the only dirty tab leaves only clean tabs, so the pending quit completes
        // immediately without prompting again.
        let discard_pos = find_label_center(&prompt_out.shapes, "Discard")
            .expect("Discard button should be visible");
        let discard_out = run_app_frame(&ctx, &mut app, primary_click_events(discard_pos), false);
        assert!(app.allow_close);
        assert!(app.pending_close_id.is_none());
        assert!(!app.pending_quit);
        assert!(root_viewport_cmds(&discard_out).contains(&egui::ViewportCommand::Close));

        let shutdown_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
        assert!(!root_viewport_cmds(&shutdown_out).contains(&egui::ViewportCommand::CancelClose));
    }

    #[test]
    fn launcher_tab_paints_embedded_app_icon() {
        let ctx = egui::Context::default();
        let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
        let out = run_app_frame(&ctx, &mut app, Vec::new(), false);
        let app_icon_id = crate::icon::ui_texture(&ctx)
            .expect("app icon texture should be cached")
            .id();
        let icon_rect = crate::icon::find_texture_bounds(&out.shapes, app_icon_id)
            .expect("Launcher tab should paint the embedded app icon");
        assert!((icon_rect.width() - 56.0).abs() <= 1.0);
        assert!((icon_rect.height() - 56.0).abs() <= 1.0);
        assert!(icon_rect.left() >= 0.0 && icon_rect.right() <= 1000.0);
        let heading_center = find_label_center(&out.shapes, "contra — New Comparison")
            .expect("Launcher heading should be visible");
        assert!(
            icon_rect.bottom() <= heading_center.y,
            "Launcher icon should appear above the heading: icon={icon_rect:?}, heading={heading_center:?}"
        );

        // Verify Launcher stays functional in ThreeWayFile mode at MIN_WINDOW_SIZE with large UI fonts.
        crate::fonts::apply_ui_font_size(&ctx, 32.0);
        if let Tab::Launcher(state) = &mut app.tabs[0].kind {
            state.mode = LauncherMode::ThreeWayFile;
        }
        let min_rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(
                crate::settings::MIN_WINDOW_SIZE[0],
                crate::settings::MIN_WINDOW_SIZE[1],
            ),
        );
        let compact_out = ctx.run(
            egui::RawInput {
                screen_rect: Some(min_rect),
                ..Default::default()
            },
            |ctx| {
                app.update_ui(ctx);
            },
        );
        let compact_icon = crate::icon::find_texture_bounds(&compact_out.shapes, app_icon_id)
            .expect("Launcher icon should render at MIN_WINDOW_SIZE");
        assert!(compact_icon.left() >= 0.0 && compact_icon.right() <= min_rect.right() + 1.0);
    }

    #[test]
    fn first_frame_defers_syntax_highlighting_and_requests_repaint_for_file_diff() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("a.rs");
        let right = dir.path().join("b.rs");
        std::fs::write(&left, "fn main() { let x = 1; }\n").unwrap();
        std::fs::write(&right, "fn main() { let x = 2; }\n").unwrap();

        let ctx = egui::Context::default();
        let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&repaints);
        ctx.set_request_repaint_callback(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });

        let mut loaded = test_loaded_settings();
        loaded.settings.syntax_highlight = true;
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::Files {
                paths: vec![left, right],
                labels: vec![],
                output: None,
            },
            loaded,
            1.0,
        );
        assert!(!app.has_presented_first_frame);

        let before = repaints.load(std::sync::atomic::Ordering::SeqCst);
        let run_frame = |app: &mut ContraApp| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        egui::vec2(1000.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    app.update_ui(ctx);
                },
            );
        };
        // Give the background loader a moment to finish before Frame 0 so Frame 0
        // actually renders loaded panes with syntax highlighting suppressed.
        std::thread::sleep(std::time::Duration::from_millis(50));
        run_frame(&mut app);
        assert!(app.has_presented_first_frame);
        assert!(
            repaints.load(std::sync::atomic::Ordering::SeqCst) > before,
            "Frame 0 should request a repaint so Frame 1 applies syntax highlighting"
        );
        // The persisted user setting remains enabled while Frame 0 defers highlighting.
        assert!(app.settings.syntax_highlight);
        if let Tab::FileDiff(file_tab) = &app.tabs[0].kind {
            assert_eq!(
                file_tab.last_rendered_syntax_highlight(),
                Some(false),
                "Frame 0 must render without syntax highlighting"
            );
        } else {
            panic!("expected FileDiff tab");
        }

        // Frame 1 restores syntax highlighting automatically.
        run_frame(&mut app);
        if let Tab::FileDiff(file_tab) = &app.tabs[0].kind {
            assert_eq!(
                file_tab.last_rendered_syntax_highlight(),
                Some(true),
                "Frame 1 must re-enable syntax highlighting"
            );
        } else {
            panic!("expected FileDiff tab");
        }
    }

    #[test]
    fn ctrl_question_opens_shortcuts_surrenders_focus_and_closes_on_escape() {
        let dir = tempfile::tempdir().unwrap();
        let left_path = dir.path().join("left.txt");
        let right_path = dir.path().join("right.txt");
        std::fs::write(&left_path, "left content\n").unwrap();
        std::fs::write(&right_path, "right content\n").unwrap();

        let ctx = egui::Context::default();
        let loaded = LoadedSettings {
            settings: Settings::default(),
            load_failed: false,
        };
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::Files {
                paths: vec![left_path, right_path],
                labels: vec![],
                output: None,
            },
            loaded,
            1.0,
        );
        let run_frame = |app: &mut ContraApp, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        egui::vec2(1000.0, 600.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.update_ui(ctx);
                },
            );
        };
        let key_evt = |modifiers: Modifiers, key: Key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };

        // Wait for background file load and let the default focused editor pane gain focus.
        for _ in 0..40 {
            run_frame(&mut app, vec![]);
            if !app.tabs[0].kind.has_unsaved() && ctx.memory(|m| m.focused()).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ctx.memory(|m| m.focused()).is_some(), "editor pane should be focused");

        // Shift+Ctrl+/ with companion '?' text opens Settings on Shortcuts, drops '?' and
        // surrenders editor focus so the background buffer is not mutated.
        let cmd_shift = Modifiers::COMMAND.plus(Modifiers::SHIFT);
        run_frame(
            &mut app,
            vec![key_evt(cmd_shift, Key::Slash), egui::Event::Text("?".into())],
        );
        assert!(app.settings_dialog.open);
        assert!(app.settings_dialog.is_shortcuts_tab_active());
        assert!(!app.tabs[0].kind.has_unsaved());
        assert!(ctx.memory(|m| m.focused()).is_none());

        // Subsequent typing while Shortcuts is open must not mutate the background editor pane.
        run_frame(&mut app, vec![egui::Event::Text("x".into())]);
        assert!(!app.tabs[0].kind.has_unsaved());

        // A single Escape closes Settings and restores focus to the active FileDiff pane.
        run_frame(&mut app, vec![key_evt(Modifiers::NONE, Key::Escape)]);
        assert!(!app.settings_dialog.open);
        run_frame(&mut app, vec![]);
        assert!(ctx.memory(|m| m.focused()).is_some());

        // Ctrl+? is ignored while a modal confirmation dialog is open.
        app.pending_quit = true;
        run_frame(&mut app, vec![key_evt(cmd_shift, Key::Slash)]);
        assert!(!app.settings_dialog.open);
    }

    #[test]
    fn custom_titlebar_handles_window_controls_drag_and_resize_edges() {
        use egui::viewport::ResizeDirection;

        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        assert_eq!(window_resize_direction(rect, egui::pos2(400.0, 300.0)), None);
        assert_eq!(window_resize_direction(rect, egui::pos2(-1.0, 300.0)), None);
        assert_eq!(
            window_resize_direction(rect, egui::pos2(2.0, 2.0)),
            Some(ResizeDirection::NorthWest)
        );
        assert_eq!(
            window_resize_direction(rect, egui::pos2(798.0, 2.0)),
            Some(ResizeDirection::NorthEast)
        );
        assert_eq!(
            window_resize_direction(rect, egui::pos2(2.0, 598.0)),
            Some(ResizeDirection::SouthWest)
        );
        assert_eq!(
            window_resize_direction(rect, egui::pos2(798.0, 598.0)),
            Some(ResizeDirection::SouthEast)
        );
        assert_eq!(
            window_resize_direction(rect, egui::pos2(400.0, 2.0)),
            Some(ResizeDirection::North)
        );
        assert_eq!(
            window_resize_direction(rect, egui::pos2(400.0, 598.0)),
            Some(ResizeDirection::South)
        );
        assert_eq!(
            window_resize_direction(rect, egui::pos2(2.0, 300.0)),
            Some(ResizeDirection::West)
        );
        assert_eq!(
            window_resize_direction(rect, egui::pos2(798.0, 300.0)),
            Some(ResizeDirection::East)
        );

        let ctx = egui::Context::default();
        let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0)
            .with_custom_titlebar(true);
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let sim_time = std::cell::Cell::new(1.0_f64);
        let run_events = |app: &mut ContraApp, events: Vec<egui::Event>| {
            let t = sim_time.get();
            sim_time.set(t + 0.02);
            ctx.run(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.update_ui(ctx),
            )
        };
        let click_at = |app: &mut ContraApp, pos: egui::Pos2| -> Vec<egui::ViewportCommand> {
            let _ = run_events(app, vec![egui::Event::PointerMoved(pos)]);
            let press_out = run_events(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
            let release_out = run_events(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
            let mut cmds = root_viewport_cmds(&press_out).to_vec();
            cmds.extend_from_slice(root_viewport_cmds(&release_out));
            cmds
        };

        // Initial layout frame.
        let _ = run_events(&mut app, vec![]);

        // Clicking Close in the 3..4pt overlap zone inside `controls_rect` sends Close,
        // NOT BeginResize (testing both press and release frames).
        let close_overlap_pos = egui::pos2(800.0 - 3.5, 3.5);
        let close_cmds = click_at(&mut app, close_overlap_pos);
        assert!(close_cmds.contains(&egui::ViewportCommand::Close));
        assert!(!close_cmds
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));

        // Clicking Maximize toggles maximized state, sends Maximized(true), and disables edge resize.
        sim_time.set(sim_time.get() + 1.0);
        let max_pos = egui::pos2(800.0 - TITLEBAR_RESIZE_INSET - TITLEBAR_BUTTON_WIDTH * 1.5, 14.0);
        let max_cmds = click_at(&mut app, max_pos);
        assert!(max_cmds.contains(&egui::ViewportCommand::Maximized(true)));
        assert!(app.is_maximized);

        let corner = egui::pos2(798.0, 598.0);
        let _ = run_events(&mut app, vec![egui::Event::PointerMoved(corner)]);
        let max_resize_out = run_events(
            &mut app,
            vec![
                egui::Event::PointerMoved(corner),
                egui::Event::PointerButton {
                    pos: corner,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        assert!(!root_viewport_cmds(&max_resize_out)
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
        let _ = run_events(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: corner,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        );

        // Clicking Minimize sends Minimized(true).
        sim_time.set(sim_time.get() + 1.0);
        let min_pos = egui::pos2(800.0 - TITLEBAR_BUTTON_WIDTH * 2.5, 14.0);
        let min_cmds = click_at(&mut app, min_pos);
        assert!(min_cmds.contains(&egui::ViewportCommand::Minimized(true)));

        // Restore unmaximized state so edge resize is active, then press bottom-right corner.
        sim_time.set(sim_time.get() + 1.0);
        let _ = click_at(&mut app, egui::pos2(800.0 - TITLEBAR_BUTTON_WIDTH * 1.5, 14.0));
        assert!(!app.is_maximized);
        sim_time.set(sim_time.get() + 1.0);
        let _ = run_events(&mut app, vec![egui::Event::PointerMoved(corner)]);
        let resize_out = run_events(
            &mut app,
            vec![
                egui::Event::PointerMoved(corner),
                egui::Event::PointerButton {
                    pos: corner,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        assert!(root_viewport_cmds(&resize_out)
            .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::SouthEast)));
        let _ = run_events(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: corner,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        );

        // Double-clicking the titlebar with the primary button toggles maximize.
        sim_time.set(sim_time.get() + 1.0);
        let dbl_pos = egui::pos2(240.0, 14.0);
        let _ = click_at(&mut app, dbl_pos);
        let dbl_cmds = click_at(&mut app, dbl_pos);
        assert!(dbl_cmds.contains(&egui::ViewportCommand::Maximized(true)));
        assert!(app.is_maximized);
        sim_time.set(sim_time.get() + 1.0);
        let _ = click_at(&mut app, egui::pos2(800.0 - TITLEBAR_BUTTON_WIDTH * 1.5, 14.0));
        assert!(!app.is_maximized);

        // Fullscreen hides the custom titlebar (clicking where Close sat emits nothing).
        sim_time.set(sim_time.get() + 1.0);
        app.is_fullscreen = true;
        let _ = run_events(&mut app, vec![]);
        let fs_cmds = click_at(&mut app, close_overlap_pos);
        assert!(!fs_cmds.contains(&egui::ViewportCommand::Close));
        app.is_fullscreen = false;
        let _ = run_events(&mut app, vec![]);

        // A floating modal touching the viewport edge prevents outer BeginResize hijacking.
        sim_time.set(sim_time.get() + 1.0);
        let modal_edge_pos = egui::pos2(2.0, 300.0);
        let run_with_edge_modal = |app: &mut ContraApp, events: Vec<egui::Event>| {
            let t = sim_time.get();
            sim_time.set(t + 0.02);
            ctx.run(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    Window::new("Edge Modal")
                        .fixed_pos(egui::pos2(0.0, 260.0))
                        .fixed_size(egui::vec2(200.0, 120.0))
                        .show(ctx, |ui| {
                            ui.label("modal");
                        });
                    app.update_ui(ctx);
                },
            )
        };
        // First frame registers the modal's Order::Middle layer bounds; second frame presses it.
        let _ = run_with_edge_modal(&mut app, vec![egui::Event::PointerMoved(modal_edge_pos)]);
        let modal_press_out = run_with_edge_modal(
            &mut app,
            vec![
                egui::Event::PointerMoved(modal_edge_pos),
                egui::Event::PointerButton {
                    pos: modal_edge_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        assert!(!root_viewport_cmds(&modal_press_out)
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
        let _ = run_events(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: modal_edge_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        );

        // Dragging on the titlebar sends StartDrag.
        sim_time.set(sim_time.get() + 1.0);
        let drag_start = egui::pos2(200.0, 14.0);
        let drag_end = egui::pos2(215.0, 14.0);
        let _ = run_events(&mut app, vec![egui::Event::PointerMoved(drag_start)]);
        let _ = run_events(
            &mut app,
            vec![
                egui::Event::PointerMoved(drag_start),
                egui::Event::PointerButton {
                    pos: drag_start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        let drag_out = run_events(&mut app, vec![egui::Event::PointerMoved(drag_end)]);
        assert!(root_viewport_cmds(&drag_out).contains(&egui::ViewportCommand::StartDrag));
    }

    #[test]
    fn git_log_amend_draft_prompts_before_closing_tab_or_window() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::GitLog {
                repo_root: dir.path().to_path_buf(),
                subdir: None,
            },
            test_loaded_settings(),
            1.0,
        );

        let collect_texts = |shapes: &[egui::epaint::ClippedShape]| -> Vec<String> {
            fn visit(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                    egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
                    _ => {}
                }
            }
            let mut texts = Vec::new();
            for c in shapes {
                visit(&c.shape, &mut texts);
            }
            texts
        };

        // Clean Amend modal does not count as unsaved.
        if let Tab::GitLog(log_tab) = &mut app.tabs[0].kind {
            log_tab.open_test_amend_modal(false);
        }
        assert!(!app.tabs[0].kind.has_unsaved());

        // Edited Amend modal counts as unsaved and intercepts window close.
        if let Tab::GitLog(log_tab) = &mut app.tabs[0].kind {
            log_tab.open_test_amend_modal(true);
        }
        assert!(app.tabs[0].kind.has_unsaved());

        let mut close_input = egui::RawInput::default();
        close_input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        let out = ctx.run(close_input, |ctx| app.update_ui(ctx));
        let root_cmds = &out
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .unwrap()
            .commands;
        assert!(
            root_cmds.contains(&egui::ViewportCommand::CancelClose),
            "closing window with unsaved Amend draft must cancel close"
        );
        assert!(app.pending_quit);
        // Second frame paints the newly opened confirmation window after egui's sizing pass.
        let quit_out = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
        let texts = collect_texts(&quit_out.shapes);
        assert!(
            texts.iter().any(|t| t == "Discard & Quit"),
            "expected Discard & Quit button, got {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "Save All & Quit"),
            "Amend-only quit dialog must not offer Save All & Quit"
        );

        // Cancel quit, then test closing just the GitLog tab.
        app.pending_quit = false;
        app.request_close_tab(&ctx, 0);
        assert_eq!(app.pending_close_id, Some(app.tabs[0].id));
        let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
        let tab_close_out = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
        let tab_texts = collect_texts(&tab_close_out.shapes);
        assert!(
            tab_texts.iter().any(|t| t == "Discard & Close"),
            "expected Discard & Close button, got {tab_texts:?}"
        );
        assert!(
            !tab_texts.iter().any(|t| t == "Save & Close"),
            "GitLog tab close dialog must not offer Save & Close"
        );
    }

    #[test]
    fn from_cli_defaults_to_git_log_for_repo_cwd_and_dirs_while_preserving_file_and_multi_path_diffs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let st = std::process::Command::new("git")
            .current_dir(root)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(st.success());
        let canon_root = root.canonicalize().unwrap();
        let subdir = root.join("src").join("nested");
        let other_dir = root.join("other");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let file_a = subdir.join("a.rs");
        let file_b = subdir.join("b.rs");
        let file_c = subdir.join("c.rs");
        std::fs::write(&file_a, "a\n").unwrap();
        std::fs::write(&file_b, "b\n").unwrap();
        std::fs::write(&file_c, "c\n").unwrap();

        let non_repo = tempfile::tempdir().unwrap();

        // 0 args outside a git repo (and inside `.git`) falls back to the empty launcher,
        // while `-L`/`-o` without file paths is rejected regardless of cwd.
        assert!(matches!(
            LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(non_repo.path())).unwrap(),
            LaunchTarget::Empty
        ));
        assert!(matches!(
            LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(&root.join(".git"))).unwrap(),
            LaunchTarget::Empty
        ));
        assert!(LaunchTarget::from_cli_with_cwd(
            vec![],
            vec!["L".into()],
            None,
            Some(non_repo.path()),
        )
        .is_err());
        assert!(LaunchTarget::from_cli_with_cwd(
            vec![],
            vec![],
            Some(file_a.clone()),
            Some(non_repo.path()),
        )
        .is_err());

        // 0 args inside a git repo (including nested subdirectories) opens Git log at repo root.
        match LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(root)).unwrap() {
            LaunchTarget::GitLog { repo_root, subdir } => {
                assert_eq!(repo_root, canon_root);
                assert_eq!(subdir, None);
            }
            other => panic!("expected GitLog at repo root, got {other:?}"),
        }
        match LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(&subdir)).unwrap() {
            LaunchTarget::GitLog { repo_root, subdir } => {
                assert_eq!(repo_root, canon_root);
                assert_eq!(subdir, None);
            }
            other => panic!("expected 0-arg GitLog to target repo root, got {other:?}"),
        }
        assert!(
            LaunchTarget::from_cli_with_cwd(vec![], vec!["L".into()], None, Some(&subdir)).is_err()
        );
        assert!(
            LaunchTarget::from_cli_with_cwd(vec![], vec![], Some(file_a.clone()), Some(&subdir))
                .is_err()
        );

        // 1 directory arg opens Git log scoped to that directory (repo root -> None, subdir -> Some).
        match LaunchTarget::from_cli_with_cwd(vec![root.to_path_buf()], vec![], None, None).unwrap()
        {
            LaunchTarget::GitLog { repo_root, subdir } => {
                assert_eq!(repo_root, canon_root);
                assert_eq!(subdir, None);
            }
            other => panic!("expected GitLog at repo root, got {other:?}"),
        }
        let dot_path = subdir.join(".");
        match LaunchTarget::from_cli_with_cwd(vec![dot_path], vec![], None, None).unwrap() {
            LaunchTarget::GitLog {
                repo_root,
                subdir: Some(rel),
            } => {
                assert_eq!(repo_root, canon_root);
                assert_eq!(rel, PathBuf::from("src/nested"));
            }
            other => panic!("expected GitLog with subdir src/nested, got {other:?}"),
        }
        let rel_parent = subdir.join("..").join("nested");
        match LaunchTarget::from_cli_with_cwd(vec![rel_parent], vec![], None, None).unwrap() {
            LaunchTarget::GitLog {
                repo_root,
                subdir: Some(rel),
            } => {
                assert_eq!(repo_root, canon_root);
                assert_eq!(rel, PathBuf::from("src/nested"));
            }
            other => panic!("expected GitLog with subdir src/nested, got {other:?}"),
        }
        assert!(LaunchTarget::from_cli_with_cwd(
            vec![subdir.clone()],
            vec!["L".into()],
            None,
            None,
        )
        .is_err());
        assert!(LaunchTarget::from_cli_with_cwd(
            vec![non_repo.path().to_path_buf()],
            vec![],
            None,
            None,
        )
        .is_err());

        // 1 file arg inside a git repo opens a HEAD vs. working-tree file diff.
        match LaunchTarget::from_cli_with_cwd(
            vec![file_a.clone()],
            vec!["Worktree".into()],
            None,
            None,
        )
        .unwrap()
        {
            LaunchTarget::GitFile {
                repo_root,
                rel_path,
                abs_path,
                left_label,
                right_label,
            } => {
                assert_eq!(repo_root, canon_root);
                assert_eq!(rel_path, PathBuf::from("src/nested/a.rs"));
                assert_eq!(abs_path, file_a);
                assert_eq!(left_label, None);
                assert_eq!(right_label.as_deref(), Some("Worktree"));
            }
            other => panic!("expected GitFile for single file arg, got {other:?}"),
        }

        // Two positional `-L` labels map to left (HEAD) and right (Worktree) panes,
        // while `-o` or >2 labels on a single-file Git diff are rejected.
        match LaunchTarget::from_cli_with_cwd(
            vec![file_a.clone()],
            vec!["HEAD-custom".into(), "WT-custom".into()],
            None,
            None,
        )
        .unwrap()
        {
            LaunchTarget::GitFile {
                left_label,
                right_label,
                ..
            } => {
                assert_eq!(left_label.as_deref(), Some("HEAD-custom"));
                assert_eq!(right_label.as_deref(), Some("WT-custom"));
                let (_, specs) = build_git_file_pane_specs(
                    &canon_root,
                    Path::new("src/nested/a.rs"),
                    &file_a,
                    left_label.as_deref(),
                    right_label.as_deref(),
                );
                assert_eq!(specs[0].label, "HEAD-custom");
                assert_eq!(specs[1].label, "WT-custom");
            }
            other => panic!("expected GitFile, got {other:?}"),
        }
        assert!(LaunchTarget::from_cli_with_cwd(
            vec![file_a.clone()],
            vec![],
            Some(file_b.clone()),
            None,
        )
        .is_err());
        assert!(LaunchTarget::from_cli_with_cwd(
            vec![file_a.clone()],
            vec!["1".into(), "2".into(), "3".into()],
            None,
            None,
        )
        .is_err());

        // Direct Git Log helper rejects non-directory paths.
        assert!(LaunchTarget::git_log_for_dir(&file_a).is_err());

        // 2-way and 3-way paths inside a git repo remain direct file/directory comparisons.
        assert!(matches!(
            LaunchTarget::from_cli_with_cwd(
                vec![file_a.clone(), file_b.clone()],
                vec!["a".into(), "b".into()],
                None,
                Some(&subdir),
            )
            .unwrap(),
            LaunchTarget::Files { paths, .. } if paths.len() == 2
        ));
        assert!(matches!(
            LaunchTarget::from_cli_with_cwd(
                vec![subdir.clone(), other_dir.clone()],
                vec![],
                None,
                Some(&subdir),
            )
            .unwrap(),
            LaunchTarget::Dirs { .. }
        ));
        // 2-dir mode rejects `-L` and `-o`, and file comparisons reject directory `-o` targets.
        assert!(LaunchTarget::from_cli_with_cwd(
            vec![subdir.clone(), other_dir.clone()],
            vec!["L".into()],
            None,
            Some(&subdir),
        )
        .is_err());
        assert!(LaunchTarget::from_cli_with_cwd(
            vec![subdir.clone(), other_dir.clone()],
            vec![],
            Some(file_a.clone()),
            Some(&subdir),
        )
        .is_err());
        assert!(LaunchTarget::from_cli_with_cwd(
            vec![file_a.clone(), file_b.clone()],
            vec![],
            Some(other_dir.clone()),
            Some(&subdir),
        )
        .is_err());
        assert!(matches!(
            LaunchTarget::from_cli_with_cwd(
                vec![file_a.clone(), file_b.clone(), file_c.clone()],
                vec!["L".into(), "B".into(), "R".into()],
                Some(file_b.clone()),
                Some(&subdir),
            )
            .unwrap(),
            LaunchTarget::Files { paths, .. } if paths.len() == 3
        ));

        // Also verify `repo_relative_path` directly with a canonicalized subdir path.
        let canon_sub = subdir.canonicalize().unwrap();
        assert_eq!(
            repo_relative_path(&canon_root, &canon_sub).unwrap(),
            PathBuf::from("src/nested")
        );
    }

    #[test]
    fn active_git_mutation_blocks_tab_and_window_close_until_finished() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::GitLog {
                repo_root: dir.path().to_path_buf(),
                subdir: None,
            },
            test_loaded_settings(),
            1.0,
        );
        let tx = match &mut app.tabs[0].kind {
            Tab::GitLog(log_tab) => log_tab.start_test_in_flight_mutation(),
            other => panic!("expected GitLog tab, got {:?}", other.title()),
        };

        // Attempting to close the tab while mutating keeps the tab open and allow_close false.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.request_close_tab(ctx, 0);
        });
        assert_eq!(app.tabs.len(), 1);
        assert!(!app.allow_close);

        // OS window close (`ViewportEvent::Close`) is cancelled with `ViewportCommand::CancelClose`.
        let mut close_input = egui::RawInput::default();
        close_input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        let close_out = ctx.run(close_input, |ctx| {
            app.update_ui(ctx);
        });
        let cmds = &close_out
            .platform_output
            .commands;
        let _ = cmds;
        let vp_cmds = &close_out
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .unwrap()
            .commands;
        assert!(vp_cmds.contains(&egui::ViewportCommand::CancelClose));
        assert!(!app.allow_close);
        assert!(!app.pending_quit);

        // Once the mutation finishes cleanly, closing succeeds immediately without an intermediate UI frame.
        tx.send(crate::git_log::GitLogMutationEvent::Finished(
            crate::git_log::GitLogMutationOutcome::Succeeded {
                summary: "done".into(),
                has_warnings: false,
            },
        ))
        .unwrap();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.request_close_tab(ctx, 0);
        });
        assert!(app.allow_close);
    }

    #[test]
    fn active_dir_mutation_blocks_tab_and_window_close_until_finished() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::Dirs {
                left: left.path().to_path_buf(),
                right: right.path().to_path_buf(),
            },
            test_loaded_settings(),
            1.0,
        );
        let tx = match &mut app.tabs[0].kind {
            Tab::DirDiff(dir_tab) => dir_tab.start_test_in_flight_action(),
            other => panic!("expected DirDiff tab, got {:?}", other.title()),
        };

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.request_close_tab(ctx, 0);
        });
        assert_eq!(app.tabs.len(), 1);
        assert!(!app.allow_close);

        let mut close_input = egui::RawInput::default();
        close_input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        let close_out = ctx.run(close_input, |ctx| {
            app.update_ui(ctx);
        });
        let vp_cmds = &close_out
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .unwrap()
            .commands;
        assert!(vp_cmds.contains(&egui::ViewportCommand::CancelClose));
        assert!(!app.allow_close);

        tx.send(crate::dir_view::DirActionOutcome {
            status_message: "Copied".into(),
            rescan: false,
        })
        .unwrap();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.request_close_tab(ctx, 0);
        });
        assert!(app.allow_close);
    }

    #[test]
    fn background_editor_ignores_typing_while_settings_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left.txt");
        let right = dir.path().join("right.txt");
        std::fs::write(&left, "hello\n").unwrap();
        std::fs::write(&right, "world\n").unwrap();

        let ctx = egui::Context::default();
        let mut app = ContraApp::new(
            &ctx,
            LaunchTarget::Files {
                paths: vec![left, right],
                labels: vec![],
                output: None,
            },
            test_loaded_settings(),
            1.0,
        );
        // Render once so the editor pane is mounted and focused, then open Settings.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.update_ui(ctx);
        });
        app.settings_dialog.open();

        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Text("SHOULD_NOT_TYPE".into()));
        let _ = ctx.run(input, |ctx| {
            app.update_ui(ctx);
        });

        let Tab::FileDiff(file_tab) = &app.tabs[0].kind else {
            panic!("expected FileDiff tab");
        };
        assert!(
            !file_tab.has_unsaved_changes(),
            "background editor must not receive typing while Settings dialog is open"
        );
    }

    #[test]
    fn poll_startup_fonts_skips_slot_changed_by_user() {
        let ctx = egui::Context::default();
        let mut settings = test_loaded_settings();
        *settings.settings.font_family_mut(FontSlot::Editor) = Some("OriginalMono".into());
        let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, settings, 1.0);

        let (tx, rx) = std::sync::mpsc::channel();
        app.startup_fonts_rx = Some(rx);
        // Simulate the user changing the editor font slot before startup font I/O completes.
        *app.settings.font_family_mut(FontSlot::Editor) = Some("UserPickedMono".into());
        let gen_before = app.font_generation;

        tx.send(crate::fonts::StartupFontLoad {
            slots: [
                Some((
                    "OriginalMono".into(),
                    Err("stale startup error should be ignored".into()),
                )),
                None,
                None,
            ],
            fallback: None,
        })
        .unwrap();
        app.poll_startup_fonts(&ctx);
        assert!(app.startup_fonts_rx.is_none());
        assert_eq!(app.font_generation, gen_before);
    }

    #[test]
    fn launcher_mode_button_enter_does_not_also_submit_compare() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        std::fs::write(&f1, "a\n").unwrap();
        std::fs::write(&f2, "b\n").unwrap();

        let ctx = egui::Context::default();
        let mut state = LauncherState {
            mode: LauncherMode::TwoWayFile,
            path_a: f1.display().to_string(),
            path_b: f2.display().to_string(),
            ..LauncherState::default()
        };

        // First frame to lay out the launcher widgets.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = show_launcher(ui, &mut state, true);
            });
        });

        // Press Tab twice to focus the second mode button ("3-Way File"), then press Enter.
        let mut submitted = None;
        for _ in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    events: vec![egui::Event::Key {
                        key: Key::Tab,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        submitted = show_launcher(ui, &mut state, true);
                    });
                },
            );
            assert!(submitted.is_none());
        }
        let _ = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    submitted = show_launcher(ui, &mut state, true);
                });
            },
        );
        assert_eq!(state.mode, LauncherMode::ThreeWayFile);
        assert!(
            submitted.is_none(),
            "pressing Enter on a launcher mode button must switch modes without also submitting Compare"
        );
    }
}
