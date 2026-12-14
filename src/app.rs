use std::path::{Component, Path, PathBuf};

use eframe::egui::{
    self, Align, Button, CentralPanel, Key, Layout, Modifiers, RichText, TextEdit, TopBottomPanel,
    Ui, Window,
};

use crate::diff_view::{DiffAppearance, FileDiffTab, PaneSource, PaneSpec};
use crate::dir_view::{DirDiffTab, DirOpenAction};
use crate::editor_pane::EditorViewOptions;
use crate::filters::{
    active_file_filter_patterns, active_text_filter_patterns, FileFilterRule, TextFilterRule,
};
use crate::fonts::{apply_ui_font_size, FontCatalogState, FontSlot, FontState};
use crate::git_vcs::{
    find_repo_root, git_blob_spec, repo_relative_path, GitDiffRequest, GitEntry, GitSide,
    GitStatusKind,
};
use crate::settings::{
    DirDiffSettings, FileDiffSettings, GitVcsSettings, LoadedSettings, Settings, MIN_WINDOW_SIZE,
};
use crate::settings_view::{SettingsDialog, SettingsDialogStatus};
use crate::syntax::FiletypeMappingRule;
use crate::theme::{DiffColorStrength, Palette, ThemeId};
use crate::vcs_view::{GitOpenAction, GitVcsTab};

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
    GitRepo(PathBuf),
    GitDiff(GitDiffRequest),
    GitFile {
        repo_root: PathBuf,
        rel_path: PathBuf,
        abs_path: PathBuf,
        label: Option<String>,
    },
}

