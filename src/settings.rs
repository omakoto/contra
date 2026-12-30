use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::diff_engine::{
    deserialize_whitespace_mode, DiffAlgorithmChoice, DiffOptions, MoveDetectionMode,
    WhitespaceMode,
};
use crate::dir_diff::{DirCompareOptions, DirFilter};
use crate::external_editor::ExternalEditorConfig;
use crate::filters::{
    default_file_filters, default_text_filters, FileFilterRule, TextFilterRule,
};
use crate::fonts::FontSlot;
use crate::repo_top::default_repo_frequently_modified_dirs;
use crate::syntax::FiletypeMappingRule;
use crate::text_buf::write_file_atomic;
use crate::theme::{
    sanitize_font_coverage_gamma, sanitize_text_color_gamma, DiffColorStrength, ThemeId,
    DEFAULT_FONT_COVERAGE_GAMMA, DEFAULT_TEXT_COLOR_GAMMA,
};

pub const DEFAULT_WINDOW_SIZE: [f32; 2] = [1360.0, 860.0];
pub const MIN_WINDOW_SIZE: [f32; 2] = [640.0, 400.0];
pub const DEFAULT_FONT_SIZE: f32 = 13.0;
pub const DEFAULT_UI_FONT_SIZE: f32 = 12.5;
pub const MIN_FONT_SIZE: f32 = 8.0;
pub const MAX_FONT_SIZE: f32 = 32.0;
pub const DEFAULT_WRAP_WIDTH: usize = 100;
pub const MIN_WRAP_WIDTH: usize = 10;
pub const MAX_WRAP_WIDTH: usize = 1000;
pub const DEFAULT_TAB_WIDTH: usize = 8;
pub const MIN_TAB_WIDTH: usize = 1;
pub const MAX_TAB_WIDTH: usize = 32;
pub const DEFAULT_GIT_LOG_PREVIEW_HEIGHT: f32 = 210.0;
pub const MIN_GIT_LOG_PREVIEW_HEIGHT: f32 = 80.0;
pub const MAX_GIT_LOG_PREVIEW_HEIGHT: f32 = 1200.0;
pub const DEFAULT_UI_ZOOM: f32 = 1.0;
pub const MIN_UI_ZOOM: f32 = 0.1;
pub const MAX_UI_ZOOM: f32 = 4.0;
pub const DEFAULT_VERTICAL_TAB_BAR_WIDTH: f32 = 200.0;
pub const MIN_VERTICAL_TAB_BAR_WIDTH: f32 = 120.0;
pub const MAX_VERTICAL_TAB_BAR_WIDTH: f32 = 420.0;
pub const DEFAULT_WHEEL_SCROLL_SPEED: f32 = 3.0;
pub const MIN_WHEEL_SCROLL_SPEED: f32 = 1.0;
pub const MAX_WHEEL_SCROLL_SPEED: f32 = 10.0;
pub const MAX_RECENT_GIT_REPO_DIRS: usize = 9;

/// Where the tab bar is docked in the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabBarPosition {
    /// Horizontal strip along the top edge.
    #[default]
    Top,
    /// Vertical list along the left edge.
    Left,
}

impl TabBarPosition {
    pub fn is_vertical(self) -> bool {
        self == Self::Left
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeId,
    pub diff_color_strength: DiffColorStrength,
    pub text_gamma: TextGammaSettings,
    pub font_family: Option<String>,
    pub font_size: f32,
    pub tree_font_family: Option<String>,
    pub tree_font_size: f32,
    pub ui_font_family: Option<String>,
    pub ui_font_size: f32,
    pub wrap_lines: bool,
    pub wrap_to_window: bool,
    pub wrap_width: usize,
    pub show_line_numbers: bool,
    pub tab_width: usize,
    pub insert_spaces_for_tabs: bool,
    pub highlight_current_line: bool,
    pub syntax_highlight: bool,
    pub show_whitespace: bool,
    pub use_default_system_editor: bool,
    pub external_editor_command: String,
    pub file_filters: Vec<FileFilterRule>,
    pub trim_blank_lines: bool,
    pub text_filters: Vec<TextFilterRule>,
    pub filetype_mappings: Vec<FiletypeMappingRule>,
    pub repo_frequently_modified_dirs: Vec<String>,
    pub recent_git_repo_dirs: Vec<String>,
    pub check_for_updates: bool,
    pub tab_bar_position: TabBarPosition,
    pub vertical_tab_bar_width: f32,
    pub wheel_scroll_speed: f32,
    pub window_size: [f32; 2],
    pub ui_zoom: f32,
    pub git_log_preview_height: f32,
    pub diff_pane_splits: DiffPaneSplits,
    pub file_diff: FileDiffSettings,
    pub dir_diff: DirDiffSettings,
    pub git_vcs: GitVcsSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeId::default(),
            diff_color_strength: DiffColorStrength::default(),
            text_gamma: TextGammaSettings::default(),
            font_family: None,
            font_size: DEFAULT_FONT_SIZE,
            tree_font_family: None,
            tree_font_size: DEFAULT_FONT_SIZE,
            ui_font_family: None,
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            wrap_lines: false,
            wrap_to_window: false,
            wrap_width: DEFAULT_WRAP_WIDTH,
            show_line_numbers: true,
            tab_width: DEFAULT_TAB_WIDTH,
            insert_spaces_for_tabs: true,
            highlight_current_line: true,
            syntax_highlight: true,
            show_whitespace: false,
            use_default_system_editor: true,
            external_editor_command: String::new(),
            file_filters: default_file_filters(),
            trim_blank_lines: false,
            text_filters: default_text_filters(),
            filetype_mappings: Vec::new(),
            repo_frequently_modified_dirs: default_repo_frequently_modified_dirs(),
            recent_git_repo_dirs: Vec::new(),
            check_for_updates: true,
            tab_bar_position: TabBarPosition::default(),
            vertical_tab_bar_width: DEFAULT_VERTICAL_TAB_BAR_WIDTH,
            wheel_scroll_speed: DEFAULT_WHEEL_SCROLL_SPEED,
            window_size: DEFAULT_WINDOW_SIZE,
            ui_zoom: DEFAULT_UI_ZOOM,
            git_log_preview_height: DEFAULT_GIT_LOG_PREVIEW_HEIGHT,
            diff_pane_splits: DiffPaneSplits::default(),
            file_diff: FileDiffSettings::default(),
            dir_diff: DirDiffSettings::default(),
            git_vcs: GitVcsSettings::default(),
        }
    }
}

impl Settings {
    pub fn external_editor_config(&self) -> ExternalEditorConfig {
        ExternalEditorConfig {
            use_default_system_editor: self.use_default_system_editor,
            command: self.external_editor_command.clone(),
        }
    }

    /// Records a top-level Git repository root or Android `repo` top directory
    /// at the front of the MRU list (capped at [`MAX_RECENT_GIT_REPO_DIRS`]).
    /// Returns `true` when the persisted list changed.
    pub fn record_recent_git_repo_dir(&mut self, dir: &Path) -> bool {
        let cwd = env::current_dir().ok();
        self.record_recent_git_repo_dir_with_cwd(dir, cwd.as_deref())
    }

    pub(crate) fn record_recent_git_repo_dir_with_cwd(
        &mut self,
        dir: &Path,
        cwd: Option<&Path>,
    ) -> bool {
        if dir.as_os_str().is_empty() {
            return false;
        }
        let normalized = crate::git_vcs::normalize_canonical_path(crate::normalize_path(dir, cwd));
        let Some(entry) = normalized.to_str() else {
            return false;
        };
        if entry.trim().is_empty() {
            return false;
        }
        if self.recent_git_repo_dirs.first().map(String::as_str) == Some(entry)
            && self.recent_git_repo_dirs.len() <= MAX_RECENT_GIT_REPO_DIRS
            && self
                .recent_git_repo_dirs
                .iter()
                .skip(1)
                .all(|existing| existing != entry)
        {
            return false;
        }
        self.recent_git_repo_dirs.retain(|existing| existing != entry);
        self.recent_git_repo_dirs.insert(0, entry.to_owned());
        self.recent_git_repo_dirs.truncate(MAX_RECENT_GIT_REPO_DIRS);
        true
    }
}

pub struct LoadedSettings {
    pub settings: Settings,
    pub load_failed: bool,
}

/// Per-polarity text rendering gamma settings. Light and dark themes store
/// independent values because darkening RGB raises contrast on light surfaces
/// while lowering it on dark surfaces, and users may tune glyph coverage
/// independently for light vs. dark backgrounds.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextGammaSettings {
    pub light_color: f32,
    pub dark_color: f32,
    pub light_font_coverage: f32,
    pub dark_font_coverage: f32,
}

impl Default for TextGammaSettings {
    fn default() -> Self {
        Self {
            light_color: DEFAULT_TEXT_COLOR_GAMMA,
            dark_color: DEFAULT_TEXT_COLOR_GAMMA,
            light_font_coverage: DEFAULT_FONT_COVERAGE_GAMMA,
            dark_font_coverage: DEFAULT_FONT_COVERAGE_GAMMA,
        }
    }
}

impl TextGammaSettings {
    pub fn color_gamma(self, dark: bool) -> f32 {
        if dark {
            self.dark_color
        } else {
            self.light_color
        }
    }

    pub fn color_gamma_mut(&mut self, dark: bool) -> &mut f32 {
        if dark {
            &mut self.dark_color
        } else {
            &mut self.light_color
        }
    }

    pub fn font_coverage_gamma(self, dark: bool) -> f32 {
        if dark {
            self.dark_font_coverage
        } else {
            self.light_font_coverage
        }
    }

    pub fn font_coverage_gamma_mut(&mut self, dark: bool) -> &mut f32 {
        if dark {
            &mut self.dark_font_coverage
        } else {
            &mut self.light_font_coverage
        }
    }

    pub fn to_bits(self) -> [u32; 4] {
        [
            self.light_color.to_bits(),
            self.dark_color.to_bits(),
            self.light_font_coverage.to_bits(),
            self.dark_font_coverage.to_bits(),
        ]
    }

    pub fn sanitized(self) -> Self {
        Self {
            light_color: sanitize_text_color_gamma(self.light_color),
            dark_color: sanitize_text_color_gamma(self.dark_color),
            light_font_coverage: sanitize_font_coverage_gamma(self.light_font_coverage),
            dark_font_coverage: sanitize_font_coverage_gamma(self.dark_font_coverage),
        }
    }

    pub fn merge_diff(&mut self, before: Self, after: Self) {
        if after.light_color.to_bits() != before.light_color.to_bits() {
            self.light_color = after.light_color;
        }
        if after.dark_color.to_bits() != before.dark_color.to_bits() {
            self.dark_color = after.dark_color;
        }
        if after.light_font_coverage.to_bits() != before.light_font_coverage.to_bits() {
            self.light_font_coverage = after.light_font_coverage;
        }
        if after.dark_font_coverage.to_bits() != before.dark_font_coverage.to_bits() {
            self.dark_font_coverage = after.dark_font_coverage;
        }
    }
}

/// Positions of the draggable link-map bars in the file diff view, stored as
/// cumulative fractions (0..1) of the total width available to the editor panes.
/// 2-way and 3-way layouts are remembered independently because a single ratio
/// cannot describe both.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiffPaneSplits {
    pub two_way: f32,
    pub three_way: [f32; 2],
}

pub const DEFAULT_DIFF_PANE_SPLITS: DiffPaneSplits = DiffPaneSplits {
    two_way: 0.5,
    three_way: [1.0 / 3.0, 2.0 / 3.0],
};

impl Default for DiffPaneSplits {
    fn default() -> Self {
        DEFAULT_DIFF_PANE_SPLITS
    }
}

impl DiffPaneSplits {
    /// Returns the bar positions for a layout with `pane_count` panes, or an empty
    /// slice when the count has no persisted splits.
    pub fn get(&self, pane_count: usize) -> &[f32] {
        match pane_count {
            2 => std::slice::from_ref(&self.two_way),
            3 => &self.three_way,
            _ => &[],
        }
    }

    pub fn set(&mut self, pane_count: usize, splits: &[f32]) {
        match (pane_count, splits) {
            (2, &[a]) => self.two_way = a,
            (3, &[a, b]) => self.three_way = [a, b],
            _ => {}
        }
    }

    pub fn to_bits(self) -> [u32; 3] {
        [self.two_way.to_bits(), self.three_way[0].to_bits(), self.three_way[1].to_bits()]
    }

    /// Replaces each layout's splits with the default when they are not finite,
    /// strictly increasing, and strictly inside (0, 1).
    pub fn sanitized(self) -> Self {
        fn valid(splits: &[f32]) -> bool {
            let mut prev = 0.0_f32;
            for &s in splits {
                if !s.is_finite() || s <= prev || s >= 1.0 {
                    return false;
                }
                prev = s;
            }
            true
        }
        Self {
            two_way: if valid(&[self.two_way]) {
                self.two_way
            } else {
                DEFAULT_DIFF_PANE_SPLITS.two_way
            },
            three_way: if valid(&self.three_way) {
                self.three_way
            } else {
                DEFAULT_DIFF_PANE_SPLITS.three_way
            },
        }
    }