impl LaunchTarget {
    pub fn from_cli(
        paths: Vec<PathBuf>,
        labels: Vec<String>,
        output: Option<PathBuf>,
    ) -> Result<Self, String> {
        if paths.iter().any(|p| p.as_os_str().is_empty()) {
            return Err("File and folder paths must not be empty.".into());
        }
        match paths.len() {
            0 => Ok(Self::Empty),
            1 => {
                let p = paths.into_iter().next().unwrap();
                if !p.exists() {
                    return Err(format!("Path does not exist: {}", p.display()));
                }
                let repo_root = find_repo_root(&p)?;
                if p.is_dir() {
                    Ok(Self::GitRepo(repo_root))
                } else {
                    let rel_path = repo_relative_path(&repo_root, &p)?;
                    Ok(Self::GitFile {
                        repo_root,
                        rel_path,
                        abs_path: p,
                        label: labels.into_iter().next(),
                    })
                }
            }
            2 => {
                let a = &paths[0];
                let b = &paths[1];
                match (a.is_dir(), b.is_dir()) {
                    (true, true) => Ok(Self::Dirs {
                        left: paths[0].clone(),
                        right: paths[1].clone(),
                    }),
                    (false, false) => Ok(Self::Files {
                        paths,
                        labels,
                        output,
                    }),
                    _ => Err("Cannot compare a directory with a regular file.".into()),
                }
            }
            3 => {
                if paths.iter().any(|p| p.is_dir()) {
                    return Err("3-way comparison is supported for files only.".into());
                }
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
            Self::GitRepo(root) | Self::GitFile { repo_root: root, .. } => {
                Some(normalize_path(root, cwd))
            }
            Self::GitDiff(req) => Some(normalize_path(&req.repo_root, cwd)),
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
}

impl Tab {
    fn title(&self) -> String {
        match self {
            Self::Launcher(_) => "New Comparison".into(),
            Self::FileDiff(tab) => tab.title(),
            Self::DirDiff(tab) => tab.title().to_owned(),
            Self::GitVcs(tab) => tab.title().to_owned(),
        }
    }

    fn has_unsaved(&self) -> bool {
        matches!(self, Self::FileDiff(tab) if tab.has_unsaved_changes())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
}

const BASE_WINDOW_TITLE: &str = "contra";
const MIN_EFFECTIVE_ZOOM: f32 = 0.2;
const MAX_EFFECTIVE_ZOOM: f32 = 5.0;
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
    font_generation: u64,
    base_scale: f32,
    user_zoom: f32,
    prefs_dirty: bool,
    window_size_dirty: bool,
    pending_close_id: Option<u64>,
    pending_quit: bool,
    allow_close: bool,
    is_fullscreen: bool,
    is_maximized: bool,
    last_window_title: String,
}

impl ContraApp {
    pub fn new(
        ctx: &egui::Context,
        initial: LaunchTarget,
        loaded: LoadedSettings,
        base_scale: f32,
    ) -> Self {
        let base_scale = if base_scale.is_finite() && base_scale > 0.0 {
            base_scale.clamp(MIN_EFFECTIVE_ZOOM, MAX_EFFECTIVE_ZOOM)
        } else {
            1.0
        };
        // Apply the initial GNOME DPI baseline directly on Options before Frame 0 so
        // egui-winit computes the initial screen_rect at the right scale without
        // Context::begin_pass rescaling its default placeholder screen_rect.
        // Keyboard zoom is handled explicitly below so Ctrl+0 resets to `base_scale`.
        ctx.options_mut(|o| {
            o.zoom_with_keyboard = false;
            o.zoom_factor = base_scale;
        });
        loaded.settings.theme.apply_to_ctx(ctx);
        apply_ui_font_size(ctx, loaded.settings.ui_font_size);
        let mut settings_dialog = SettingsDialog::default();
        let mut font_state = FontState::default();
        for slot in FontSlot::ALL {
            if let Some(family) = loaded.settings.font_family(slot).as_deref() {
                if let Err(err) = font_state.load_slot(slot, Some(family), None) {
                    eprintln!("contra: warning: {err}");
                    settings_dialog.set_font_error(slot, Some(err));
                }
            }
        }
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
            font_generation: 0,
            base_scale,
            user_zoom: 1.0,
            prefs_dirty: false,
            window_size_dirty: false,
            pending_close_id: None,
            pending_quit: false,
            allow_close: false,
            is_fullscreen: false,
            is_maximized: false,
            last_window_title: String::new(),
        };
        app.open_target(ctx, initial);
        app.last_window_title = app.active_window_title().to_owned();
        app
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
        }
    }

    fn new_file_diff_tab(
        &self,
        ctx: &egui::Context,
        id: u64,
        title: String,
        specs: Vec<PaneSpec>,
    ) -> FileDiffTab {
        FileDiffTab::new(
            ctx,
            id,
            title,
            specs,
            &self.settings.file_diff,
            self.settings.trim_blank_lines,
            self.settings.text_filters.clone(),
            &self.settings.filetype_mappings,
            self.settings.theme,
        )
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
        let size = ctx.input(|i| {
            let vp = i.viewport();
            // Preserve the normal unmaximized size and avoid Wayland's missing inner_rect
            // (where inner_position is unsupported) while factoring out temporary UI zoom.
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
            Tab::Launcher(_) => false,
        });
        self.pending_close_id.is_some() || self.pending_quit || tab_modal
    }

    fn open_target(&mut self, ctx: &egui::Context, target: LaunchTarget) {
        let id = self.alloc_id();
        let window_title = target.window_title();
        match target {
            LaunchTarget::Empty => {
                self.push_tab(id, Tab::Launcher(LauncherState::default()), window_title, true)
            }
            LaunchTarget::Files {
                paths,
                labels,
                output,
            } => {
                let count = paths.len();
                let mut specs = Vec::with_capacity(count);
                let mut names = Vec::with_capacity(count);
                for (i, path) in paths.into_iter().enumerate() {
                    let label = labels
                        .get(i)
                        .cloned()
                        .unwrap_or_else(|| crate::path_display_name(&path));
                    names.push(label.clone());
                    let save_path = if count == 3 && i == 1 {
                        output.clone().or_else(|| Some(path.clone()))
                    } else if count == 2 && i == 1 && output.is_some() {
                        output.clone()
                    } else {
                        Some(path.clone())
                    };
                    let (source, reload_source) = if path.exists() {
                        (PaneSource::File(path.clone()), None)
                    } else {
                        (
                            PaneSource::Empty {
                                notice: Some(format!("New file (does not exist yet): {}", path.display())),
                                read_only: false,
                            },
                            Some(PaneSource::File(path.clone())),
                        )
                    };
                    specs.push(PaneSpec {
                        label,
                        path: Some(path),
                        save_path,
                        source,
                        reload_source,
                    });
                }
                let title = names.join(" | ");
                let tab = self.new_file_diff_tab(ctx, id, title, specs);
                self.push_tab(id, Tab::FileDiff(Box::new(tab)), window_title, false);
            }
            LaunchTarget::Dirs { left, right } => {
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
            LaunchTarget::GitRepo(root) => {
                let req = GitDiffRequest::status(root);
                let tab = GitVcsTab::new(ctx, id, req, &self.settings.git_vcs);
                self.push_tab(id, Tab::GitVcs(Box::new(tab)), window_title, true);
            }
            LaunchTarget::GitDiff(request) => {
                let tab = GitVcsTab::new(ctx, id, request, &self.settings.git_vcs);
                self.push_tab(id, Tab::GitVcs(Box::new(tab)), window_title, true);
            }
            LaunchTarget::GitFile {
                repo_root,
                rel_path,
                abs_path,
                label,
            } => {
                let rel_display = rel_path.display().to_string();
                let right_label = label.unwrap_or_else(|| rel_display.clone());
                let specs = vec![
                    PaneSpec {
                        label: format!("HEAD:{rel_display}"),
                        path: None,
                        save_path: None,
                        source: PaneSource::GitBlob {
                            repo_root,
                            spec: git_blob_spec("HEAD:", &rel_path),
                            syntax_hint: abs_path.clone(),
                            missing_notice: "File does not exist in HEAD.".into(),
                            worktree_match: None,
                        },
                        reload_source: None,
                    },
                    PaneSpec {
                        label: right_label,
                        path: Some(abs_path.clone()),
                        save_path: Some(abs_path.clone()),
                        source: PaneSource::File(abs_path),
                        reload_source: None,
                    },
                ];
                let tab = self.new_file_diff_tab(ctx, id, format!("HEAD <> {rel_display}"), specs);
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

    fn request_close_tab(&mut self, index: usize) {
        let Some(entry) = self.tabs.get(index) else {
            return;
        };
        if entry.kind.has_unsaved() {
            self.pending_close_id = Some(entry.id);
        } else {
            self.force_close_tab(index);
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
        let action = ctx.input_mut(|i| crate::consume_exact_binding(i, BINDINGS));
        match action {
            Some(WinAction::Quit) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Some(WinAction::NewTab) => {
                self.push_launcher_tab();
            }
            Some(WinAction::CloseTab) => self.request_close_tab(self.active),
            Some(WinAction::ToggleFullscreen) => {
                let current = ctx
                    .input(|i| i.viewport().fullscreen)
                    .unwrap_or(self.is_fullscreen);
                self.is_fullscreen = !current;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.is_fullscreen));
            }
            Some(WinAction::ToggleMaximize) => {
                let current_fullscreen = ctx
                    .input(|i| i.viewport().fullscreen)
                    .unwrap_or(self.is_fullscreen);
                if current_fullscreen {
                    self.is_fullscreen = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                    self.is_maximized = true;
                } else {
                    let current = ctx
                        .input(|i| i.viewport().maximized)
                        .unwrap_or(self.is_maximized);
                    self.is_maximized = !current;
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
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
        use egui::gui_zoom::kb_shortcuts;
        let next_user_zoom = ctx.input_mut(|i| {
            if i.consume_shortcut(&kb_shortcuts::ZOOM_RESET) {
                Some(1.0)
            } else if i.consume_shortcut(&kb_shortcuts::ZOOM_IN)
                || i.consume_shortcut(&kb_shortcuts::ZOOM_IN_SECONDARY)
            {
                Some(step_user_zoom(self.base_scale, self.user_zoom, USER_ZOOM_STEP))
            } else if i.consume_shortcut(&kb_shortcuts::ZOOM_OUT) {
                Some(step_user_zoom(self.base_scale, self.user_zoom, -USER_ZOOM_STEP))
            } else {
                None
            }
        });
        if let Some(zoom) = next_user_zoom {
            self.user_zoom = zoom;
            let effective =
                (self.base_scale * self.user_zoom).clamp(MIN_EFFECTIVE_ZOOM, MAX_EFFECTIVE_ZOOM);
            ctx.set_zoom_factor(effective);
        }
    }

    fn force_close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.push_launcher_tab();
        } else if index < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.focus_active_file_tab();
    }

    fn show_tab_bar(&mut self, ctx: &egui::Context) {
        let mut close_idx = None;
        let mut add_launcher = false;
        let mut switched_tab = false;
        let modal_open = self.has_modal_open();
        TopBottomPanel::top("tab_bar").show(ctx, |ui| {
            ui.add_enabled_ui(!modal_open, |ui| {
                ui.horizontal(|ui| {
                    for (i, entry) in self.tabs.iter().enumerate() {
                        let selected = i == self.active;
                        if ui.selectable_label(selected, entry.kind.title()).clicked() {
                            self.active = i;
                            switched_tab = true;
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
                            if self.settings_dialog.open {
                                self.settings_dialog.open = false;
                                switched_tab = true;
                            } else {
                                self.font_catalog.retry_if_failed(ctx);
                                self.settings_dialog.open();
                            }
                        }
                    });
                });
            });
        });
        if switched_tab {
            self.focus_active_file_tab();
        }
        if let Some(idx) = close_idx {
            self.request_close_tab(idx);
        }
        if add_launcher {
            self.push_launcher_tab();
        }
    }

    fn show_unsaved_dialog(&mut self, ctx: &egui::Context) {
        if let Some(tab_id) = self.pending_close_id {
            let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
                self.pending_close_id = None;
                return;
            };
            match show_confirm_dialog(
                ctx,
                "This comparison tab has unsaved edits.",
                "Save & Close",
                "Discard",
            ) {
                Some(ConfirmChoice::Save) => {
                    let saved = match &mut self.tabs[idx].kind {
                        Tab::FileDiff(tab) => tab.save_all(),
                        _ => true,
                    };
                    if saved {
                        self.force_close_tab(idx);
                    } else {
                        self.active = idx;
                        if !self.has_modal_open() {
                            self.focus_active_file_tab();
                        }
                        ctx.request_repaint();
                    }
                    self.pending_close_id = None;
                }
                Some(ConfirmChoice::Discard) => {
                    self.force_close_tab(idx);
                    self.pending_close_id = None;
                }
                Some(ConfirmChoice::Cancel) => {
                    self.pending_close_id = None;
                    self.focus_active_file_tab();
                    ctx.request_repaint();
                }
                None => {}
            }
        } else if self.pending_quit {
            match show_confirm_dialog(
                ctx,
                "One or more tabs have unsaved edits. Quit anyway?",
                "Save All & Quit",
                "Discard & Quit",
            ) {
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
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                Some(ConfirmChoice::Discard) => {
                    self.pending_quit = false;
                    self.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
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
    save_label: &str,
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
                if ui.button(save_label).clicked() {
                    choice = Some(ConfirmChoice::Save);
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

impl eframe::App for ContraApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_close
            && self.tabs.iter().any(|t| t.kind.has_unsaved())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.pending_quit = true;
        }

        if !self.has_modal_open() {
            self.handle_window_shortcuts(ctx);
        }

        let prefs_before = self.prefs_snapshot();
        self.capture_window_size(ctx);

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
        self.font_catalog.poll();
        let tab_shortcuts_enabled = !modal_open && !settings_was_open;
        let mut dir_action = None;
        let mut git_action = None;
        let mut launched = None;

        let editor_view_opts = EditorViewOptions {
            wrap_lines: self.settings.wrap_lines,
            wrap_width: self.settings.wrap_width,
            show_line_numbers: self.settings.show_line_numbers,
            tab_width: self.settings.tab_width,
            insert_spaces_for_tabs: self.settings.insert_spaces_for_tabs,
            highlight_current_line: self.settings.highlight_current_line,
            syntax_highlight: self.settings.syntax_highlight,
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
                            git_action = vcs_tab.show(
                                ui,
                                &mut self.settings.git_vcs,
                                &palette,
                                self.settings.tree_font_size,
                                &external_editor,
                                tab_shortcuts_enabled,
                            )
                        }
                    }
                }
            });
        });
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
        if self.prefs_dirty && !dialog_status.defer_persist {
            self.persist_settings();
        }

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

        if self.pending_close_id.is_none() && !self.pending_quit {
            if let Some(entry) = self.tabs.get_mut(self.active) {
                match &mut entry.kind {
                    Tab::FileDiff(file_tab) => file_tab.show_modal(ctx, &palette),
                    Tab::DirDiff(dir_tab) => dir_tab.show_modal(ctx, &palette),
                    Tab::GitVcs(vcs_tab) => vcs_tab.show_modal(ctx, &palette),
                    Tab::Launcher(_) => {}
                }
            }
        }
        self.show_unsaved_dialog(ctx);
        self.handle_zoom_shortcuts(ctx);
        self.sync_window_title(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.prefs_dirty || self.window_size_dirty {
            self.persist_settings();
        }
    }
}

fn show_launcher(ui: &mut Ui, state: &mut LauncherState, allow_enter: bool) -> Option<LaunchTarget> {
    let mut launch = None;
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        ui.set_max_width(560.0);
        ui.heading("contra — New Comparison");
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.selectable_value(&mut state.mode, LauncherMode::TwoWayFile, "2-way File");
            ui.selectable_value(&mut state.mode, LauncherMode::ThreeWayFile, "3-way File");
            ui.selectable_value(&mut state.mode, LauncherMode::TwoWayDir, "Directory Diff");
            ui.selectable_value(&mut state.mode, LauncherMode::GitRepo, "Git Repository");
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
        let submit =
            ui.button("Compare").clicked() || (allow_enter && ui.input(|i| i.key_pressed(Key::Enter)));
        if submit {
            let trimmed = |s: &str| PathBuf::from(s.trim());
            let result = match state.mode {
                LauncherMode::TwoWayFile => {
                    LaunchTarget::from_cli(vec![trimmed(&state.path_a), trimmed(&state.path_b)], vec![], None)
                }
                LauncherMode::ThreeWayFile => {
                    let out = (!state.output.trim().is_empty()).then(|| trimmed(&state.output));
                    LaunchTarget::from_cli(
                        vec![trimmed(&state.path_a), trimmed(&state.path_b), trimmed(&state.path_c)],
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
                    let p = if state.path_a.trim().is_empty() {
                        PathBuf::from(".")
                    } else {
                        trimmed(&state.path_a)
                    };
                    LaunchTarget::from_cli(vec![p], vec![], None)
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
            let (source, reload_source) = if abs_work.exists() {
                (PaneSource::File(abs_work.clone()), None)
            } else {
                (
                    PaneSource::Empty {
                        notice: Some("Deleted in working tree.".into()),
                        read_only: false,
                    },
                    Some(PaneSource::File(abs_work.clone())),
                )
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

/// Lexically resolves `path` against `cwd` (when relative) and collapses `.` / `..`
/// components without requiring the path to exist on disk or dereferencing symlinks.
fn normalize_path(path: &Path, cwd: Option<&Path>) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(base) = cwd {
        base.join(path)
    } else {
        path.to_path_buf()
    };
    let mut parts: Vec<Component<'_>> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir) => {}
                _ => parts.push(comp),
            },
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                parts.push(comp);
            }
        }
    }
    if parts.is_empty() {
        PathBuf::from(".")
    } else {
        parts.iter().collect()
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

fn step_user_zoom(base_scale: f32, current_user_zoom: f32, delta: f32) -> f32 {
    let min_zoom = (MIN_EFFECTIVE_ZOOM / base_scale).max(MIN_EFFECTIVE_ZOOM);
    let max_zoom = (MAX_EFFECTIVE_ZOOM / base_scale).min(MAX_EFFECTIVE_ZOOM);
    let stepped = ((current_user_zoom + delta) * 10.0).round() / 10.0;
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

        let max_zoom = MAX_EFFECTIVE_ZOOM / base;
        let clamped_high = step_user_zoom(base, max_zoom, USER_ZOOM_STEP);
        assert!((clamped_high - max_zoom).abs() < 1e-6);
        let stepped_down = step_user_zoom(base, clamped_high, -USER_ZOOM_STEP);
        assert!(stepped_down < clamped_high);
        assert!((base * stepped_down) < MAX_EFFECTIVE_ZOOM);
    }

    #[test]
    fn contra_app_initializes_zoom_factor_to_base_scale() {
        let ctx = egui::Context::default();
        let loaded = LoadedSettings {
            settings: Settings::default(),
            load_failed: false,
        };
        let _app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.5);
        assert_eq!(ctx.zoom_factor(), 1.5);
        assert!(!ctx.options(|o| o.zoom_with_keyboard));

        for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let ctx = egui::Context::default();
            let loaded = LoadedSettings {
                settings: Settings::default(),
                load_failed: false,
            };
            let _app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, invalid);
            assert_eq!(ctx.zoom_factor(), 1.0);
        }
    }

    #[test]
    fn zoom_shortcuts_scale_and_reset_relative_to_base_scale() {
        let ctx = egui::Context::default();
        let loaded = LoadedSettings {
            settings: Settings::default(),
            load_failed: false,
        };
        let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.5);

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

        send_ctrl_key(&ctx, &mut app, Key::Minus);
        assert!((ctx.zoom_factor() - 1.5).abs() < 1e-5);

        send_ctrl_key(&ctx, &mut app, Key::Minus);
        assert!((ctx.zoom_factor() - 1.35).abs() < 1e-5);

        send_ctrl_key(&ctx, &mut app, Key::Num0);
        assert!((ctx.zoom_factor() - 1.5).abs() < 1e-5);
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
            LaunchTarget::GitRepo(PathBuf::from("/home/omakoto/src/meldrs"))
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
                label: None,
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

        // Closing every tab falls back to a fresh Launcher tab and restores `"contra"`.
        while app.tabs.len() > 1 {
            app.force_close_tab(app.tabs.len() - 1);
        }
        app.force_close_tab(0);
        assert_eq!(collect_title_cmds(&ctx, &mut app), vec!["contra".to_owned()]);
    }
}