    /// Applies only the layouts changed between `before` and `after`.
    pub fn merge_diff(&mut self, before: Self, after: Self) {
        if after.two_way.to_bits() != before.two_way.to_bits() {
            self.two_way = after.two_way;
        }
        if after.three_way.map(f32::to_bits) != before.three_way.map(f32::to_bits) {
            self.three_way = after.three_way;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileDiffSettings {
    pub algorithm: DiffAlgorithmChoice,
    pub move_detection: MoveDetectionMode,
    #[serde(deserialize_with = "deserialize_whitespace_mode")]
    pub ignore_whitespace: WhitespaceMode,
    pub show_inline: bool,
    pub lock_scroll: bool,
    pub find_case_sensitive: bool,
}

impl Default for FileDiffSettings {
    fn default() -> Self {
        let diff = DiffOptions::default();
        Self {
            algorithm: diff.algorithm,
            // Fuzzy is the most useful mode for reviewing refactors (moved and
            // then edited blocks), so the UI enables it out of the box.
            move_detection: MoveDetectionMode::Fuzzy,
            ignore_whitespace: diff.whitespace_mode,
            show_inline: true,
            lock_scroll: true,
            find_case_sensitive: false,
        }
    }
}

impl FileDiffSettings {
    /// Applies only fields toggled between `before` and `after` so an older open
    /// tab does not overwrite unrelated preferences saved from another tab.
    pub fn merge_diff(&mut self, before: Self, after: Self) {
        if after.algorithm != before.algorithm {
            self.algorithm = after.algorithm;
        }
        if after.move_detection != before.move_detection {
            self.move_detection = after.move_detection;
        }
        if after.ignore_whitespace != before.ignore_whitespace {
            self.ignore_whitespace = after.ignore_whitespace;
        }
        if after.show_inline != before.show_inline {
            self.show_inline = after.show_inline;
        }
        if after.lock_scroll != before.lock_scroll {
            self.lock_scroll = after.lock_scroll;
        }
        if after.find_case_sensitive != before.find_case_sensitive {
            self.find_case_sensitive = after.find_case_sensitive;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirDiffSettings {
    pub quick_stat: bool,
    pub show_same: bool,
    pub show_modified: bool,
    pub show_left_only: bool,
    pub show_right_only: bool,
}

impl Default for DirDiffSettings {
    fn default() -> Self {
        let opts = DirCompareOptions::default();
        let filter = DirFilter::default();
        Self {
            quick_stat: opts.quick_stat,
            show_same: filter.show_same,
            show_modified: filter.show_modified,
            show_left_only: filter.show_left_only,
            show_right_only: filter.show_right_only,
        }
    }
}

impl DirDiffSettings {
    /// Applies only fields toggled between `before` and `after` so an older open
    /// tab does not overwrite unrelated preferences saved from another tab.
    pub fn merge_diff(&mut self, before: Self, after: Self) {
        if after.quick_stat != before.quick_stat {
            self.quick_stat = after.quick_stat;
        }
        if after.show_same != before.show_same {
            self.show_same = after.show_same;
        }
        if after.show_modified != before.show_modified {
            self.show_modified = after.show_modified;
        }
        if after.show_left_only != before.show_left_only {
            self.show_left_only = after.show_left_only;
        }
        if after.show_right_only != before.show_right_only {
            self.show_right_only = after.show_right_only;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitVcsSettings {
    pub show_modified: bool,
    pub show_added: bool,
    pub show_deleted: bool,
    pub show_conflicted: bool,
}

impl Default for GitVcsSettings {
    fn default() -> Self {
        Self {
            show_modified: true,
            show_added: true,
            show_deleted: true,
            show_conflicted: true,
        }
    }
}

impl GitVcsSettings {
    /// Applies only fields toggled between `before` and `after` so an older open
    /// tab does not overwrite unrelated preferences saved from another tab.
    pub fn merge_diff(&mut self, before: Self, after: Self) {
        if after.show_modified != before.show_modified {
            self.show_modified = after.show_modified;
        }
        if after.show_added != before.show_added {
            self.show_added = after.show_added;
        }
        if after.show_deleted != before.show_deleted {
            self.show_deleted = after.show_deleted;
        }
        if after.show_conflicted != before.show_conflicted {
            self.show_conflicted = after.show_conflicted;
        }
    }
}

impl Settings {
    pub fn font_family(&self, slot: FontSlot) -> &Option<String> {
        match slot {
            FontSlot::Editor => &self.font_family,
            FontSlot::Tree => &self.tree_font_family,
            FontSlot::Ui => &self.ui_font_family,
        }
    }

    pub fn font_family_mut(&mut self, slot: FontSlot) -> &mut Option<String> {
        match slot {
            FontSlot::Editor => &mut self.font_family,
            FontSlot::Tree => &mut self.tree_font_family,
            FontSlot::Ui => &mut self.ui_font_family,
        }
    }

    pub fn load() -> LoadedSettings {
        let Some(path) = settings_path() else {
            return LoadedSettings {
                settings: Self::default(),
                load_failed: false,
            };
        };
        match Self::load_from_path(&path) {
            Ok(settings) => LoadedSettings {
                settings,
                load_failed: false,
            },
            Err(err) => {
                eprintln!(
                    "contra: warning: {err}; using defaults and leaving existing settings file untouched"
                );
                LoadedSettings {
                    settings: Self::default(),
                    load_failed: true,
                }
            }
        }
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        match Self::read_existing_from_path(path) {
            Ok(Some(settings)) => Ok(settings),
            Ok(None) => Ok(Self::default()),
            Err(err) if err.kind() == io::ErrorKind::InvalidData => Err(err.to_string()),
            Err(err) => Err(format!("failed to read {}: {err}", path.display())),
        }
    }

    fn read_existing_from_path(path: &Path) -> io::Result<Option<Self>> {
        let content = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let settings = Self::parse_and_sanitize(&content).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse {}: {err}", path.display()),
            )
        })?;
        Ok(Some(settings))
    }

    fn parse_and_sanitize(content: &str) -> Result<Self, serde_json::Error> {
        let mut settings: Self = serde_json::from_str(content)?;
        settings.font_family = sanitize_font_family(settings.font_family);
        settings.font_size = sanitize_font_size(settings.font_size, DEFAULT_FONT_SIZE);
        settings.tree_font_family = sanitize_font_family(settings.tree_font_family);
        settings.tree_font_size = sanitize_font_size(settings.tree_font_size, DEFAULT_FONT_SIZE);
        settings.ui_font_family = sanitize_font_family(settings.ui_font_family);
        settings.ui_font_size = sanitize_font_size(settings.ui_font_size, DEFAULT_UI_FONT_SIZE);
        settings.wrap_width = sanitize_wrap_width(settings.wrap_width);
        settings.tab_width = sanitize_tab_width(settings.tab_width);
        settings.window_size = [
            sanitize_dim(settings.window_size[0], MIN_WINDOW_SIZE[0], DEFAULT_WINDOW_SIZE[0]),
            sanitize_dim(settings.window_size[1], MIN_WINDOW_SIZE[1], DEFAULT_WINDOW_SIZE[1]),
        ];
        settings.ui_zoom = sanitize_ui_zoom(settings.ui_zoom);
        settings.git_log_preview_height = if settings.git_log_preview_height.is_finite() {
            settings
                .git_log_preview_height
                .clamp(MIN_GIT_LOG_PREVIEW_HEIGHT, MAX_GIT_LOG_PREVIEW_HEIGHT)
        } else {
            DEFAULT_GIT_LOG_PREVIEW_HEIGHT
        };
        settings.vertical_tab_bar_width = if settings.vertical_tab_bar_width.is_finite() {
            settings
                .vertical_tab_bar_width
                .clamp(MIN_VERTICAL_TAB_BAR_WIDTH, MAX_VERTICAL_TAB_BAR_WIDTH)
        } else {
            DEFAULT_VERTICAL_TAB_BAR_WIDTH
        };
        settings.wheel_scroll_speed = sanitize_wheel_scroll_speed(settings.wheel_scroll_speed);
        settings.text_gamma = settings.text_gamma.sanitized();
        settings.diff_pane_splits = settings.diff_pane_splits.sanitized();
        settings.recent_git_repo_dirs =
            sanitize_recent_git_repo_dirs(settings.recent_git_repo_dirs);
        Ok(settings)
    }

    /// Applies only the fields changed between `before` and `after` onto `self`
    /// so concurrent `contra` instances preserve each other's unrelated edits.
    pub fn merge_diff(&mut self, before: &Self, after: &Self) {
        let Self {
            theme,
            diff_color_strength,
            text_gamma,
            font_family,
            font_size,
            tree_font_family,
            tree_font_size,
            ui_font_family,
            ui_font_size,
            wrap_lines,
            wrap_to_window,
            wrap_width,
            show_line_numbers,
            tab_width,
            insert_spaces_for_tabs,
            highlight_current_line,
            syntax_highlight,
            show_whitespace,
            use_default_system_editor,
            external_editor_command,
            file_filters,
            trim_blank_lines,
            text_filters,
            filetype_mappings,
            repo_frequently_modified_dirs,
            recent_git_repo_dirs,
            check_for_updates,
            tab_bar_position,
            vertical_tab_bar_width,
            wheel_scroll_speed,
            window_size,
            ui_zoom,
            git_log_preview_height,
            diff_pane_splits,
            file_diff,
            dir_diff,
            git_vcs,
        } = after;

        if *theme != before.theme {
            self.theme = *theme;
        }
        if *diff_color_strength != before.diff_color_strength {
            self.diff_color_strength = *diff_color_strength;
        }
        self.text_gamma.merge_diff(before.text_gamma, *text_gamma);
        if *font_family != before.font_family {
            self.font_family = font_family.clone();
        }
        if font_size.to_bits() != before.font_size.to_bits() {
            self.font_size = *font_size;
        }
        if *tree_font_family != before.tree_font_family {
            self.tree_font_family = tree_font_family.clone();
        }
        if tree_font_size.to_bits() != before.tree_font_size.to_bits() {
            self.tree_font_size = *tree_font_size;
        }
        if *ui_font_family != before.ui_font_family {
            self.ui_font_family = ui_font_family.clone();
        }
        if ui_font_size.to_bits() != before.ui_font_size.to_bits() {
            self.ui_font_size = *ui_font_size;
        }
        if *wrap_lines != before.wrap_lines {
            self.wrap_lines = *wrap_lines;
        }
        if *wrap_to_window != before.wrap_to_window {
            self.wrap_to_window = *wrap_to_window;
        }
        if *wrap_width != before.wrap_width {
            self.wrap_width = *wrap_width;
        }
        if *show_line_numbers != before.show_line_numbers {
            self.show_line_numbers = *show_line_numbers;
        }
        if *tab_width != before.tab_width {
            self.tab_width = *tab_width;
        }
        if *insert_spaces_for_tabs != before.insert_spaces_for_tabs {
            self.insert_spaces_for_tabs = *insert_spaces_for_tabs;
        }
        if *highlight_current_line != before.highlight_current_line {
            self.highlight_current_line = *highlight_current_line;
        }
        if *syntax_highlight != before.syntax_highlight {
            self.syntax_highlight = *syntax_highlight;
        }
        if *show_whitespace != before.show_whitespace {
            self.show_whitespace = *show_whitespace;
        }
        if *use_default_system_editor != before.use_default_system_editor {
            self.use_default_system_editor = *use_default_system_editor;
        }
        if *external_editor_command != before.external_editor_command {
            self.external_editor_command = external_editor_command.clone();
        }
        if *file_filters != before.file_filters {
            self.file_filters = file_filters.clone();
        }
        if *trim_blank_lines != before.trim_blank_lines {
            self.trim_blank_lines = *trim_blank_lines;
        }
        if *text_filters != before.text_filters {
            self.text_filters = text_filters.clone();
        }
        if *filetype_mappings != before.filetype_mappings {
            self.filetype_mappings = filetype_mappings.clone();
        }
        if *repo_frequently_modified_dirs != before.repo_frequently_modified_dirs {
            self.repo_frequently_modified_dirs = repo_frequently_modified_dirs.clone();
        }
        merge_recent_git_repo_dirs(
            &mut self.recent_git_repo_dirs,
            &before.recent_git_repo_dirs,
            recent_git_repo_dirs,
        );
        if *check_for_updates != before.check_for_updates {
            self.check_for_updates = *check_for_updates;
        }
        if *tab_bar_position != before.tab_bar_position {
            self.tab_bar_position = *tab_bar_position;
        }
        if vertical_tab_bar_width.to_bits() != before.vertical_tab_bar_width.to_bits() {
            self.vertical_tab_bar_width = *vertical_tab_bar_width;
        }
        if wheel_scroll_speed.to_bits() != before.wheel_scroll_speed.to_bits() {
            self.wheel_scroll_speed = *wheel_scroll_speed;
        }
        if window_size[0].to_bits() != before.window_size[0].to_bits()
            || window_size[1].to_bits() != before.window_size[1].to_bits()
        {
            self.window_size = *window_size;
        }
        if ui_zoom.to_bits() != before.ui_zoom.to_bits() {
            self.ui_zoom = *ui_zoom;
        }
        if git_log_preview_height.to_bits() != before.git_log_preview_height.to_bits() {
            self.git_log_preview_height = *git_log_preview_height;
        }
        self.diff_pane_splits
            .merge_diff(before.diff_pane_splits, *diff_pane_splits);
        self.file_diff.merge_diff(before.file_diff, *file_diff);
        self.dir_diff.merge_diff(before.dir_diff, *dir_diff);
        self.git_vcs.merge_diff(before.git_vcs, *git_vcs);
    }

    pub fn save_merged(&self, baseline: &Self) -> Result<(), String> {
        #[cfg(test)]
        {
            let _ = baseline;
            panic!(
                "Settings::save_merged writes the user's real settings file; \
                 tests must call Settings::save_merged_to_path with a temporary path \
                 or construct LoadedSettings with load_failed: true"
            );
        }
        #[cfg(not(test))]
        {
            let Some(path) = settings_path() else {
                #[cfg(windows)]
                let msg = "could not determine config directory (no absolute XDG_CONFIG_HOME, APPDATA, or HOME set)";
                #[cfg(not(windows))]
                let msg =
                    "could not determine config directory (no absolute XDG_CONFIG_HOME or HOME set)";
                return Err(msg.into());
            };
            self.save_merged_to_path(&path, baseline)
                .map_err(|err| format!("failed to save {}: {err}", path.display()))
        }
    }

    pub fn save_merged_to_path(&self, path: &Path, baseline: &Self) -> io::Result<()> {
        // Propagate read and parse errors when an on-disk settings file exists so a
        // transient permission error or syntax error never overwrites user settings.
        let to_write = match Self::read_existing_from_path(path)? {
            Some(mut on_disk) => {
                on_disk.merge_diff(baseline, self);
                on_disk
            }
            None => self.clone(),
        };
        to_write.save_to_path(path)
    }

    pub fn save_to_path(&self, path: &Path) -> io::Result<()> {
        write_file_atomic(path, true, |writer| {
            serde_json::to_writer_pretty(&mut *writer, self)?;
            writer.write_all(b"\n")
        })
    }
}

fn sanitize_dim(value: f32, min: f32, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value.max(min)
    } else {
        fallback
    }
}

fn sanitize_font_family(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

pub(crate) fn sanitize_ui_zoom(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value.clamp(MIN_UI_ZOOM, MAX_UI_ZOOM)
    } else {
        DEFAULT_UI_ZOOM
    }
}

pub(crate) fn sanitize_wheel_scroll_speed(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value.clamp(MIN_WHEEL_SCROLL_SPEED, MAX_WHEEL_SCROLL_SPEED)
    } else {
        DEFAULT_WHEEL_SCROLL_SPEED
    }
}

fn sanitize_font_size(value: f32, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
    } else {
        fallback
    }
}

fn sanitize_wrap_width(value: usize) -> usize {
    if value == 0 {
        DEFAULT_WRAP_WIDTH
    } else {
        value.clamp(MIN_WRAP_WIDTH, MAX_WRAP_WIDTH)
    }
}

fn sanitize_tab_width(value: usize) -> usize {
    if value == 0 {
        DEFAULT_TAB_WIDTH
    } else {
        value.clamp(MIN_TAB_WIDTH, MAX_TAB_WIDTH)
    }
}

fn sanitize_recent_git_repo_dirs(dirs: Vec<String>) -> Vec<String> {
    let mut sanitized = Vec::with_capacity(dirs.len().min(MAX_RECENT_GIT_REPO_DIRS));
    for dir in dirs {
        if dir.trim().is_empty() || sanitized.iter().any(|existing| existing == &dir) {
            continue;
        }
        sanitized.push(dir);
        if sanitized.len() == MAX_RECENT_GIT_REPO_DIRS {
            break;
        }
    }
    sanitized
}

/// Checks whether `subseq` appears in `haystack` in order, returning the index
/// in `haystack` of the last matched element (or `None` when `subseq` is empty).
fn subsequence_last_match(haystack: &[String], subseq: &[String]) -> Option<Option<usize>> {
    let mut search_from = 0;
    let mut last_matched = None;
    for needle in subseq {
        let rel = haystack[search_from..].iter().position(|h| h == needle)?;
        let idx = search_from + rel;
        last_matched = Some(idx);
        search_from = idx + 1;
    }
    Some(last_matched)
}

/// Merges MRU updates from `before -> after` into `on_disk` so concurrent
/// instances preserve each other's newly opened repositories while still
/// honoring explicit removals.
fn merge_recent_git_repo_dirs(on_disk: &mut Vec<String>, before: &[String], after: &[String]) {
    if after == before {
        return;
    }
    // Find the shortest prefix of `after` whose remaining suffix preserves the
    // relative order of `before`; that prefix contains the newly opened or
    // re-promoted directories in MRU order.
    let mut split = after.len();
    let mut last_matched = None;
    for k in 0..=after.len() {
        if let Some(matched) = subsequence_last_match(before, &after[k..]) {
            split = k;
            last_matched = matched;
            break;
        }
    }
    let promoted = &after[..split];
    // Only when `after` is full could tail entries of `before` have been evicted
    // by capacity rather than explicitly deleted, and at most as many tail entries
    // as genuinely new (not merely re-promoted) items pushed the list past the cap.
    let max_evicted = if after.len() >= MAX_RECENT_GIT_REPO_DIRS {
        let newly_added = promoted
            .iter()
            .filter(|p| !before.iter().any(|b| b == *p))
            .count();
        before
            .len()
            .saturating_add(newly_added)
            .saturating_sub(MAX_RECENT_GIT_REPO_DIRS)
    } else {
        0
    };
    let tail_start = last_matched.map_or(0, |last| last + 1);
    let tail_absent: Vec<usize> = before
        .iter()
        .enumerate()
        .skip(tail_start)
        .filter(|(_, item)| !after.iter().any(|a| a == *item))
        .map(|(idx, _)| idx)
        .collect();
    let evicted_tail_start = tail_absent
        .get(tail_absent.len().saturating_sub(max_evicted))
        .copied();
    let explicitly_removed: Vec<&str> = before
        .iter()
        .enumerate()
        .filter(|(idx, item)| {
            !after.iter().any(|a| a == *item)
                && evicted_tail_start.is_none_or(|evict_from| *idx < evict_from)
        })
        .map(|(_, item)| item.as_str())
        .collect();

    let mut merged = Vec::with_capacity(MAX_RECENT_GIT_REPO_DIRS);
    for dir in promoted {
        if !dir.trim().is_empty() && !merged.iter().any(|existing| existing == dir) {
            merged.push(dir.clone());
            if merged.len() == MAX_RECENT_GIT_REPO_DIRS {
                break;
            }
        }
    }
    for dir in on_disk.iter() {
        if merged.len() == MAX_RECENT_GIT_REPO_DIRS {
            break;
        }
        if !dir.trim().is_empty()
            && !explicitly_removed.contains(&dir.as_str())
            && !merged.iter().any(|existing| existing == dir)
        {
            merged.push(dir.clone());
        }
    }
    *on_disk = merged;
}

pub fn settings_path() -> Option<PathBuf> {
    let xdg = env::var_os("XDG_CONFIG_HOME");
    #[cfg(windows)]
    let appdata = env::var_os("APPDATA");
    #[cfg(not(windows))]
    let appdata: Option<std::ffi::OsString> = None;
    let home = env::var_os("HOME");
    settings_path_from(xdg.as_deref(), appdata.as_deref(), home.as_deref())
}

/// Resolves the settings file path in priority order: `XDG_CONFIG_HOME`, `APPDATA`
/// (supplied only on Windows, using `<APPDATA>/contra/settings.json`), then `HOME/.config`.
/// Relative and empty paths are ignored.
fn settings_path_from(
    xdg: Option<&OsStr>,
    appdata: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    let base = xdg
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| appdata.map(PathBuf::from).filter(|p| p.is_absolute()))
        .or_else(|| {
            home.map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".config"))
        })?;
    Some(base.join("contra").join("settings.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn round_trips_settings_via_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("settings.json");
        let original = Settings {
            theme: ThemeId::SolarizedDark,
            diff_color_strength: DiffColorStrength::Strong,
            text_gamma: TextGammaSettings {
                light_color: 0.65,
                dark_color: 1.25,
                light_font_coverage: 0.75,
                dark_font_coverage: 0.6,
            },
            font_family: Some("DejaVu Sans Mono".into()),
            font_size: 15.5,
            tree_font_family: Some("Noto Sans".into()),
            tree_font_size: 14.0,
            ui_font_family: Some("Inter".into()),
            ui_font_size: 13.5,
            wrap_lines: true,
            wrap_to_window: true,
            wrap_width: 80,
            show_line_numbers: false,
            tab_width: 4,
            insert_spaces_for_tabs: false,
            highlight_current_line: false,
            syntax_highlight: false,
            show_whitespace: true,
            use_default_system_editor: false,
            external_editor_command: "code -g {file}:{line}".into(),
            file_filters: vec![FileFilterRule {
                active: true,
                name: "Logs".into(),
                pattern: "*.log".into(),
            }],
            trim_blank_lines: true,
            text_filters: vec![TextFilterRule {
                active: true,
                name: "Comments".into(),
                pattern: r"//.*".into(),
            }],
            filetype_mappings: vec![FiletypeMappingRule {
                active: true,
                pattern: "*.bp BUILD".into(),
                syntax: "Python".into(),
            }],
            repo_frequently_modified_dirs: vec![
                "frameworks/base".into(),
                "packages/modules/Wifi".into(),
            ],
            recent_git_repo_dirs: vec!["/repos/contra".into(), "/android/main".into()],
            check_for_updates: false,
            tab_bar_position: TabBarPosition::Left,
            vertical_tab_bar_width: 260.0,
            wheel_scroll_speed: 7.5,
            window_size: [1600.0, 950.0],
            ui_zoom: 1.3,
            git_log_preview_height: 320.0,
            diff_pane_splits: DiffPaneSplits {
                two_way: 0.3,
                three_way: [0.2, 0.7],
            },
            file_diff: FileDiffSettings {
                algorithm: DiffAlgorithmChoice::Myers,
                move_detection: MoveDetectionMode::Fuzzy,
                ignore_whitespace: WhitespaceMode::Changes,
                show_inline: false,
                lock_scroll: false,
                find_case_sensitive: true,
            },
            dir_diff: DirDiffSettings {
                quick_stat: true,
                show_same: true,
                show_modified: false,
                show_left_only: false,
                show_right_only: true,
            },
            git_vcs: GitVcsSettings {
                show_modified: false,
                show_added: false,
                show_deleted: true,
                show_conflicted: true,
            },
        };
        original.save_to_path(&path).unwrap();
        let loaded = Settings::load_from_path(&path).unwrap();
        assert_eq!(loaded, original);
    }

    #[test]
    fn missing_and_partial_files_use_defaults() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("absent.json");
        assert_eq!(Settings::load_from_path(&missing).unwrap(), Settings::default());

        let partial = dir.path().join("partial.json");
        fs::write(
            &partial,
            r#"{"theme": "mocha_dark", "font_size": 99.0, "tree_font_family": "   ", "tree_font_size": 2.0, "ui_font_size": -1.0, "wrap_width": 0, "tab_width": 0, "window_size": [-50.0, 100.0], "ui_zoom": 9.5, "file_diff": {"ignore_whitespace": true}, "dir_diff": {"skip_git_dir": true}}"#,
        )
        .unwrap();
        let loaded = Settings::load_from_path(&partial).unwrap();
        assert_eq!(loaded.theme, ThemeId::MochaDark);
        assert_eq!(loaded.diff_color_strength, DiffColorStrength::Subtle);
        assert_eq!(loaded.text_gamma, TextGammaSettings::default());
        assert_eq!(loaded.font_size, MAX_FONT_SIZE);
        assert_eq!(loaded.tree_font_family, None);
        assert_eq!(loaded.tree_font_size, MIN_FONT_SIZE);
        assert_eq!(loaded.ui_font_family, None);
        assert_eq!(loaded.ui_font_size, DEFAULT_UI_FONT_SIZE);
        assert!(!loaded.wrap_lines);
        assert!(!loaded.wrap_to_window);
        assert_eq!(loaded.wrap_width, DEFAULT_WRAP_WIDTH);
        assert!(loaded.show_line_numbers);
        assert_eq!(loaded.tab_width, DEFAULT_TAB_WIDTH);
        assert!(loaded.insert_spaces_for_tabs);
        assert!(loaded.highlight_current_line);
        assert!(loaded.syntax_highlight);
        assert!(!loaded.show_whitespace);
        assert!(loaded.use_default_system_editor);
        assert!(!loaded.trim_blank_lines);
        assert_eq!(loaded.file_filters, default_file_filters());
        assert_eq!(loaded.text_filters, default_text_filters());
        assert!(loaded.filetype_mappings.is_empty());
        assert_eq!(
            loaded.repo_frequently_modified_dirs,
            default_repo_frequently_modified_dirs()
        );
        assert!(loaded.recent_git_repo_dirs.is_empty());
        assert!(loaded.check_for_updates);
        assert_eq!(loaded.window_size, [DEFAULT_WINDOW_SIZE[0], MIN_WINDOW_SIZE[1]]);
        assert_eq!(loaded.ui_zoom, MAX_UI_ZOOM);
        assert_eq!(loaded.file_diff.move_detection, MoveDetectionMode::Fuzzy);
        assert_eq!(loaded.file_diff.ignore_whitespace, WhitespaceMode::All);
        assert!(loaded.file_diff.show_inline);
        assert!(loaded.git_vcs.show_conflicted);
        assert_eq!(loaded.tab_bar_position, TabBarPosition::Top);
        assert_eq!(loaded.vertical_tab_bar_width, DEFAULT_VERTICAL_TAB_BAR_WIDTH);
        assert_eq!(loaded.wheel_scroll_speed, DEFAULT_WHEEL_SCROLL_SPEED);

        let clamped = dir.path().join("clamped.json");
        fs::write(
            &clamped,
            r#"{"wrap_width": 5, "ui_zoom": 0.02, "tab_bar_position": "left", "vertical_tab_bar_width": 5000.0, "wheel_scroll_speed": 99.0, "file_diff": {"ignore_whitespace": false}}"#,
        )
        .unwrap();
        let loaded = Settings::load_from_path(&clamped).unwrap();
        assert_eq!(loaded.wrap_width, MIN_WRAP_WIDTH);
        assert_eq!(loaded.ui_zoom, MIN_UI_ZOOM);
        assert_eq!(loaded.tab_bar_position, TabBarPosition::Left);
        assert_eq!(loaded.vertical_tab_bar_width, MAX_VERTICAL_TAB_BAR_WIDTH);
        assert_eq!(loaded.wheel_scroll_speed, MAX_WHEEL_SCROLL_SPEED);
        assert_eq!(loaded.file_diff.ignore_whitespace, WhitespaceMode::None);

        let low_scroll = dir.path().join("low_scroll.json");
        fs::write(&low_scroll, r#"{"wheel_scroll_speed": 0.25}"#).unwrap();
        let loaded = Settings::load_from_path(&low_scroll).unwrap();
        assert_eq!(loaded.wheel_scroll_speed, MIN_WHEEL_SCROLL_SPEED);

        let invalid_zoom = dir.path().join("invalid_zoom.json");
        fs::write(
            &invalid_zoom,
            r#"{"ui_zoom": -2.0, "wheel_scroll_speed": -1.0}"#,
        )
        .unwrap();
        let loaded = Settings::load_from_path(&invalid_zoom).unwrap();
        assert_eq!(loaded.ui_zoom, DEFAULT_UI_ZOOM);
        assert_eq!(loaded.wheel_scroll_speed, DEFAULT_WHEEL_SCROLL_SPEED);

        let empty_repo_dirs = dir.path().join("empty_repo_dirs.json");
        fs::write(&empty_repo_dirs, r#"{"repo_frequently_modified_dirs": []}"#).unwrap();
        let loaded = Settings::load_from_path(&empty_repo_dirs).unwrap();
        assert!(loaded.repo_frequently_modified_dirs.is_empty());

        let partial_gamma = dir.path().join("partial_gamma.json");
        fs::write(&partial_gamma, r#"{"text_gamma": {"light_color": 0.7}}"#).unwrap();
        let loaded = Settings::load_from_path(&partial_gamma).unwrap();
        assert!((loaded.text_gamma.light_color - 0.7).abs() < 1e-6);
        assert_eq!(loaded.text_gamma.dark_color, DEFAULT_TEXT_COLOR_GAMMA);
        assert_eq!(
            loaded.text_gamma.light_font_coverage,
            DEFAULT_FONT_COVERAGE_GAMMA
        );
        assert_eq!(
            loaded.text_gamma.dark_font_coverage,
            DEFAULT_FONT_COVERAGE_GAMMA
        );
    }

    #[test]
    fn invalid_json_returns_error() {
        let dir = tempdir().unwrap();
        let bad = dir.path().join("bad.json");
        fs::write(&bad, "{not json").unwrap();
        assert!(Settings::load_from_path(&bad).is_err());
    }

    #[test]
    fn merge_diff_preserves_unrelated_fields() {
        let mut shared = FileDiffSettings {
            ignore_whitespace: WhitespaceMode::Trailing,
            ..FileDiffSettings::default()
        };
        let tab_before = FileDiffSettings::default();
        let tab_after = FileDiffSettings {
            lock_scroll: false,
            ..tab_before
        };
        shared.merge_diff(tab_before, tab_after);
        assert_eq!(shared.ignore_whitespace, WhitespaceMode::Trailing);
        assert!(!shared.lock_scroll);
    }

    #[test]
    fn settings_path_respects_absolute_xdg_appdata_and_home() {
        let xdg_buf = PathBuf::from(if cfg!(windows) { r"C:\xdg" } else { "/xdg" });
        let appdata_buf = PathBuf::from(if cfg!(windows) {
            r"C:\Users\alice\AppData\Roaming"
        } else {
            "/appdata"
        });
        let home_buf = PathBuf::from(if cfg!(windows) {
            r"C:\Users\alice"
        } else {
            "/home/alice"
        });
        let xdg = xdg_buf.as_os_str();
        let appdata = appdata_buf.as_os_str();
        let home = home_buf.as_os_str();
        let rel = OsStr::new("relative/dir");
        assert_eq!(
            settings_path_from(Some(xdg), Some(appdata), Some(home)),
            Some(xdg_buf.join("contra").join("settings.json"))
        );
        assert_eq!(
            settings_path_from(None, Some(appdata), Some(home)),
            Some(appdata_buf.join("contra").join("settings.json"))
        );
        assert_eq!(
            settings_path_from(Some(rel), Some(appdata), Some(home)),
            Some(appdata_buf.join("contra").join("settings.json"))
        );
        assert_eq!(
            settings_path_from(Some(rel), Some(rel), Some(home)),
            Some(home_buf.join(".config").join("contra").join("settings.json"))
        );
        assert_eq!(
            settings_path_from(None, None, Some(home)),
            Some(home_buf.join(".config").join("contra").join("settings.json"))
        );
        assert_eq!(settings_path_from(None, Some(rel), Some(rel)), None);
        assert_eq!(settings_path_from(None, None, None), None);
    }

    #[test]
    fn save_merged_preserves_changes_from_other_instances() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let initial = Settings::default();
        initial.save_to_path(&path).unwrap();

        // Instance A changes theme, lock_scroll, and filetype_mappings and saves.
        let mut instance_a = initial.clone();
        instance_a.theme = ThemeId::SolarizedDark;
        instance_a.file_diff.lock_scroll = false;
        instance_a.filetype_mappings = vec![FiletypeMappingRule {
            active: true,
            pattern: "*.bp".into(),
            syntax: "Python".into(),
        }];
        instance_a.repo_frequently_modified_dirs = vec!["frameworks/base".into(), "art".into()];
        instance_a.save_merged_to_path(&path, &initial).unwrap();

        // Instance B (started from `initial`) changes wrap_lines, window_size, and ui_zoom and saves.
        let mut instance_b = initial.clone();
        instance_b.wrap_lines = true;
        instance_b.window_size = [1500.0, 900.0];
        instance_b.ui_zoom = 1.4;
        instance_b.tab_bar_position = TabBarPosition::Left;
        instance_b.vertical_tab_bar_width = 300.0;
        instance_b.save_merged_to_path(&path, &initial).unwrap();

        let on_disk = Settings::load_from_path(&path).unwrap();
        assert_eq!(on_disk.theme, ThemeId::SolarizedDark);
        assert!(!on_disk.file_diff.lock_scroll);
        assert_eq!(on_disk.filetype_mappings, instance_a.filetype_mappings);
        assert_eq!(
            on_disk.repo_frequently_modified_dirs,
            instance_a.repo_frequently_modified_dirs
        );
        assert!(on_disk.wrap_lines);
        assert_eq!(on_disk.window_size, [1500.0, 900.0]);
        assert_eq!(on_disk.ui_zoom, 1.4);
        assert_eq!(on_disk.tab_bar_position, TabBarPosition::Left);
        assert_eq!(on_disk.vertical_tab_bar_width, 300.0);
    }

    #[test]
    fn save_merged_preserves_corrupt_file_and_creates_missing_file() {
        let dir = tempdir().unwrap();
        let corrupt_path = dir.path().join("settings.json");
        fs::write(&corrupt_path, "{not valid json").unwrap();

        let err = Settings::default()
            .save_merged_to_path(&corrupt_path, &Settings::default())
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&corrupt_path).unwrap(), "{not valid json");

        let new_path = dir.path().join("nested").join("new_settings.json");
        let custom = Settings {
            wrap_lines: true,
            ..Settings::default()
        };
        custom
            .save_merged_to_path(&new_path, &Settings::default())
            .unwrap();
        let loaded = Settings::load_from_path(&new_path).unwrap();
        assert!(loaded.wrap_lines);
    }

    #[test]
    fn diff_pane_splits_sanitize_and_merge() {
        let bad = DiffPaneSplits { two_way: 1.5, three_way: [0.6, 0.4] }.sanitized();
        assert_eq!(bad, DiffPaneSplits::default());
        let nan = DiffPaneSplits { two_way: f32::NAN, three_way: [0.2, 0.7] }.sanitized();
        assert_eq!(nan.two_way, 0.5);
        assert_eq!(nan.three_way, [0.2, 0.7]);

        let mut shared = DiffPaneSplits { two_way: 0.4, three_way: [0.1, 0.2] };
        let before = DiffPaneSplits::default();
        let after = DiffPaneSplits { two_way: 0.7, ..before };
        shared.merge_diff(before, after);
        assert_eq!(shared, DiffPaneSplits { two_way: 0.7, three_way: [0.1, 0.2] });
    }

    #[test]
    fn text_gamma_settings_sanitize_and_merge_independently_by_polarity() {
        let bad = TextGammaSettings {
            light_color: 0.05,
            dark_color: 9.0,
            light_font_coverage: -1.0,
            dark_font_coverage: f32::NAN,
        }
        .sanitized();
        assert_eq!(bad.light_color, crate::theme::MIN_TEXT_COLOR_GAMMA);
        assert_eq!(bad.dark_color, crate::theme::MAX_TEXT_COLOR_GAMMA);
        assert_eq!(bad.light_font_coverage, DEFAULT_FONT_COVERAGE_GAMMA);
        assert_eq!(bad.dark_font_coverage, DEFAULT_FONT_COVERAGE_GAMMA);

        let too_high = TextGammaSettings {
            light_color: 2.0,
            dark_color: 2.0,
            light_font_coverage: 2.0,
            dark_font_coverage: 2.0,
        }
        .sanitized();
        assert_eq!(too_high.light_color, 1.5);
        assert_eq!(too_high.dark_color, 1.5);
        assert_eq!(too_high.light_font_coverage, 1.5);
        assert_eq!(too_high.dark_font_coverage, 1.5);

        let mut shared = TextGammaSettings {
            light_color: 0.7,
            dark_color: 1.3,
            light_font_coverage: 0.8,
            dark_font_coverage: 0.6,
        };
        let before = TextGammaSettings::default();
        let after = TextGammaSettings {
            light_color: 0.55,
            dark_font_coverage: 0.45,
            ..before
        };
        shared.merge_diff(before, after);
        assert_eq!(
            shared,
            TextGammaSettings {
                light_color: 0.55,
                dark_color: 1.3,
                light_font_coverage: 0.8,
                dark_font_coverage: 0.45,
            }
        );
    }

    #[test]
    #[should_panic(expected = "save_merged_to_path")]
    fn save_merged_panics_in_tests_to_protect_user_config() {
        let settings = Settings::default();
        let _ = settings.save_merged(&settings);
    }

    #[test]
    fn recent_git_repo_dirs_sanitize_record_and_cap_at_nine() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("recent.json");
        fs::write(
            &path,
            r#"{"recent_git_repo_dirs": ["", "   ", "/r/1", "/r/2", "/r/1", "/r/3", "/r/4", "/r/5", "/r/6", "/r/7", "/r/8", "/r/9", "/r/10", "/r/11"]}"#,
        )
        .unwrap();
        let mut settings = Settings::load_from_path(&path).unwrap();
        assert_eq!(
            settings.recent_git_repo_dirs,
            vec![
                "/r/1", "/r/2", "/r/3", "/r/4", "/r/5", "/r/6", "/r/7", "/r/8", "/r/9"
            ]
        );

        // Re-recording the current front entry is a no-op.
        assert!(!settings.record_recent_git_repo_dir_with_cwd(Path::new("/r/1"), None));
        // Promoting an existing entry moves it to front without changing length.
        assert!(settings.record_recent_git_repo_dir_with_cwd(Path::new("/r/5"), None));
        assert_eq!(
            settings.recent_git_repo_dirs,
            vec![
                "/r/5", "/r/1", "/r/2", "/r/3", "/r/4", "/r/6", "/r/7", "/r/8", "/r/9"
            ]
        );
        // Adding a 10th entry evicts the oldest entry and keeps length at 9.
        assert!(settings.record_recent_git_repo_dir_with_cwd(Path::new("/r/10"), None));
        assert_eq!(settings.recent_git_repo_dirs.len(), MAX_RECENT_GIT_REPO_DIRS);
        assert_eq!(settings.recent_git_repo_dirs[0], "/r/10");
        assert!(!settings.recent_git_repo_dirs.contains(&"/r/9".to_owned()));

        // Relative paths are resolved against cwd before storing.
        assert!(settings.record_recent_git_repo_dir_with_cwd(
            Path::new("sub/../proj"),
            Some(Path::new("/work"))
        ));
        assert_eq!(
            settings.recent_git_repo_dirs[0],
            Path::new("/work").join("proj").to_string_lossy()
        );
    }

    #[test]
    fn save_merged_preserves_concurrent_recent_git_repo_dirs_and_explicit_removals() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let initial = Settings {
            recent_git_repo_dirs: vec!["/r/a".into(), "/r/b".into(), "/r/c".into()],
            ..Settings::default()
        };
        initial.save_to_path(&path).unwrap();

        // Instance A opens /r/d and saves.
        let mut instance_a = initial.clone();
        assert!(instance_a.record_recent_git_repo_dir_with_cwd(Path::new("/r/d"), None));
        instance_a.save_merged_to_path(&path, &initial).unwrap();

        // Instance B (started from `initial`) opens /r/e and removes /r/b, then saves.
        let mut instance_b = initial.clone();
        assert!(instance_b.record_recent_git_repo_dir_with_cwd(Path::new("/r/e"), None));
        instance_b.recent_git_repo_dirs.retain(|d| d != "/r/b");
        instance_b.save_merged_to_path(&path, &initial).unwrap();

        let on_disk = Settings::load_from_path(&path).unwrap();
        assert_eq!(
            on_disk.recent_git_repo_dirs,
            vec!["/r/e", "/r/d", "/r/a", "/r/c"]
        );

        // Full 9-entry list: Instance C promotes /r/9 while Instance D opens /r/10
        // (evicting /r/9 due to capacity rather than explicit removal).
        let full = Settings {
            recent_git_repo_dirs: (1..=9).map(|i| format!("/r/{i}")).collect(),
            ..Settings::default()
        };
        full.save_to_path(&path).unwrap();

        let mut instance_c = full.clone();
        assert!(instance_c.record_recent_git_repo_dir_with_cwd(Path::new("/r/9"), None));
        instance_c.save_merged_to_path(&path, &full).unwrap();

        let mut instance_d = full.clone();
        assert!(instance_d.record_recent_git_repo_dir_with_cwd(Path::new("/r/10"), None));
        instance_d.save_merged_to_path(&path, &full).unwrap();

        let on_disk = Settings::load_from_path(&path).unwrap();
        assert_eq!(
            on_disk.recent_git_repo_dirs,
            vec![
                "/r/10", "/r/9", "/r/1", "/r/2", "/r/3", "/r/4", "/r/5", "/r/6", "/r/7"
            ]
        );

        // Explicitly removing the 9th entry (with no new promotion) removes it on disk.
        let mut instance_e = full.clone();
        instance_e.recent_git_repo_dirs.pop();
        full.save_to_path(&path).unwrap();
        instance_e.save_merged_to_path(&path, &full).unwrap();
        let on_disk = Settings::load_from_path(&path).unwrap();
        assert_eq!(
            on_disk.recent_git_repo_dirs,
            vec!["/r/1", "/r/2", "/r/3", "/r/4", "/r/5", "/r/6", "/r/7", "/r/8"]
        );

        // Full list: promoting an existing entry and deleting the tail must not
        // resurrect the deleted entry on save.
        full.save_to_path(&path).unwrap();
        let mut promote_and_delete = full.clone();
        assert!(promote_and_delete.record_recent_git_repo_dir_with_cwd(Path::new("/r/9"), None));
        promote_and_delete
            .recent_git_repo_dirs
            .retain(|d| d != "/r/8");
        promote_and_delete.save_merged_to_path(&path, &full).unwrap();
        let on_disk = Settings::load_from_path(&path).unwrap();
        assert_eq!(
            on_disk.recent_git_repo_dirs,
            vec!["/r/9", "/r/1", "/r/2", "/r/3", "/r/4", "/r/5", "/r/6", "/r/7"]
        );

        // Full list: deleting all entries and opening a new one must not resurrect old entries.
        full.save_to_path(&path).unwrap();
        let mut clear_and_open = full.clone();
        clear_and_open.recent_git_repo_dirs.clear();
        assert!(clear_and_open.record_recent_git_repo_dir_with_cwd(Path::new("/r/10"), None));
        clear_and_open.save_merged_to_path(&path, &full).unwrap();
        let on_disk = Settings::load_from_path(&path).unwrap();
        assert_eq!(on_disk.recent_git_repo_dirs, vec!["/r/10"]);

        // Full list: deleting entries 2..=9 and opening a new one must keep only [10, 1].
        full.save_to_path(&path).unwrap();
        let mut keep_one_and_open = full.clone();
        keep_one_and_open.recent_git_repo_dirs.truncate(1);
        assert!(keep_one_and_open.record_recent_git_repo_dir_with_cwd(Path::new("/r/10"), None));
        keep_one_and_open.save_merged_to_path(&path, &full).unwrap();
        let on_disk = Settings::load_from_path(&path).unwrap();
        assert_eq!(on_disk.recent_git_repo_dirs, vec!["/r/10", "/r/1"]);

        // Full list: Instance F promotes /r/9 while Instance G deletes interior /r/3
        // and opens two new repos (/r/10, /r/11), so `max_evicted (2) > tail_absent (1)`.
        // /r/3 stays removed while concurrent promotion of /r/9 is preserved.
        full.save_to_path(&path).unwrap();
        let mut instance_f = full.clone();
        assert!(instance_f.record_recent_git_repo_dir_with_cwd(Path::new("/r/9"), None));
        instance_f.save_merged_to_path(&path, &full).unwrap();

        let mut instance_g = full.clone();
        instance_g.recent_git_repo_dirs.retain(|d| d != "/r/3");
        assert!(instance_g.record_recent_git_repo_dir_with_cwd(Path::new("/r/10"), None));
        assert!(instance_g.record_recent_git_repo_dir_with_cwd(Path::new("/r/11"), None));
        instance_g.save_merged_to_path(&path, &full).unwrap();

        let on_disk = Settings::load_from_path(&path).unwrap();
        assert_eq!(
            on_disk.recent_git_repo_dirs,
            vec![
                "/r/11", "/r/10", "/r/9", "/r/1", "/r/2", "/r/4", "/r/5", "/r/6", "/r/7"
            ]
        );
    }
}
