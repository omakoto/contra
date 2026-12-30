use std::collections::HashMap;

use eframe::egui::{
    self, vec2, Align, Button, ComboBox, EventFilter, FontId, Id, Key, Layout, Modifiers,
    RichText, ScrollArea, Slider, Stroke, StrokeKind, TextEdit, TextStyle, Ui, Window,
};

use crate::diff_engine::WhitespaceMode;
use crate::editor_pane::editor_row_height;
use crate::filters::{
    default_file_filters, default_text_filters, validate_text_filter_pattern, FileFilterRule,
    TextFilterRule,
};
use crate::fonts::{
    tree_arrow_width, tree_font_metrics, FontCatalogState, FontSlot, SystemFont,
};
use crate::repo_top::{default_repo_frequently_modified_dirs, validate_frequently_modified_dir};
use crate::self_update::{
    build_info, compare_url, format_short_commit, short_commit, InAppUpdateState, UpdateCheckState,
    UpdateManager, UPDATE_CLI_COMMAND,
};
use crate::settings::{
    settings_path, Settings, TabBarPosition, TextGammaSettings, DEFAULT_FONT_SIZE,
    DEFAULT_TAB_WIDTH, DEFAULT_UI_FONT_SIZE, DEFAULT_WHEEL_SCROLL_SPEED, DEFAULT_WRAP_WIDTH,
    MAX_FONT_SIZE, MAX_TAB_WIDTH, MAX_WHEEL_SCROLL_SPEED, MAX_WRAP_WIDTH, MIN_FONT_SIZE,
    MIN_TAB_WIDTH, MIN_WHEEL_SCROLL_SPEED, MIN_WRAP_WIDTH,
};
use crate::syntax::{
    is_plain_text_name, selectable_syntaxes, supported_filetypes, validate_filetype_mapping_syntax,
    FiletypeEntry, FiletypeMappingRule, PLAIN_TEXT_SYNTAX_NAME,
};
use crate::theme::{
    ChunkVisual, DiffColorStrength, Palette, ThemeId, DEFAULT_FONT_COVERAGE_GAMMA,
    DEFAULT_TEXT_COLOR_GAMMA, MAX_FONT_COVERAGE_GAMMA, MAX_TEXT_COLOR_GAMMA,
    MIN_FONT_COVERAGE_GAMMA, MIN_TEXT_COLOR_GAMMA,
};

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) enum SettingsTab {
    #[default]
    Ui,
    Editor,
    FileFilters,
    TextFilters,
    SupportedFiletypes,
    RepoFrequentlyModifiedDirs,
    Shortcuts,
    About,
}

impl SettingsTab {
    const ALL: &'static [Self] = &[
        Self::Ui,
        Self::Editor,
        Self::FileFilters,
        Self::TextFilters,
        Self::SupportedFiletypes,
        Self::RepoFrequentlyModifiedDirs,
        Self::Shortcuts,
        Self::About,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Ui => "UI",
            Self::Editor => "Editor",
            Self::FileFilters => "File Filters",
            Self::TextFilters => "Text Filters",
            Self::SupportedFiletypes => "Supported filetypes",
            Self::RepoFrequentlyModifiedDirs => "Repo",
            Self::Shortcuts => "Shortcuts",
            Self::About => "About",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|&t| t == self).unwrap_or(0)
    }

    fn step(self, delta: isize) -> Self {
        let len = Self::ALL.len() as isize;
        let next = (self.index() as isize + delta.rem_euclid(len)).rem_euclid(len) as usize;
        Self::ALL[next]
    }
}

#[cfg(test)]
pub(crate) const SETTINGS_ACTIVE_TAB_ID: &str = "contra_settings_active_tab";
#[cfg(not(test))]
const SETTINGS_ACTIVE_TAB_ID: &str = "contra_settings_active_tab";
const SETTINGS_CLOSE_BTN_ID: &str = "contra_settings_close_btn";
const SETTINGS_COMBO_STATE_ID: &str = "contra_settings_combo_kb_state";

const COMBO_POPUP_LOCK_FILTER: EventFilter = EventFilter {
    tab: true,
    vertical_arrows: true,
    horizontal_arrows: true,
    escape: true,
};

const ALL_ARROWS_LOCK_FILTER: EventFilter = EventFilter {
    tab: false,
    vertical_arrows: true,
    horizontal_arrows: true,
    escape: false,
};

const ABOUT_CREDITS: &[(&str, &str)] = &[
    ("eframe / egui", "Immediate-mode Rust desktop GUI"),
    ("ropey", "UTF-8 text rope buffer"),
    ("imara-diff", "Histogram and Myers line diff engine"),
    ("syntect / two-face", "Sublime Text grammar syntax highlighting & extended syntax bundle"),
    ("sublime-text-android-syntax", "Android Blueprint (Android.bp) syntax grammar (Apache-2.0)"),
    ("rayon", "Parallel directory comparison"),
    ("clap / rfd / serde", "CLI parsing, native file dialogs, and settings"),
];

struct ShortcutEntry {
    keys: &'static str,
    action: &'static str,
}

struct ShortcutSection {
    title: &'static str,
    entries: &'static [ShortcutEntry],
}

const SHORTCUT_SECTIONS: &[ShortcutSection] = &[
    ShortcutSection {
        title: "Window & Tabs",
        entries: &[
            ShortcutEntry { keys: "Ctrl+N", action: "Open new comparison tab" },
            ShortcutEntry { keys: "Ctrl+W", action: "Close active tab" },
            ShortcutEntry { keys: "Shift+Ctrl+T", action: "Restore last closed tab" },
            ShortcutEntry {
                keys: "Alt+Enter",
                action: "Detach active tab to new window / move detached tab back",
            },
            ShortcutEntry { keys: "Ctrl+Q", action: "Quit application" },
            ShortcutEntry { keys: "F11", action: "Toggle fullscreen" },
            ShortcutEntry { keys: "Alt+X", action: "Toggle maximize" },
            #[cfg(target_os = "macos")]
            ShortcutEntry { keys: "Cmd+,", action: "Open or close Settings dialog" },
            #[cfg(not(target_os = "macos"))]
            ShortcutEntry { keys: "Alt+S", action: "Open or close Settings dialog" },
            ShortcutEntry {
                keys: "Ctrl+Tab",
                action: "Switch to next tab or Settings tab (wraps around)",
            },
            ShortcutEntry {
                keys: "Shift+Ctrl+Tab",
                action: "Switch to previous tab or Settings tab (wraps around)",
            },
            ShortcutEntry {
                keys: "Ctrl+Alt+PageUp / Ctrl+PageUp",
                action: "Switch to previous tab",
            },
            ShortcutEntry {
                keys: "Ctrl+Alt+PageDown / Ctrl+PageDown",
                action: "Switch to next tab",
            },
            ShortcutEntry {
                keys: "Shift+Ctrl+Alt+PageUp / Shift+Ctrl+PageUp",
                action: "Move active tab left (up when tabs are vertical)",
            },
            ShortcutEntry {
                keys: "Shift+Ctrl+Alt+PageDown / Shift+Ctrl+PageDown",
                action: "Move active tab right (down when tabs are vertical)",
            },
            ShortcutEntry {
                keys: "Drag tab",
                action: "Reorder tabs (Escape cancels)",
            },
            ShortcutEntry {
                keys: "Right-click tab",
                action: "Open tab menu (detach, close, restore closed tab, vertical / horizontal tabs)",
            },
            ShortcutEntry {
                keys: "Alt+1..Alt+9, Alt+0",
                action: "Jump directly to tabs 1-10",
            },
            ShortcutEntry {
                keys: "Enter (Launcher)",
                action: "Start comparison from launcher form",
            },
            ShortcutEntry {
                keys: "Ctrl+1..Ctrl+9 (Launcher)",
                action: "Open recent Git / Repo directory 1-9",
            },
            ShortcutEntry {
                keys: "Ctrl+? (Shift+Ctrl+/)",
                action: "Open keyboard shortcuts reference",
            },
            ShortcutEntry {
                keys: "F10",
                action: "Open context menu for focused pane or selected row",
            },
            ShortcutEntry {
                keys: "Tab / Shift+Tab (Settings)",
                action: "Move keyboard focus forward / backward inside Settings",
            },
            ShortcutEntry {
                keys: "Escape",
                action: "Dismiss modal dialog or Settings window",
            },
        ],
    },
    ShortcutSection {
        title: "Zoom",
        entries: &[
            ShortcutEntry { keys: "Ctrl++ / Ctrl+=", action: "Zoom UI in" },
            ShortcutEntry { keys: "Ctrl+-", action: "Zoom UI out" },
            ShortcutEntry { keys: "Ctrl+0", action: "Reset UI zoom to default" },
        ],
    },
    ShortcutSection {
        title: "Diff View & Navigation",
        entries: &[
            ShortcutEntry { keys: "Ctrl+R / F5", action: "Reload files from disk" },
            ShortcutEntry {
                keys: "Alt+E",
                action: "Open focused pane in external editor",
            },
            ShortcutEntry {
                keys: "Alt+M",
                action: "Toggle rendered Markdown preview",
            },
            ShortcutEntry {
                keys: "Up / Down / PgUp / PgDn / Space / Shift+Space / Home / End",
                action: "Scroll Markdown view",
            },
            ShortcutEntry {
                keys: "F9",
                action: "Toggle outer diffmap overview strips",
            },
            ShortcutEntry { keys: "Alt+\\", action: "Swap left and right panes" },
            ShortcutEntry { keys: "Alt+Up / Ctrl+E", action: "Jump to previous change" },
            ShortcutEntry { keys: "Alt+Down / Ctrl+D", action: "Jump to next change" },
            ShortcutEntry {
                keys: "Ctrl+I / Ctrl+J",
                action: "Jump to previous conflict (3-way)",
            },
            ShortcutEntry { keys: "Ctrl+K", action: "Jump to next conflict (3-way)" },
            ShortcutEntry { keys: "Ctrl+G", action: "Jump to line number in focused pane" },
            ShortcutEntry { keys: "Alt+PageUp", action: "Focus previous pane" },
            ShortcutEntry { keys: "Alt+PageDown", action: "Focus next pane" },
            ShortcutEntry {
                keys: "Escape",
                action: "Close Go to Line / find bar, cancel reload, or clear search highlight",
            },
        ],
    },
    ShortcutSection {
        title: "Find & Replace",
        entries: &[
            ShortcutEntry { keys: "Ctrl+F", action: "Open Find bar" },
            ShortcutEntry { keys: "Ctrl+H", action: "Open Find & Replace bar" },
            ShortcutEntry { keys: "F3", action: "Find next match" },
            ShortcutEntry {
                keys: "Shift+F3",
                action: "Find previous match",
            },
            ShortcutEntry {
                keys: "Enter / Shift+Enter (Find)",
                action: "Jump to next / previous match",
            },
            ShortcutEntry {
                keys: "Enter (Replace)",
                action: "Replace current match and advance",
            },
        ],
    },
    ShortcutSection {
        title: "Editing & File Actions",
        entries: &[
            ShortcutEntry { keys: "Ctrl+S", action: "Save focused pane" },
            ShortcutEntry { keys: "Shift+Ctrl+S", action: "Save focused pane as..." },
            ShortcutEntry { keys: "Shift+Ctrl+L", action: "Save all dirty panes" },
            ShortcutEntry { keys: "Ctrl+Z", action: "Undo last edit" },
            ShortcutEntry { keys: "Shift+Ctrl+Z / Ctrl+Y", action: "Redo last edit" },
            ShortcutEntry { keys: "Ctrl+A", action: "Select all text in focused pane" },
            ShortcutEntry { keys: "Alt+W", action: "Select current word" },
            ShortcutEntry {
                keys: "Tab / Shift+Tab",
                action: "Indent selected lines / unindent line(s)",
            },
            ShortcutEntry {
                keys: "Ctrl+C / Ctrl+X / Ctrl+V",
                action: "Copy / Cut / Paste",
            },
            ShortcutEntry {
                keys: "Arrow keys (+ Shift)",
                action: "Move cursor (extend selection)",
            },
            ShortcutEntry {
                keys: "Ctrl+Left / Ctrl+Right (+ Shift)",
                action: "Move / select by word",
            },
            ShortcutEntry {
                keys: "Home / End (+ Shift)",
                action: "Move / select to line start or end",
            },
            ShortcutEntry {
                keys: "Ctrl+Home / Ctrl+End (+ Shift)",
                action: "Move / select to file start or end",
            },
            ShortcutEntry {
                keys: "PageUp / PageDown (+ Shift)",
                action: "Move / select by page",
            },
            ShortcutEntry {
                keys: "Ctrl+Backspace / Ctrl+Delete",
                action: "Delete word backward / forward",
            },
        ],
    },
    ShortcutSection {
        title: "Chunk Actions (File Diff)",
        entries: &[
            ShortcutEntry {
                keys: "Alt+Left / Alt+Right",
                action: "Push chunk at cursor left / right",
            },
            ShortcutEntry {
                keys: "Shift+Alt+Left / Shift+Alt+Right",
                action: "Pull chunk from left / right pane into focused pane",
            },
            ShortcutEntry {
                keys: "Alt+[ / Alt+]",
                action: "Copy chunk above target in left / right pane",
            },
            ShortcutEntry {
                keys: "Alt+; / Alt+'",
                action: "Copy chunk below target in left / right pane",
            },
            ShortcutEntry {
                keys: "Alt+Delete",
                action: "Delete chunk at cursor in focused pane",
            },
        ],
    },
    ShortcutSection {
        title: "Directory & Git Views",
        entries: &[
            ShortcutEntry {
                keys: "Up / Down / PageUp / PageDown / Home / End",
                action: "Navigate rows",
            },
            ShortcutEntry {
                keys: "Shift+Click / Ctrl+Click / Shift+Arrows",
                action: "Multi-select files (directories excluded)",
            },
            ShortcutEntry {
                keys: "Ctrl+Up/Down + Ctrl+Space",
                action: "Move focus without clearing selection and toggle file",
            },
            ShortcutEntry {
                keys: "Ctrl+A",
                action: "Select all visible files (directories excluded)",
            },
            ShortcutEntry {
                keys: "Left / Right (Directory)",
                action: "Collapse / expand focused directory",
            },
            ShortcutEntry {
                keys: "Enter",
                action: "Toggle directory, open file diff, or open multiple selected files in background",
            },
            ShortcutEntry {
                keys: "Shift+Enter",
                action: "Open selected file diff(s) in background tab(s)",
            },
            ShortcutEntry {
                keys: "Alt+Up / Ctrl+E",
                action: "Jump to previous changed entry",
            },
            ShortcutEntry {
                keys: "Alt+Down / Ctrl+D",
                action: "Jump to next changed entry",
            },
            ShortcutEntry {
                keys: "Ctrl+F",
                action: "Focus filter text box",
            },
            ShortcutEntry {
                keys: "Ctrl+R / F5",
                action: "Rescan directories / refresh Git status",
            },
            ShortcutEntry {
                keys: "Shift+Ctrl+O",
                action: "Open selected entry in external editor",
            },
            ShortcutEntry {
                keys: "Alt+Left / Alt+Right (Directory / Git)",
                action: "Copy entry right->left / left->right (or revert in Git tree)",
            },
            ShortcutEntry {
                keys: "Delete / Alt+Delete (Directory / Git)",
                action: "Delete selected entry from disk (with confirmation)",
            },
            ShortcutEntry {
                keys: "Alt+\\ (Directory)",
                action: "Swap left and right directory roots",
            },
            ShortcutEntry {
                keys: "Escape",
                action: "Cancel running scan or clear status message",
            },
        ],
    },
    ShortcutSection {
        title: "Git Commit Log",
        entries: &[
            ShortcutEntry {
                keys: "Up / Down / PageUp / PageDown / Home / End",
                action: "Navigate commits and special entries",
            },
            ShortcutEntry {
                keys: "Enter",
                action: "Open commit / range diff or switch repo",
            },
            ShortcutEntry {
                keys: "Space",
                action: "Toggle base commit for inclusive range diff",
            },
            ShortcutEntry {
                keys: "Ctrl+I",
                action: "Inject selected dirty files into commit",
            },
            ShortcutEntry {
                keys: "Space (Inject)",
                action: "Toggle selected file in Inject dialog",
            },
            ShortcutEntry {
                keys: "Ctrl+M",
                action: "Amend selected commit message",
            },
            ShortcutEntry {
                keys: "Ctrl+Enter (Amend)",
                action: "Apply amended commit message",
            },
            ShortcutEntry {
                keys: "Alt+E (Amend)",
                action: "Open commit message in external editor",
            },
            ShortcutEntry {
                keys: "Ctrl+B",
                action: "Toggle unpushed commits grouped by local branch",
            },
            ShortcutEntry {
                keys: "Ctrl+G",
                action: "Toggle commit graph view (all local branches)",
            },
            ShortcutEntry {
                keys: "Ctrl+R / F5",
                action: "Refresh commit log",
            },
            ShortcutEntry {
                keys: "Escape",
                action: "Clear base commit or dismiss modal",
            },
        ],
    },
    ShortcutSection {
        title: "Android Repo Workspace",
        entries: &[
            ShortcutEntry {
                keys: "Up / Down / PageUp / PageDown / Home / End",
                action: "Navigate Git projects",
            },
            ShortcutEntry {
                keys: "Enter",
                action: "Open Git commit log for selected project in a new tab",
            },
            ShortcutEntry {
                keys: "Shift+Enter",
                action: "Open Git commit log for selected project in a background tab",
            },
            ShortcutEntry {
                keys: "Ctrl+F",
                action: "Focus project filter box",
            },
            ShortcutEntry {
                keys: "Ctrl+R / F5",
                action: "Rescan Android repo projects",
            },
            ShortcutEntry {
                keys: "F10",
                action: "Open context menu for selected project",
            },
            ShortcutEntry {
                keys: "Escape",
                action: "Cancel running scan, clear status message, or clear filter",
            },
        ],
    },
];

struct FontSlotSpec {
    default_label: &'static str,
    hint_text: &'static str,
    default_size: f32,
}

fn slot_spec(slot: FontSlot) -> FontSlotSpec {
    match slot {
        FontSlot::Editor => FontSlotSpec {
            default_label: "Built-in (Hack)",
            hint_text: "Filter monospace fonts...",
            default_size: DEFAULT_FONT_SIZE,
        },
        FontSlot::Tree => FontSlotSpec {
            default_label: "Built-in (Ubuntu-Light)",
            hint_text: "Filter system fonts...",
            default_size: DEFAULT_FONT_SIZE,
        },
        FontSlot::Ui => FontSlotSpec {
            default_label: "Built-in (Ubuntu-Light)",
            hint_text: "Filter system fonts...",
            default_size: DEFAULT_UI_FONT_SIZE,
        },
    }
}

struct FontListState<'a> {
    fonts: Option<&'a [SystemFont]>,
    catalog_generation: u64,
    scanning: bool,
    scan_error: Option<&'a str>,
    font_error: Option<&'a str>,
}

/// Caches lowercased font family names and matching indices for a single slot so
/// steady-state frames avoid re-lowercasing or refiltering the catalog.
#[derive(Default)]
struct FontFilterCache {
    initialized: bool,
    catalog_generation: u64,
    lowercase_families: Vec<String>,
    scanning: bool,
    query: String,
    query_lower: String,
    visible_indices: Vec<Option<usize>>,
}

impl FontFilterCache {
    fn refresh(
        &mut self,
        fonts: Option<&[SystemFont]>,
        catalog_generation: u64,
        scanning: bool,
        raw_query: &str,
        default_label: &str,
    ) {
        let fonts_len = fonts.map_or(0, <[SystemFont]>::len);
        let catalog_changed = !self.initialized
            || self.catalog_generation != catalog_generation
            || self.lowercase_families.len() != fonts_len;
        if catalog_changed {
            self.catalog_generation = catalog_generation;
            self.lowercase_families = fonts
                .map(|list| list.iter().map(|f| f.family.to_lowercase()).collect())
                .unwrap_or_default();
        }
        let trimmed = raw_query.trim();
        let query_changed = !self.initialized || self.query != trimmed;
        if query_changed {
            self.query.clear();
            self.query.push_str(trimmed);
            self.query_lower = trimmed.to_lowercase();
        }
        if catalog_changed || query_changed || self.scanning != scanning {
            self.scanning = scanning;
            self.visible_indices.clear();
            if self.query_lower.is_empty()
                || default_label.to_lowercase().contains(&self.query_lower)
            {
                self.visible_indices.push(None);
            }
            if !scanning {
                for (idx, lower) in self.lowercase_families.iter().enumerate() {
                    if self.query_lower.is_empty() || lower.contains(&self.query_lower) {
                        self.visible_indices.push(Some(idx));
                    }
                }
            }
            self.initialized = true;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct FontListScrollState {
    offset_y: f32,
    viewport_h: f32,
}

#[derive(Clone, Copy, Default)]
pub struct SettingsDialogStatus {
    pub defer_persist: bool,
    pub defer_file_filters: bool,
    pub defer_text_filters: bool,
    pub defer_filetype_mappings: bool,
}

#[derive(Clone, Copy, Default)]
struct SectionInteraction {
    escape_blocked: bool,
    editing_settings: bool,
    owns_vertical_arrows: bool,
}

impl SectionInteraction {
    fn merge(self, other: Self) -> Self {
        Self {
            escape_blocked: self.escape_blocked || other.escape_blocked,
            editing_settings: self.editing_settings || other.editing_settings,
            owns_vertical_arrows: self.owns_vertical_arrows || other.owns_vertical_arrows,
        }
    }
}

#[derive(Default)]
struct FocusTracker {
    focus_order: Vec<Id>,
    just_focused: Option<Id>,
    leaving_focus_ids: Vec<Id>,
}

impl FocusTracker {
    fn new(just_focused: Option<Id>, leaving_focus_ids: Vec<Id>) -> Self {
        Self {
            focus_order: Vec::new(),
            just_focused,
            leaving_focus_ids,
        }
    }

    fn take_leaving_focus(&mut self, id: Id) -> bool {
        if let Some(pos) = self.leaving_focus_ids.iter().position(|&x| x == id) {
            self.leaving_focus_ids.swap_remove(pos);
            true
        } else {
            false
        }
    }

    fn is_newly_focused(&self, resp: &egui::Response) -> bool {
        resp.gained_focus() || (resp.has_focus() && self.just_focused == Some(resp.id))
    }

    fn track(&mut self, resp: &egui::Response) {
        if resp.enabled() {
            self.focus_order.push(resp.id);
        }
        if self.is_newly_focused(resp) {
            resp.scroll_to_me(None);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingFocus {
    ActiveTab,
    CloseButton,
    AboutCancelButton,
}

#[derive(Clone, Copy, Default)]
struct BodyScrollMetrics {
    offset_y: f32,
    viewport_h: f32,
    content_h: f32,
}

pub struct SettingsDialog {
    pub open: bool,
    active_tab: SettingsTab,
    font_tab: FontSlot,
    font_errors: [Option<String>; 3],
    font_queries: [String; 3],
    font_cursors: [usize; 3],
    font_filter_caches: [FontFilterCache; 3],
    font_list_scroll: [FontListScrollState; 3],
    theme_swatch_cursor: usize,
    filetype_query: String,
    shortcut_query: String,
    selected_file_filter: Option<usize>,
    selected_text_filter: Option<usize>,
    selected_filetype_mapping: Option<usize>,
    selected_repo_frequently_modified_dir: Option<usize>,
    scroll_file_filter_selection: bool,
    scroll_text_filter_selection: bool,
    scroll_filetype_mapping_selection: bool,
    scroll_repo_frequently_modified_dir_selection: bool,
    focus_repo_frequently_modified_dir_selection: bool,
    text_regex_validation_cache: HashMap<String, Option<String>>,
    editor_env_hint: String,
    config_path_label: String,
    focus_order: Vec<Id>,
    close_btn_id: Option<Id>,
    pending_focus: Option<PendingFocus>,
    just_focused_id: Option<Id>,
    leaving_focus_ids: Vec<Id>,
    pending_tab_delta: isize,
    stashed_nav_events: Vec<egui::Event>,
    non_settings_widget_focused_before_pass: bool,
    body_scroll_metrics: [BodyScrollMetrics; SettingsTab::ALL.len()],
    pending_body_scroll: Option<f32>,
}

impl Default for SettingsDialog {
    fn default() -> Self {
        let config_path_label = settings_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| {
                #[cfg(windows)]
                {
                    "(unavailable: no absolute XDG_CONFIG_HOME, APPDATA, or HOME)".into()
                }
                #[cfg(not(windows))]
                {
                    "(unavailable: no absolute XDG_CONFIG_HOME or HOME)".into()
                }
            });
        let editor_env_hint = std::env::var("VISUAL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| format!("$VISUAL ({})", v.trim()))
            .or_else(|| {
                std::env::var("EDITOR")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .map(|v| format!("$EDITOR ({})", v.trim()))
            })
            .unwrap_or_else(|| "$VISUAL / $EDITOR (e.g. code -g {file}:{line})".into());
        Self {
            open: false,
            active_tab: SettingsTab::Ui,
            font_tab: FontSlot::Editor,
            font_errors: [None, None, None],
            font_queries: [String::new(), String::new(), String::new()],
            font_cursors: [0, 0, 0],
            font_filter_caches: Default::default(),
            font_list_scroll: Default::default(),
            theme_swatch_cursor: 0,
            filetype_query: String::new(),
            shortcut_query: String::new(),
            selected_file_filter: Some(0),
            selected_text_filter: Some(0),
            selected_filetype_mapping: None,
            selected_repo_frequently_modified_dir: Some(0),
            scroll_file_filter_selection: false,
            scroll_text_filter_selection: false,
            scroll_filetype_mapping_selection: false,
            scroll_repo_frequently_modified_dir_selection: false,
            focus_repo_frequently_modified_dir_selection: false,
            text_regex_validation_cache: HashMap::new(),
            editor_env_hint,
            config_path_label,
            focus_order: Vec::new(),
            close_btn_id: None,
            pending_focus: None,
            just_focused_id: None,
            leaving_focus_ids: Vec::new(),
            pending_tab_delta: 0,
            stashed_nav_events: Vec::new(),
            non_settings_widget_focused_before_pass: false,
            body_scroll_metrics: [BodyScrollMetrics::default(); SettingsTab::ALL.len()],
            pending_body_scroll: None,
        }
    }
}

impl SettingsDialog {
    fn reset_transient_focus_state(&mut self) {
        self.focus_order.clear();
        self.pending_focus = None;
        self.just_focused_id = None;
        self.leaving_focus_ids.clear();
        self.pending_tab_delta = 0;
        self.stashed_nav_events.clear();
        self.non_settings_widget_focused_before_pass = false;
        self.pending_body_scroll = None;
        self.focus_repo_frequently_modified_dir_selection = false;
    }

    fn record_leaving_focus(&mut self, id: Option<Id>) {
        if let Some(id) = id {
            if !self.leaving_focus_ids.contains(&id) {
                self.leaving_focus_ids.push(id);
            }
        }
    }

    pub fn open(&mut self) {
        self.open = true;
        self.reset_transient_focus_state();
    }

    pub fn open_shortcuts(&mut self) {
        self.open = true;
        self.active_tab = SettingsTab::Shortcuts;
        self.reset_transient_focus_state();
    }

    pub fn open_about(&mut self) {
        self.open = true;
        self.active_tab = SettingsTab::About;
        self.reset_transient_focus_state();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.reset_transient_focus_state();
    }

    fn advance_tab_focus(&mut self, ctx: &egui::Context, focused: Option<Id>, tab_delta: isize) {
        if tab_delta == 0 {
            return;
        }
        // Close any foreign (background) popup when tabbing within Settings.
        if egui::Popup::is_any_open(ctx) {
            egui::Popup::close_all(ctx);
        }

        let first_id = Id::new(SETTINGS_ACTIVE_TAB_ID);
        if self.focus_order.is_empty() {
            if tab_delta > 0 {
                cleanup_widget_focus_target(ctx, first_id);
                self.record_leaving_focus(focused);
                self.pending_focus = Some(PendingFocus::ActiveTab);
                self.just_focused_id = Some(first_id);
                ctx.memory_mut(|m| m.request_focus(first_id));
            } else {
                self.pending_focus = Some(PendingFocus::CloseButton);
                if let Some(id) = self.close_btn_id {
                    cleanup_widget_focus_target(ctx, id);
                    self.record_leaving_focus(focused);
                    self.just_focused_id = Some(id);
                    ctx.memory_mut(|m| m.request_focus(id));
                } else if let Some(id) = focused {
                    cleanup_widget_focus_target(ctx, first_id);
                    self.record_leaving_focus(Some(id));
                    ctx.memory_mut(|m| m.surrender_focus(id));
                }
            }
            return;
        }

        let len = self.focus_order.len() as isize;
        let target_idx = match focused.and_then(|id| self.focus_order.iter().position(|&x| x == id))
        {
            Some(cur) => (cur as isize + tab_delta.rem_euclid(len)).rem_euclid(len) as usize,
            None if tab_delta > 0 => ((tab_delta - 1).rem_euclid(len)) as usize,
            None => (len - 1 + (tab_delta + 1).rem_euclid(len)).rem_euclid(len) as usize,
        };
        let target_id = self.focus_order[target_idx];
        cleanup_widget_focus_target(ctx, target_id);
        self.record_leaving_focus(focused);
        self.just_focused_id = Some(target_id);
        ctx.memory_mut(|m| m.request_focus(target_id));
    }

    /// Cycles the active Settings tab by `delta` (wrapping around), closing any
    /// open dropdown popup and moving keyboard focus onto the active tab header.
    pub fn step_tab(&mut self, ctx: &egui::Context, delta: isize) {
        if !self.open || delta == 0 {
            return;
        }
        let next = self.active_tab.step(delta);
        if next != self.active_tab {
            self.active_tab = next;
            self.focus_order.clear();
            self.pending_body_scroll = None;
            self.focus_repo_frequently_modified_dir_selection = false;
            self.scroll_repo_frequently_modified_dir_selection = false;
        }
        clear_combo_kb_state(ctx);
        let active_tab_id = Id::new(SETTINGS_ACTIVE_TAB_ID);
        let prev_focused = ctx.memory(|m| m.focused());
        cleanup_widget_focus_target(ctx, active_tab_id);
        self.record_leaving_focus(prev_focused);
        egui::Popup::close_all(ctx);
        ctx.memory_mut(|m| m.request_focus(active_tab_id));
        self.just_focused_id = Some(active_tab_id);
        self.pending_focus = Some(PendingFocus::ActiveTab);
        ctx.request_repaint();
    }

    /// Handles `Ctrl+Tab`/`Shift+Ctrl+Tab` and `Tab`/`Shift+Tab` synchronously
    /// before `egui`'s `Focus::begin_pass` runs, keeping focus strictly inside
    /// the Settings dialog's enabled control ring and avoiding egui's one-frame
    /// focus lag.
    pub fn preprocess_raw_input(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if !self.open {
            return;
        }
        let has_ime_preedit = raw_input.events.iter().any(|e| {
            matches!(
                e,
                egui::Event::Ime(egui::ImeEvent::Preedit(s)) if !s.is_empty()
            )
        });
        if has_ime_preedit {
            return;
        }

        // Also drain Ctrl+Tab / Shift+Ctrl+Tab when driven standalone without ContraApp.
        let ctrl_tab_delta = crate::drain_ctrl_tab_delta(&mut raw_input.events);
        if ctrl_tab_delta != 0 {
            self.step_tab(ctx, ctrl_tab_delta);
        }

        self.stashed_nav_events.clear();
        let focused = ctx.memory(|m| m.focused());
        self.non_settings_widget_focused_before_pass =
            focused.is_some_and(|id| !self.focus_order.contains(&id));

        let settings_combo_open = egui::Popup::is_any_open(ctx)
            && ctx.data(|d| {
                d.get_temp::<KeyboardComboState>(Id::new(SETTINGS_COMBO_STATE_ID))
                    .is_some_and(|kb| kb.owner_combo_id.is_some())
            });
        if settings_combo_open {
            // Stash Tab/arrow keys before `Focus::begin_pass` so a newly opened
            // ComboBox popup whose `EventFilter` is not yet armed cannot lose
            // focus to spatial navigation; `SettingsDialog::show` re-injects them.
            let stashed = &mut self.stashed_nav_events;
            raw_input.events.retain(|event| {
                let intercept = matches!(
                    event,
                    egui::Event::Key {
                        key: Key::Tab
                            | Key::ArrowUp
                            | Key::ArrowDown
                            | Key::ArrowLeft
                            | Key::ArrowRight,
                        pressed: true,
                        ..
                    }
                );
                if intercept {
                    stashed.push(event.clone());
                    false
                } else {
                    true
                }
            });
            return;
        }

        // If a Settings widget gained focus mid-frame on the previous pass, its
        // `EventFilter` is not armed yet during `Focus::begin_pass`. Stash
        // cardinal arrows now and re-inject them in `show()` so `Focus::begin_pass`
        // cannot trigger spatial focus jumps out of the widget.
        if let Some(id) = focused {
            if self.focus_order.contains(&id) && !ctx.memory(|m| m.had_focus_last_frame(id)) {
                let stashed = &mut self.stashed_nav_events;
                raw_input.events.retain(|event| {
                    let intercept = matches!(
                        event,
                        egui::Event::Key {
                            key: Key::ArrowUp
                                | Key::ArrowDown
                                | Key::ArrowLeft
                                | Key::ArrowRight,
                            pressed: true,
                            ..
                        }
                    );
                    if intercept {
                        stashed.push(event.clone());
                        false
                    } else {
                        true
                    }
                });
            }
        }

        let has_preceding_text = raw_input.events.iter().any(|e| {
            matches!(
                e,
                egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Ime(_)
            )
        });

        let mut tab_delta = 0isize;
        raw_input.events.retain(|event| {
            if let egui::Event::Key {
                key: Key::Tab,
                pressed: true,
                modifiers,
                ..
            } = *event
            {
                if modifiers.matches_exact(Modifiers::NONE) {
                    tab_delta = tab_delta.saturating_add(1);
                    return false;
                } else if modifiers.matches_exact(Modifiers::SHIFT) {
                    tab_delta = tab_delta.saturating_sub(1);
                    return false;
                }
                // Drop modified Tab variants (e.g. Alt+Tab / Ctrl+Alt+Tab) so
                // egui's Focus::begin_pass cannot cycle focus out of Settings.
                return false;
            }
            true
        });

        if tab_delta == 0 {
            return;
        }
        // When text input precedes Tab in the same `RawInput` batch, keep `Key::Tab`
        // stripped so `Focus::begin_pass` neither blurs the `TextEdit` nor escapes
        // Settings, and apply the focus hop at the end of `show()`.
        if has_preceding_text {
            self.pending_tab_delta = self.pending_tab_delta.saturating_add(tab_delta);
            return;
        }
        self.advance_tab_focus(ctx, focused, tab_delta);
    }

    #[cfg(test)]
    pub(crate) fn is_shortcuts_tab_active(&self) -> bool {
        self.active_tab == SettingsTab::Shortcuts
    }

    #[cfg(test)]
    pub(crate) fn active_tab(&self) -> SettingsTab {
        self.active_tab
    }

    pub fn font_error(&self, slot: FontSlot) -> Option<&str> {
        self.font_errors[slot.index()].as_deref()
    }

    pub fn set_font_error(&mut self, slot: FontSlot, err: Option<String>) {
        self.font_errors[slot.index()] = err;
    }

    /// Renders the Settings dialog and reports which expensive operations
    /// (disk persistence or filter re-application) should wait until active
    /// slider drags or text edits finish.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        settings: &mut Settings,
        palette: &Palette,
        font_catalog: &FontCatalogState,
        update_manager: &mut UpdateManager,
    ) -> SettingsDialogStatus {
        if !self.open {
            return SettingsDialogStatus::default();
        }
        if !self.stashed_nav_events.is_empty() {
            let stashed = std::mem::take(&mut self.stashed_nav_events);
            ctx.input_mut(|i| i.events.extend(stashed));
        }
        // Handle Ctrl+Tab / Shift+Ctrl+Tab directly when SettingsDialog::show is
        // driven standalone without ContraApp::raw_input_hook.
        let standalone_ctrl_tab = ctx.input_mut(|i| crate::drain_ctrl_tab_delta(&mut i.events));
        if standalone_ctrl_tab != 0 {
            self.step_tab(ctx, standalone_ctrl_tab);
        }

        let popup_was_open = egui::Popup::is_any_open(ctx);
        let body_pt = ctx
            .style()
            .text_styles
            .get(&TextStyle::Body)
            .map_or(DEFAULT_UI_FONT_SIZE, |f| f.size);
        let chrome_h = body_pt * 6.0 + 96.0;
        let max_body_h = (ctx.content_rect().height() - chrome_h).max(160.0);
        let max_win_w = (ctx.content_rect().width() - 40.0).max(360.0);
        let mut keep_open = true;
        let mut interaction = SectionInteraction::default();
        let mut focus_tracker = FocusTracker::new(
            self.just_focused_id.take(),
            std::mem::take(&mut self.leaving_focus_ids),
        );
        let mut pending_focus = self.pending_focus.take();
        let mut next_pending_focus: Option<PendingFocus> = None;
        let pending_body_scroll = self.pending_body_scroll.take();

        Window::new("Settings")
            .id(Id::new("contra_settings_window"))
            .collapsible(false)
            .resizable(false)
            .default_width(580.0)
            .max_width(max_win_w)
            .open(&mut keep_open)
            .show(ctx, |ui| {
                ui.set_min_width(540.0f32.min(max_win_w - 20.0));
                if show_settings_tab_strip(
                    ui,
                    &mut self.active_tab,
                    pending_focus == Some(PendingFocus::ActiveTab),
                    palette,
                    &mut focus_tracker,
                ) {
                    self.focus_repo_frequently_modified_dir_selection = false;
                    self.scroll_repo_frequently_modified_dir_selection = false;
                    clear_combo_kb_state(ctx);
                    egui::Popup::close_all(ctx);
                }
                ui.separator();
                ui.add_space(4.0);

                let tab_idx = self.active_tab.index();
                let mut scroll_area = ScrollArea::vertical()
                    .id_salt(("settings_dialog_body", self.active_tab as u8))
                    .max_height(max_body_h);
                if let Some(offset_y) = pending_body_scroll {
                    scroll_area = scroll_area.vertical_scroll_offset(offset_y);
                }
                let scroll_out = scroll_area.show(ui, |ui| match self.active_tab {
                    SettingsTab::Ui => {
                        interaction = interaction.merge(show_theme_picker(
                            ui,
                            &mut settings.theme,
                            &settings.text_gamma,
                            &mut self.theme_swatch_cursor,
                            palette,
                            &mut focus_tracker,
                        ));
                        ui.add_space(8.0);
                        show_diff_color_strength_picker(
                            ui,
                            &mut settings.diff_color_strength,
                            palette,
                            &mut focus_tracker,
                        );
                        ui.add_space(8.0);
                        interaction = interaction.merge(show_text_gamma_controls(
                            ui,
                            settings.theme,
                            &mut settings.text_gamma,
                            &mut focus_tracker,
                        ));
                        ui.add_space(8.0);
                        show_vertical_tabs_checkbox(
                            ui,
                            &mut settings.tab_bar_position,
                            &mut focus_tracker,
                        );
                        ui.add_space(8.0);
                        interaction = interaction.merge(show_wheel_scroll_speed_control(
                            ui,
                            &mut settings.wheel_scroll_speed,
                            &mut focus_tracker,
                        ));
                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(8.0);
                        interaction = interaction.merge(self.show_font_section(
                            ui,
                            settings,
                            palette,
                            font_catalog,
                            &mut focus_tracker,
                        ));
                    }
                    SettingsTab::Editor => {
                        interaction = show_editor_tab(
                            ui,
                            settings,
                            &self.editor_env_hint,
                            palette,
                            &mut focus_tracker,
                        );
                    }
                    SettingsTab::FileFilters => {
                        interaction = show_file_filters_tab(
                            ui,
                            &mut settings.file_filters,
                            &mut self.selected_file_filter,
                            &mut self.scroll_file_filter_selection,
                            palette,
                            &mut focus_tracker,
                        );
                    }
                    SettingsTab::TextFilters => {
                        interaction = show_text_filters_tab(
                            ui,
                            settings,
                            &mut self.selected_text_filter,
                            &mut self.scroll_text_filter_selection,
                            &mut self.text_regex_validation_cache,
                            palette,
                            &mut focus_tracker,
                        );
                    }
                    SettingsTab::SupportedFiletypes => {
                        interaction = show_supported_filetypes_tab(
                            ui,
                            &mut settings.filetype_mappings,
                            &mut self.selected_filetype_mapping,
                            &mut self.scroll_filetype_mapping_selection,
                            &mut self.filetype_query,
                            palette,
                            &mut focus_tracker,
                        );
                    }
                    SettingsTab::RepoFrequentlyModifiedDirs => {
                        interaction = show_repo_frequently_modified_dirs_tab(
                            ui,
                            &mut settings.repo_frequently_modified_dirs,
                            &mut self.selected_repo_frequently_modified_dir,
                            &mut self.scroll_repo_frequently_modified_dir_selection,
                            &mut self.focus_repo_frequently_modified_dir_selection,
                            palette,
                            &mut focus_tracker,
                        );
                    }
                    SettingsTab::Shortcuts => {
                        interaction = show_shortcuts_tab(
                            ui,
                            &mut self.shortcut_query,
                            palette,
                            &mut focus_tracker,
                        );
                    }
                    SettingsTab::About => {
                        show_about_tab_tracked(
                            ui,
                            &self.config_path_label,
                            &mut settings.check_for_updates,
                            update_manager,
                            palette,
                            Some(&mut focus_tracker),
                            &mut pending_focus,
                            &mut next_pending_focus,
                        );
                    }
                });
                self.body_scroll_metrics[tab_idx] = BodyScrollMetrics {
                    offset_y: scroll_out.state.offset.y,
                    viewport_h: scroll_out.inner_rect.height(),
                    content_h: scroll_out.content_size.y,
                };

                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let close_resp = ui
                            .scope_builder(
                                egui::UiBuilder::new().id_salt(SETTINGS_CLOSE_BTN_ID),
                                |ui| ui.button("Close"),
                            )
                            .inner;
                        self.close_btn_id = Some(close_resp.id);
                        if pending_focus == Some(PendingFocus::CloseButton)
                            || next_pending_focus == Some(PendingFocus::CloseButton)
                        {
                            close_resp.request_focus();
                            if next_pending_focus == Some(PendingFocus::CloseButton) {
                                next_pending_focus = None;
                            }
                        }
                        focus_tracker.track(&close_resp);
                        if close_resp.clicked() {
                            self.open = false;
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&self.config_path_label)
                                        .small()
                                        .color(palette.muted),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&self.config_path_label);
                        });
                    });
                });
            });

        if !focus_tracker.leaving_focus_ids.is_empty() {
            ctx.data_mut(|d| {
                for unconsumed_old in focus_tracker.leaving_focus_ids {
                    d.remove::<String>(unconsumed_old);
                }
            });
        }
        if let Some(next_pf) = next_pending_focus {
            self.pending_focus = Some(next_pf);
            ctx.request_repaint();
        }
        let popup_is_open = egui::Popup::is_any_open(ctx);
        let requested_focus_id = focus_tracker.just_focused;
        self.focus_order = focus_tracker.focus_order;
        let mut current_focused = ctx.memory(|m| m.focused());
        let deferred_tab = std::mem::take(&mut self.pending_tab_delta);
        if deferred_tab != 0 && !popup_is_open {
            self.advance_tab_focus(ctx, current_focused, deferred_tab);
            current_focused = ctx.memory(|m| m.focused());
            ctx.request_repaint();
        }
        // If a control requested in `preprocess_raw_input` disappeared this frame
        // (for example an async update state transition hid an About button),
        // fall forward to Close or the first enabled control instead of dropping focus.
        if let Some(req_id) = requested_focus_id {
            if current_focused == Some(req_id) && !self.focus_order.contains(&req_id) {
                if let Some(fallback) = self.close_btn_id.or_else(|| self.focus_order.first().copied()) {
                    ctx.memory_mut(|m| m.request_focus(fallback));
                    current_focused = Some(fallback);
                    ctx.request_repaint();
                }
            }
        }
        let focus_in_settings = current_focused.is_none_or(|id| self.focus_order.contains(&id));
        if !popup_was_open
            && !popup_is_open
            && !interaction.owns_vertical_arrows
            && focus_in_settings
        {
            if let Some(target_y) =
                poll_body_keyboard_scroll(ctx, self.body_scroll_metrics[self.active_tab.index()])
            {
                self.pending_body_scroll = Some(target_y);
                ctx.request_repaint();
            }
        }

        // Lock all cardinal arrows on every focused Settings control whenever no
        // popup is open so egui's spatial arrow navigation can never jump focus
        // onto the window title-bar close button or background panels.
        if !popup_is_open {
            if let Some(id) = current_focused {
                if self.focus_order.contains(&id) {
                    ctx.memory_mut(|m| m.set_focus_lock_filter(id, ALL_ARROWS_LOCK_FILTER));
                }
            }
        }

        let blurred_non_settings_widget =
            self.non_settings_widget_focused_before_pass && current_focused.is_none();
        self.non_settings_widget_focused_before_pass = false;
        let close_via_esc = !popup_was_open
            && !interaction.escape_blocked
            && !blurred_non_settings_widget
            && current_focused.is_none()
            && ctx.input_mut(crate::escape_shortcut_pressed);
        if !keep_open || close_via_esc {
            self.close();
        }
        if !self.open {
            clear_combo_kb_state(ctx);
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
            egui::Popup::close_all(ctx);
            self.close();
            return SettingsDialogStatus::default();
        }
        SettingsDialogStatus {
            defer_persist: interaction.editing_settings,
            defer_file_filters: self.active_tab == SettingsTab::FileFilters
                && interaction.editing_settings,
            defer_text_filters: self.active_tab == SettingsTab::TextFilters
                && interaction.editing_settings,
            defer_filetype_mappings: self.active_tab == SettingsTab::SupportedFiletypes
                && interaction.editing_settings,
        }
    }

    fn show_font_section(
        &mut self,
        ui: &mut Ui,
        settings: &mut Settings,
        palette: &Palette,
        font_catalog: &FontCatalogState,
        focus_tracker: &mut FocusTracker,
    ) -> SectionInteraction {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Fonts").strong());
            for (slot, label) in [
                (FontSlot::Editor, "Editor"),
                (FontSlot::Tree, "Tree view"),
                (FontSlot::Ui, "UI"),
            ] {
                let resp = ui.selectable_value(&mut self.font_tab, slot, label);
                focus_tracker.track(&resp);
            }
        });
        ui.add_space(6.0);

        let slot = self.font_tab;
        let spec = slot_spec(slot);
        let idx = slot.index();
        let list_state = FontListState {
            fonts: font_catalog.fonts_for(slot),
            catalog_generation: font_catalog.generation(),
            scanning: font_catalog.is_scanning(),
            scan_error: font_catalog.scan_error(),
            font_error: self.font_errors[idx].as_deref(),
        };
        let query = &mut self.font_queries[idx];
        let cursor = &mut self.font_cursors[idx];
        let filter_cache = &mut self.font_filter_caches[idx];
        let scroll_state = &mut self.font_list_scroll[idx];
        let font_size = match slot {
            FontSlot::Editor => &mut settings.font_size,
            FontSlot::Tree => &mut settings.tree_font_size,
            FontSlot::Ui => &mut settings.ui_font_size,
        };
        let family = match slot {
            FontSlot::Editor => &mut settings.font_family,
            FontSlot::Tree => &mut settings.tree_font_family,
            FontSlot::Ui => &mut settings.ui_font_family,
        };

        ui.push_id(slot, |ui| {
            let picker = show_font_picker(
                ui,
                &spec,
                family,
                query,
                cursor,
                filter_cache,
                scroll_state,
                &list_state,
                palette,
                focus_tracker,
            );
            ui.add_space(8.0);
            let slider = show_font_size_row(ui, font_size, spec.default_size, focus_tracker);
            ui.add_space(10.0);
            match slot {
                FontSlot::Editor => show_editor_preview(
                    ui,
                    *font_size,
                    settings.show_line_numbers,
                    settings.wrap_lines,
                    settings.wrap_to_window,
                    settings.wrap_width,
                    palette,
                ),
                FontSlot::Tree => show_tree_preview(ui, *font_size, palette),
                FontSlot::Ui => show_ui_preview(ui, palette),
            }
            picker.merge(slider)
        })
        .inner
    }
}

fn show_editor_tab(
    ui: &mut Ui,
    settings: &mut Settings,
    editor_env_hint: &str,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();

    ui.label(RichText::new("Display & Wrapping").strong());
    ui.add_space(4.0);
    focus_tracker.track(&ui.checkbox(&mut settings.show_line_numbers, "Show line numbers"));
    focus_tracker.track(&ui.checkbox(
        &mut settings.highlight_current_line,
        "Highlight current line",
    ));
    focus_tracker.track(&ui.checkbox(&mut settings.syntax_highlight, "Syntax highlighting"));
    focus_tracker.track(&ui.checkbox(&mut settings.show_whitespace, "Show whitespace"));
    let mut wrap_checkbox_id = None;
    ui.horizontal(|ui| {
        let wrap_cb = ui.checkbox(&mut settings.wrap_lines, "Wrap lines");
        wrap_checkbox_id = Some(wrap_cb.id);
        focus_tracker.track(&wrap_cb);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let reset_resp = ui.add_enabled(
                settings.wrap_lines
                    && !settings.wrap_to_window
                    && settings.wrap_width != DEFAULT_WRAP_WIDTH,
                Button::new("Reset"),
            );
            focus_tracker.track(&reset_resp);
            if reset_resp.clicked() {
                let was_focused = reset_resp.has_focus();
                settings.wrap_width = DEFAULT_WRAP_WIDTH;
                if was_focused {
                    if let Some(id) = wrap_checkbox_id {
                        ui.memory_mut(|m| m.request_focus(id));
                        ui.ctx().request_repaint();
                    }
                }
            }
        });
    });
    ui.add_enabled_ui(settings.wrap_lines, |ui| {
        ui.horizontal(|ui| {
            ui.add_space(18.0);
            let resp = ui
                .checkbox(&mut settings.wrap_to_window, "Wrap at window width")
                .on_hover_text("Dynamically wrap lines to fit each diff pane's visible width");
            focus_tracker.track(&resp);
        });
    });
    let wrap_slider = ui
        .add_enabled_ui(settings.wrap_lines && !settings.wrap_to_window, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                ui.label("Wrap width");
                ui.spacing_mut().slider_width = (ui.available_width() - 104.0).clamp(120.0, 260.0);
                show_slider_with_drag_value(
                    ui,
                    &mut settings.wrap_width,
                    MIN_WRAP_WIDTH..=MAX_WRAP_WIDTH,
                    None,
                    " cols",
                    false,
                    focus_tracker,
                )
                .1
            })
            .inner
        })
        .inner;
    interaction = interaction.merge(wrap_slider);

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(8.0);

    ui.label(RichText::new("Indentation").strong());
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Tab width");
        ui.spacing_mut().slider_width = (ui.available_width() - 160.0).clamp(120.0, 240.0);
        let (tab_slider_id, tab_slider) = show_slider_with_drag_value(
            ui,
            &mut settings.tab_width,
            MIN_TAB_WIDTH..=MAX_TAB_WIDTH,
            None,
            "",
            false,
            focus_tracker,
        );
        interaction = interaction.merge(tab_slider);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let reset_resp =
                ui.add_enabled(settings.tab_width != DEFAULT_TAB_WIDTH, Button::new("Reset"));
            focus_tracker.track(&reset_resp);
            if reset_resp.clicked() {
                let was_focused = reset_resp.has_focus();
                settings.tab_width = DEFAULT_TAB_WIDTH;
                if was_focused {
                    ui.memory_mut(|m| m.request_focus(tab_slider_id));
                    ui.ctx().request_repaint();
                }
            }
        });
    });
    focus_tracker.track(&ui.checkbox(
        &mut settings.insert_spaces_for_tabs,
        "Insert spaces instead of tabs",
    ));

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(8.0);

    ui.label(RichText::new("External Editor").strong());
    ui.add_space(4.0);
    focus_tracker.track(&ui.checkbox(
        &mut settings.use_default_system_editor,
        "Use default system editor",
    ));
    let cmd_interaction = ui
        .add_enabled_ui(!settings.use_default_system_editor, |ui| {
            ui.horizontal(|ui| {
                ui.label("Editor command");
                let resp = ui.add(
                    TextEdit::singleline(&mut settings.external_editor_command)
                        .desired_width(f32::INFINITY)
                        .hint_text(editor_env_hint),
                );
                focus_tracker.track(&resp);
                SectionInteraction {
                    escape_blocked: resp.has_focus() || resp.lost_focus(),
                    editing_settings: resp.has_focus(),
                    owns_vertical_arrows: resp.has_focus(),
                }
            })
            .inner
        })
        .inner;
    interaction = interaction.merge(cmd_interaction);
    ui.label(
        RichText::new(
            "Leave empty to use $VISUAL / $EDITOR (falls back to system default if only a terminal editor is set). Optional {file} and {line} placeholders are substituted; otherwise the file path is appended.",
        )
        .small()
        .color(palette.muted),
    );
    interaction
}

fn show_file_filters_tab(
    ui: &mut Ui,
    rules: &mut Vec<FileFilterRule>,
    selected: &mut Option<usize>,
    scroll_to_selected: &mut bool,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    ui.label(RichText::new("Filename filters").strong());
    ui.label(
        RichText::new(
            "When performing directory comparisons, you may filter out files and directories by name. Each pattern is a list of shell style wildcards separated by spaces.",
        )
        .small()
        .color(palette.muted),
    );
    ui.add_space(6.0);

    let scroll_now = std::mem::take(scroll_to_selected);
    let mut rows: Vec<(&mut bool, &mut String, &mut String, Option<String>)> = rules
        .iter_mut()
        .map(|r| (&mut r.active, &mut r.name, &mut r.pattern, None))
        .collect();
    let interaction = show_filter_table(
        ui,
        "file_filters",
        &mut rows,
        selected,
        scroll_now,
        palette,
        focus_tracker,
    );

    ui.add_space(6.0);
    let mut reset = false;
    if show_filter_list_controls(
        ui,
        rules,
        selected,
        || FileFilterRule {
            active: true,
            name: "New filter".into(),
            pattern: String::new(),
        },
        &mut reset,
        focus_tracker,
    ) {
        *scroll_to_selected = true;
    }
    if reset {
        *rules = default_file_filters();
        *selected = (!rules.is_empty()).then_some(0);
        *scroll_to_selected = true;
    }

    interaction
}

fn show_text_filters_tab(
    ui: &mut Ui,
    settings: &mut Settings,
    selected: &mut Option<usize>,
    scroll_to_selected: &mut bool,
    validation_cache: &mut HashMap<String, Option<String>>,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();
    ui.label(RichText::new("Whitespace").strong());
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Ignore whitespace");
        let items: Vec<ComboItem<'_>> = WhitespaceMode::ALL
            .iter()
            .map(|mode| ComboItem {
                label: mode.label(),
                hover_text: Some(mode.description()),
                separator_after: false,
            })
            .collect();
        let current_idx = WhitespaceMode::ALL
            .iter()
            .position(|&m| m == settings.file_diff.ignore_whitespace);
        let combo = show_keyboard_combo_box(
            ui,
            "settings_whitespace_combo",
            settings.file_diff.ignore_whitespace.label(),
            current_idx,
            &items,
            260.0,
            None,
            false,
            focus_tracker,
        );
        if let Some(chosen) = combo.chosen {
            settings.file_diff.ignore_whitespace = WhitespaceMode::ALL[chosen];
        }
        interaction = interaction.merge(combo.interaction);
    });

    ui.add_space(8.0);
    ui.separator();
    ui.add_space(6.0);

    ui.label(RichText::new("Change trimming").strong());
    ui.add_space(2.0);
    focus_tracker.track(&ui.checkbox(
        &mut settings.trim_blank_lines,
        "Trim blank line differences from the start and end of changes",
    ));

    ui.add_space(8.0);
    ui.separator();
    ui.add_space(6.0);

    ui.label(RichText::new("Text filters").strong());
    ui.label(
        RichText::new(
            "When performing file comparisons, you may ignore certain types of changes. Each pattern here is a regular expression which replaces matching text with the empty string before comparison is performed. If the expression contains groups, only the groups are replaced.",
        )
        .small()
        .color(palette.muted),
    );
    ui.add_space(6.0);

    let errors: Vec<Option<String>> = settings
        .text_filters
        .iter()
        .map(|r| {
            validation_cache
                .entry(r.pattern.clone())
                .or_insert_with(|| validate_text_filter_pattern(&r.pattern).err())
                .clone()
        })
        .collect();
    if validation_cache.len() > 64 {
        let active_keys: std::collections::HashSet<&str> = settings
            .text_filters
            .iter()
            .map(|r| r.pattern.as_str())
            .collect();
        validation_cache.retain(|k, _| active_keys.contains(k.as_str()));
    }
    let scroll_now = std::mem::take(scroll_to_selected);
    let mut rows: Vec<(&mut bool, &mut String, &mut String, Option<String>)> = settings
        .text_filters
        .iter_mut()
        .zip(errors)
        .map(|(r, err)| (&mut r.active, &mut r.name, &mut r.pattern, err))
        .collect();
    interaction = interaction.merge(show_filter_table(
        ui,
        "text_filters",
        &mut rows,
        selected,
        scroll_now,
        palette,
        focus_tracker,
    ));

    ui.add_space(6.0);
    let mut reset = false;
    if show_filter_list_controls(
        ui,
        &mut settings.text_filters,
        selected,
        || TextFilterRule {
            active: true,
            name: "New filter".into(),
            pattern: String::new(),
        },
        &mut reset,
        focus_tracker,
    ) {
        *scroll_to_selected = true;
    }
    if reset {
        settings.text_filters = default_text_filters();
        *selected = (!settings.text_filters.is_empty()).then_some(0);
        *scroll_to_selected = true;
    }

    interaction
}

fn filetype_matches_query(entry: &FiletypeEntry, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    if entry.name.to_lowercase().contains(&q) {
        return true;
    }
    let ext_q = q
        .strip_prefix("*.")
        .or_else(|| q.strip_prefix('.'))
        .unwrap_or(&q);
    entry.file_extensions.iter().any(|ext| {
        let lower = ext.to_lowercase();
        lower.contains(&q) || (!ext_q.is_empty() && lower.contains(ext_q))
    })
}

fn format_filetype_extensions(exts: &[String]) -> String {
    if exts.is_empty() {
        "(no default extensions)".into()
    } else {
        exts.join(", ")
    }
}

fn show_filetype_row(
    ui: &mut Ui,
    entry: &FiletypeEntry,
    striped: bool,
    name_col_w: f32,
    ext_col_w: f32,
    palette: &Palette,
) -> (egui::Rect, egui::Rect, egui::Rect) {
    let inner_w = name_col_w + SHORTCUT_COL_GAP + ext_col_w;
    let row_fill = if striped {
        ui.visuals().faint_bg_color
    } else {
        egui::Color32::TRANSPARENT
    };
    let mut name_rect = egui::Rect::NOTHING;
    let mut ext_rect = egui::Rect::NOTHING;
    let ext_text = format_filetype_extensions(entry.file_extensions);
    let ext_color = if entry.file_extensions.is_empty() {
        palette.muted
    } else {
        palette.status_modified
    };
    let row_resp = egui::Frame::NONE
        .fill(row_fill)
        .corner_radius(2.0)
        .inner_margin(egui::Margin::symmetric(6, 3))
        .show(ui, |ui| {
            ui.set_min_width(inner_w);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = SHORTCUT_COL_GAP;
                ui.allocate_ui_with_layout(
                    vec2(name_col_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_min_width(name_col_w);
                        ui.set_max_width(name_col_w);
                        name_rect = ui.add(egui::Label::new(entry.name).wrap()).rect;
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(ext_col_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_min_width(ext_col_w);
                        ui.set_max_width(ext_col_w);
                        ext_rect = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(&ext_text).monospace().color(ext_color),
                                )
                                .wrap(),
                            )
                            .rect;
                    },
                );
            });
        })
        .response;
    (row_resp.rect, name_rect, ext_rect)
}

#[allow(clippy::too_many_arguments)]
fn show_custom_filetype_mapping_row(
    ui: &mut Ui,
    idx: usize,
    rule: &mut FiletypeMappingRule,
    selected: &mut Option<usize>,
    scroll_to_selected: bool,
    active_w: f32,
    pattern_w: f32,
    syntax_w: f32,
    row_h: f32,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();
    let is_selected = *selected == Some(idx);
    let syntax_err = validate_filetype_mapping_syntax(&rule.syntax).err();
    let row_resp = egui::Frame::NONE
        .fill(if is_selected {
            palette.active_line_tint
        } else {
            egui::Color32::TRANSPARENT
        })
        .inner_margin(egui::Margin::symmetric(2, 2))
        .show(ui, |ui| {
            ui.push_id(("filetype_mapping", idx), |ui| {
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        vec2(active_w, row_h),
                        Layout::centered_and_justified(egui::Direction::LeftToRight),
                        |ui| {
                            let cb_resp = ui.checkbox(&mut rule.active, "");
                            focus_tracker.track(&cb_resp);
                            if focus_tracker.is_newly_focused(&cb_resp) || cb_resp.clicked() {
                                *selected = Some(idx);
                            }
                        },
                    );
                    let pat_resp = ui.add(
                        TextEdit::singleline(&mut rule.pattern)
                            .desired_width(pattern_w)
                            .hint_text("*.bp BUILD"),
                    );
                    focus_tracker.track(&pat_resp);
                    if focus_tracker.is_newly_focused(&pat_resp) || pat_resp.clicked() {
                        *selected = Some(idx);
                    }
                    interaction.escape_blocked |= pat_resp.has_focus() || pat_resp.lost_focus();
                    interaction.editing_settings |= pat_resp.has_focus();
                    interaction.owns_vertical_arrows |= pat_resp.has_focus();

                    let selected_label = if rule.syntax.trim().is_empty() {
                        "Select syntax..."
                    } else {
                        rule.syntax.as_str()
                    };
                    let mut selected_rich = RichText::new(selected_label);
                    if syntax_err.is_some() {
                        selected_rich = selected_rich.color(palette.status_error);
                    }
                    let syntaxes = selectable_syntaxes();
                    let mut items = Vec::with_capacity(syntaxes.len() + 1);
                    items.push(ComboItem {
                        label: PLAIN_TEXT_SYNTAX_NAME,
                        hover_text: None,
                        separator_after: true,
                    });
                    for info in syntaxes {
                        items.push(ComboItem {
                            label: info.name,
                            hover_text: None,
                            separator_after: false,
                        });
                    }
                    let current_idx = if is_plain_text_name(&rule.syntax) {
                        Some(0)
                    } else {
                        syntaxes
                            .iter()
                            .position(|info| rule.syntax.trim().eq_ignore_ascii_case(info.name))
                            .map(|pos| pos + 1)
                    };
                    let combo = show_keyboard_combo_box(
                        ui,
                        ("filetype_mapping_syntax", idx),
                        selected_rich,
                        current_idx,
                        &items,
                        syntax_w,
                        Some(260.0),
                        true,
                        focus_tracker,
                    );
                    if focus_tracker.is_newly_focused(&combo.response) || combo.response.clicked() {
                        *selected = Some(idx);
                    }
                    if let Some(chosen) = combo.chosen {
                        rule.syntax = items[chosen].label.into();
                        *selected = Some(idx);
                    }
                    if let Some(msg) = syntax_err.as_deref() {
                        combo.response.on_hover_text(msg);
                    }
                    interaction = interaction.merge(combo.interaction);
                });
                if let Some(msg) = syntax_err.as_deref() {
                    ui.label(RichText::new(msg).small().color(palette.status_error));
                }
            });
        });
    if scroll_to_selected && is_selected {
        row_resp.response.scroll_to_me(None);
    }
    if row_resp.response.contains_pointer() && ui.input(|i| i.pointer.primary_clicked()) {
        *selected = Some(idx);
    }
    interaction
}

fn show_custom_filetype_mappings_table(
    ui: &mut Ui,
    rules: &mut [FiletypeMappingRule],
    selected: &mut Option<usize>,
    scroll_to_selected: bool,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();
    if let Some(sel) = *selected {
        if sel >= rules.len() {
            *selected = (!rules.is_empty()).then_some(rules.len().saturating_sub(1));
        }
    }
    let total_w = ui.available_width().max(360.0);
    let body_font = TextStyle::Body.resolve(ui.style());
    let header_h = ui.text_style_height(&TextStyle::Body).max(18.0);
    let active_label_w = ui
        .fonts_mut(|f| {
            f.layout_no_wrap("Active".to_owned(), body_font, ui.visuals().text_color())
                .size()
                .x
        })
        .ceil();
    let active_w = (active_label_w + 10.0).max(46.0);
    let spacing = ui.spacing().item_spacing.x;
    let rem_w = (total_w - active_w - spacing * 2.0 - 24.0).max(200.0);
    let syntax_w = (rem_w * 0.44).clamp(110.0, 210.0);
    let pattern_w = (rem_w - syntax_w).max(90.0);

    egui::Frame::group(ui.style())
        .inner_margin(4.0)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(2.0);
                ui.add_sized(
                    [active_w, header_h],
                    egui::Label::new(RichText::new("Active").strong()),
                );
                ui.add_sized(
                    [pattern_w, header_h],
                    egui::Label::new(RichText::new("Pattern").strong()),
                );
                ui.label(RichText::new("Syntax").strong());
            });
            ui.separator();
            ScrollArea::vertical()
                .id_salt(("filetype_mappings", "scroll"))
                .max_height(155.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if rules.is_empty() {
                        ui.label(
                            RichText::new("No custom mappings yet. Click '+' to add one.")
                                .small()
                                .color(palette.muted),
                        );
                        return;
                    }
                    let row_h = ui.spacing().interact_size.y.max(header_h);
                    for (idx, rule) in rules.iter_mut().enumerate() {
                        interaction = interaction.merge(show_custom_filetype_mapping_row(
                            ui,
                            idx,
                            rule,
                            selected,
                            scroll_to_selected,
                            active_w,
                            pattern_w,
                            syntax_w,
                            row_h,
                            palette,
                            focus_tracker,
                        ));
                    }
                });
        });
    interaction
}

fn show_supported_filetypes_tab(
    ui: &mut Ui,
    rules: &mut Vec<FiletypeMappingRule>,
    selected: &mut Option<usize>,
    scroll_to_selected: &mut bool,
    query_buf: &mut String,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    ui.label(RichText::new("Custom filetype mappings").strong());
    ui.label(
        RichText::new(
            "Map extensions, filenames, or shell wildcards to a syntax language (e.g. *.bp, .star, BUILD, *.{mk,mak}). Checked in order before built-in rules.",
        )
        .small()
        .color(palette.muted),
    );
    ui.add_space(6.0);

    let scroll_now = std::mem::take(scroll_to_selected);
    let mut interaction = show_custom_filetype_mappings_table(
        ui,
        rules,
        selected,
        scroll_now,
        palette,
        focus_tracker,
    );

    ui.add_space(6.0);
    let mut clear_all = false;
    if show_ordered_list_controls(
        ui,
        rules,
        selected,
        "Add custom filetype mapping",
        "Remove selected mapping",
        || FiletypeMappingRule {
            active: true,
            pattern: String::new(),
            syntax: PLAIN_TEXT_SYNTAX_NAME.into(),
        },
        "Clear all",
        !rules.is_empty(),
        true,
        &mut clear_all,
        focus_tracker,
    ) {
        *scroll_to_selected = true;
    }
    if clear_all {
        rules.clear();
        *selected = None;
    }

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(8.0);

    let all_entries = supported_filetypes();
    let filtered: Vec<&FiletypeEntry> = all_entries
        .iter()
        .filter(|entry| filetype_matches_query(entry, query_buf))
        .collect();

    ui.horizontal(|ui| {
        ui.label(RichText::new("Built-in filetypes").strong());
        let count_label = if query_buf.trim().is_empty() {
            format!("({} languages)", all_entries.len())
        } else {
            format!("({} of {} languages)", filtered.len(), all_entries.len())
        };
        ui.label(RichText::new(count_label).small().color(palette.muted));
    });
    ui.add_space(4.0);

    let filter_interaction = show_filter_query_bar(
        ui,
        query_buf,
        "Filter by language or extension (e.g. rust, .py, Makefile)...",
        focus_tracker,
    );
    ui.add_space(6.0);

    let avail_w = ui.available_width().max(320.0);
    let inner_w = (avail_w - 12.0).max(300.0);
    let name_col_w = (inner_w * 0.38).clamp(130.0, 210.0);
    let ext_col_w = (inner_w - name_col_w - SHORTCUT_COL_GAP).max(120.0);

    if filtered.is_empty() {
        ui.label(RichText::new("No matching filetypes.").color(palette.muted));
    } else {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (row_idx, entry) in filtered.iter().enumerate() {
                show_filetype_row(ui, entry, row_idx % 2 == 1, name_col_w, ext_col_w, palette);
            }
        });
    }

    interaction = interaction.merge(filter_interaction);
    interaction
}

#[allow(clippy::too_many_arguments)]
fn show_repo_frequently_modified_dirs_table(
    ui: &mut Ui,
    dirs: &mut [String],
    selected: &mut Option<usize>,
    scroll_to_selected: bool,
    focus_selected: bool,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();
    if let Some(sel) = *selected {
        if sel >= dirs.len() {
            *selected = (!dirs.is_empty()).then_some(dirs.len().saturating_sub(1));
        }
    }

    egui::Frame::group(ui.style())
        .inner_margin(4.0)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(2.0);
                ui.label(RichText::new("Directory").strong());
            });
            ui.separator();
            ScrollArea::vertical()
                .id_salt(("repo_frequently_modified_dirs", "scroll"))
                .max_height(210.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if dirs.is_empty() {
                        ui.label(
                            RichText::new(
                                "No frequently modified directories configured. Click '+' to add one.",
                            )
                            .small()
                            .color(palette.muted),
                        );
                        return;
                    }
                    for (idx, dir) in dirs.iter_mut().enumerate() {
                        let is_selected = *selected == Some(idx);
                        let err = validate_frequently_modified_dir(dir).err();
                        let row_resp = egui::Frame::NONE
                            .fill(if is_selected {
                                palette.active_line_tint
                            } else {
                                egui::Color32::TRANSPARENT
                            })
                            .inner_margin(egui::Margin::symmetric(2, 2))
                            .show(ui, |ui| {
                                ui.push_id(("repo_frequently_modified_dir", idx), |ui| {
                                    let mut edit = TextEdit::singleline(dir)
                                        .desired_width(f32::INFINITY)
                                        .hint_text("e.g. frameworks/base or build");
                                    if err.is_some() {
                                        edit = edit.text_color(palette.status_error);
                                    }
                                    let edit_resp = ui.add(edit);
                                    if focus_selected && is_selected {
                                        edit_resp.request_focus();
                                    }
                                    focus_tracker.track(&edit_resp);
                                    if focus_tracker.is_newly_focused(&edit_resp)
                                        || edit_resp.clicked()
                                        || edit_resp.drag_started()
                                    {
                                        *selected = Some(idx);
                                    }
                                    interaction.escape_blocked |=
                                        edit_resp.has_focus() || edit_resp.lost_focus();
                                    interaction.editing_settings |= edit_resp.has_focus();
                                    interaction.owns_vertical_arrows |= edit_resp.has_focus();
                                    if let Some(msg) = err {
                                        edit_resp.on_hover_text(msg);
                                        ui.label(
                                            RichText::new(msg).small().color(palette.status_error),
                                        );
                                    }
                                });
                            });
                        if scroll_to_selected && is_selected {
                            row_resp.response.scroll_to_me(None);
                        }
                        if row_resp.response.contains_pointer()
                            && ui.input(|i| i.pointer.primary_clicked())
                        {
                            *selected = Some(idx);
                        }
                    }
                });
        });
    interaction
}

fn show_repo_frequently_modified_dirs_tab(
    ui: &mut Ui,
    dirs: &mut Vec<String>,
    selected: &mut Option<usize>,
    scroll_to_selected: &mut bool,
    focus_selected: &mut bool,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    ui.label(RichText::new("Frequently modified directories").strong());
    ui.label(
        RichText::new("Check the following git projects first")
            .small()
            .color(palette.muted),
    );
    ui.add_space(6.0);

    let scroll_now = std::mem::take(scroll_to_selected);
    let focus_now = std::mem::take(focus_selected);
    let interaction = show_repo_frequently_modified_dirs_table(
        ui,
        dirs,
        selected,
        scroll_now,
        focus_now,
        palette,
        focus_tracker,
    );

    ui.add_space(6.0);
    let prev_len = dirs.len();
    let mut reset = false;
    if show_ordered_list_controls(
        ui,
        dirs,
        selected,
        "Add directory",
        "Remove selected directory",
        String::new,
        "Reset defaults",
        true,
        false,
        &mut reset,
        focus_tracker,
    ) {
        *scroll_to_selected = true;
        if dirs.len() > prev_len {
            *focus_selected = true;
            ui.ctx().request_repaint();
        }
    }
    if reset {
        *dirs = default_repo_frequently_modified_dirs();
        *selected = (!dirs.is_empty()).then_some(0);
        *scroll_to_selected = true;
    }

    interaction
}

const SHORTCUT_COL_GAP: f32 = 12.0;

fn show_shortcut_row(
    ui: &mut Ui,
    entry: &ShortcutEntry,
    striped: bool,
    key_col_w: f32,
    action_col_w: f32,
    palette: &Palette,
) -> (egui::Rect, egui::Rect, egui::Rect) {
    let inner_w = key_col_w + SHORTCUT_COL_GAP + action_col_w;
    let row_fill = if striped {
        ui.visuals().faint_bg_color
    } else {
        egui::Color32::TRANSPARENT
    };
    let mut key_rect = egui::Rect::NOTHING;
    let mut action_rect = egui::Rect::NOTHING;
    let row_resp = egui::Frame::NONE
        .fill(row_fill)
        .corner_radius(2.0)
        .inner_margin(egui::Margin::symmetric(6, 3))
        .show(ui, |ui| {
            ui.set_min_width(inner_w);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = SHORTCUT_COL_GAP;
                ui.allocate_ui_with_layout(
                    vec2(key_col_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_min_width(key_col_w);
                        key_rect = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(entry.keys)
                                        .monospace()
                                        .color(palette.status_modified),
                                )
                                .wrap(),
                            )
                            .rect;
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(action_col_w, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_min_width(action_col_w);
                        action_rect = ui.add(egui::Label::new(entry.action).wrap()).rect;
                    },
                );
            });
        })
        .response;
    (row_resp.rect, key_rect, action_rect)
}

fn show_shortcuts_tab(
    ui: &mut Ui,
    query_buf: &mut String,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    ui.label(
        RichText::new(
            "Keyboard shortcuts reference (read-only). On macOS, Ctrl corresponds to Cmd.",
        )
        .small()
        .color(palette.muted),
    );
    ui.add_space(6.0);

    let filter_interaction = show_filter_query_bar(
        ui,
        query_buf,
        "Filter shortcuts by key or action...",
        focus_tracker,
    );
    ui.add_space(8.0);

    let query = query_buf.trim().to_lowercase();
    let avail_w = ui.available_width().max(320.0);
    let inner_w = (avail_w - 12.0).max(300.0);
    let key_col_w = (inner_w * 0.42).clamp(160.0, 230.0);
    let action_col_w = (inner_w - key_col_w - SHORTCUT_COL_GAP).max(120.0);
    let mut matched_any = false;

    for section in SHORTCUT_SECTIONS {
        let section_matches = !query.is_empty() && section.title.to_lowercase().contains(&query);
        let entries: Vec<&ShortcutEntry> = section
            .entries
            .iter()
            .filter(|entry| {
                query.is_empty()
                    || section_matches
                    || entry.keys.to_lowercase().contains(&query)
                    || entry.action.to_lowercase().contains(&query)
            })
            .collect();
        if entries.is_empty() {
            continue;
        }
        if matched_any {
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);
        }
        matched_any = true;

        ui.label(RichText::new(section.title).strong());
        ui.add_space(4.0);
        ui.scope(|ui| {
            // Keep alternating row stripes flush vertically while each Frame sizes
            // strictly to its wrapped content height so labels never overlap or clip.
            ui.spacing_mut().item_spacing.y = 0.0;
            for (row_idx, entry) in entries.iter().enumerate() {
                show_shortcut_row(
                    ui,
                    entry,
                    row_idx % 2 == 1,
                    key_col_w,
                    action_col_w,
                    palette,
                );
            }
        });
    }

    if !matched_any {
        ui.label(RichText::new("No matching shortcuts.").color(palette.muted));
    }

    filter_interaction
}

const ABOUT_COL_GAP: f32 = 12.0;

fn show_about_row(
    ui: &mut Ui,
    left_col_w: f32,
    right_col_w: f32,
    add_left: impl FnOnce(&mut Ui) -> egui::Rect,
    add_right: impl FnOnce(&mut Ui) -> egui::Rect,
) -> (egui::Rect, egui::Rect, egui::Rect) {
    let mut left_rect = egui::Rect::NOTHING;
    let mut right_rect = egui::Rect::NOTHING;
    let row_resp = ui
        .horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = ABOUT_COL_GAP;
            ui.allocate_ui_with_layout(
                vec2(left_col_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_min_width(left_col_w);
                    ui.set_max_width(left_col_w);
                    left_rect = add_left(ui);
                },
            );
            ui.allocate_ui_with_layout(
                vec2(right_col_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_min_width(right_col_w);
                    ui.set_max_width(right_col_w);
                    right_rect = add_right(ui);
                },
            );
        })
        .response;
    (row_resp.rect, left_rect, right_rect)
}

#[cfg(test)]
fn show_about_tab(
    ui: &mut Ui,
    config_path_label: &str,
    check_for_updates: &mut bool,
    update_manager: &mut UpdateManager,
    palette: &Palette,
) -> Vec<(egui::Rect, egui::Rect, egui::Rect)> {
    let mut pending_focus = None;
    let mut next_pending_focus = None;
    show_about_tab_tracked(
        ui,
        config_path_label,
        check_for_updates,
        update_manager,
        palette,
        None,
        &mut pending_focus,
        &mut next_pending_focus,
    )
}

fn show_about_hyperlink(
    ui: &mut Ui,
    label: Option<&str>,
    url: &str,
    palette: &Palette,
    focus_tracker: &mut Option<&mut FocusTracker>,
) -> egui::Response {
    let resp = match label {
        Some(text) => ui.hyperlink_to(text, url),
        None => ui.hyperlink(url),
    };
    if let Some(tracker) = focus_tracker.as_deref_mut() {
        tracker.track(&resp);
    }
    if resp.has_focus() {
        ui.painter().rect_stroke(
            resp.rect.expand(2.0),
            2.0,
            Stroke::new(1.5_f32, palette.accent_color()),
            StrokeKind::Outside,
        );
    }
    resp
}

fn show_about_update_check_status(ui: &mut Ui, check_state: &UpdateCheckState, palette: &Palette) {
    match check_state {
        UpdateCheckState::Idle => {
            ui.add(egui::Label::new(RichText::new("Not checked yet.").color(palette.muted)).wrap());
        }
        UpdateCheckState::Checking => {
            ui.add(
                egui::Label::new(RichText::new("Checking for updates...").color(palette.muted))
                    .wrap(),
            );
        }
        UpdateCheckState::UpToDate { current_commit, .. } => {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Up to date ({}).", short_commit(current_commit)))
                        .color(palette.status_added),
                )
                .wrap(),
            );
        }
        UpdateCheckState::LocalNewer {
            current_commit,
            remote_commit,
            current_dirty,
        } => {
            let current_label = format_short_commit(current_commit, *current_dirty);
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "Local build ({current_label}) has a newer commit date than remote ({}).",
                        short_commit(remote_commit)
                    ))
                    .color(palette.status_added),
                )
                .wrap(),
            );
        }
        UpdateCheckState::UpdateAvailable {
            current_commit,
            remote_commit,
            current_dirty,
        } => {
            let current_label = format_short_commit(current_commit, *current_dirty);
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "Update available: {current_label} -> {}",
                        short_commit(remote_commit)
                    ))
                    .strong()
                    .color(palette.status_modified),
                )
                .wrap(),
            );
        }
        UpdateCheckState::UnknownCurrentCommit { remote_commit } => {
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "Built without Git commit info (latest remote: {}).",
                        short_commit(remote_commit)
                    ))
                    .color(palette.muted),
                )
                .wrap(),
            );
        }
        UpdateCheckState::Failed(err) => {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Update check failed: {err}"))
                        .color(palette.status_error),
                )
                .wrap(),
            );
        }
    }
}

fn show_about_update_actions(
    ui: &mut Ui,
    check_state: &UpdateCheckState,
    install_state: &InAppUpdateState,
    update_manager: &mut UpdateManager,
    palette: &Palette,
    focus_tracker: &mut Option<&mut FocusTracker>,
    next_pending_focus: &mut Option<PendingFocus>,
) {
    let is_checking = update_manager.is_checking();
    let is_updating = update_manager.is_updating();
    let installed_pending_restart = matches!(install_state, InAppUpdateState::Succeeded { .. });
    let recently_copied = update_manager.is_command_recently_copied(ui.ctx());
    let mut trigger_check = false;
    let mut trigger_update = false;
    let mut trigger_copy_cmd = false;
    let mut handoff_to_close = false;
    let mut handoff_to_cancel = false;

    ui.horizontal_wrapped(|ui| {
        let check_label = match check_state {
            UpdateCheckState::Idle | UpdateCheckState::Checking => "Check for updates",
            UpdateCheckState::Failed(_) => "Retry check",
            _ => "Check again",
        };
        let check_resp = ui.add_enabled(
            !is_checking && !is_updating && !installed_pending_restart,
            Button::new(check_label),
        );
        if let Some(tracker) = focus_tracker.as_deref_mut() {
            tracker.track(&check_resp);
        }
        if check_resp.clicked() {
            trigger_check = true;
            if check_resp.has_focus() {
                handoff_to_close = true;
            }
        }

        let show_update_actions = matches!(
            check_state,
            UpdateCheckState::UpdateAvailable { .. }
                | UpdateCheckState::LocalNewer { .. }
                | UpdateCheckState::UnknownCurrentCommit { .. }
        );
        if show_update_actions && !installed_pending_restart {
            let update_label = if matches!(install_state, InAppUpdateState::Failed { .. }) {
                "Retry update"
            } else if matches!(check_state, UpdateCheckState::LocalNewer { .. }) {
                "Install remote version"
            } else {
                "Update now"
            };
            let update_resp = ui
                .add_enabled(!is_updating, Button::new(update_label))
                .on_hover_text(format!("Run `{UPDATE_CLI_COMMAND}` via Cargo"));
            if let Some(tracker) = focus_tracker.as_deref_mut() {
                tracker.track(&update_resp);
            }
            if update_resp.clicked() {
                trigger_update = true;
                if update_resp.has_focus() {
                    handoff_to_cancel = true;
                }
            }

            let copy_label = if recently_copied {
                "Copied!"
            } else {
                "Copy command"
            };
            let copy_resp = ui
                .button(copy_label)
                .on_hover_text(format!("Copy `{UPDATE_CLI_COMMAND}` to clipboard"));
            if let Some(tracker) = focus_tracker.as_deref_mut() {
                tracker.track(&copy_resp);
            }
            if copy_resp.clicked() {
                trigger_copy_cmd = true;
            }
        }

        if !installed_pending_restart {
            if let UpdateCheckState::UpdateAvailable {
                current_commit,
                remote_commit,
                ..
            } = check_state
            {
                let url = compare_url(current_commit, remote_commit);
                show_about_hyperlink(ui, Some("Compare changes"), &url, palette, focus_tracker);
            }
        }
    });

    if trigger_check {
        update_manager.start_manual_check(ui.ctx());
        if handoff_to_close {
            *next_pending_focus = Some(PendingFocus::CloseButton);
        }
    }
    if trigger_update {
        update_manager.start_in_app_update(ui.ctx());
        if handoff_to_cancel {
            *next_pending_focus = Some(PendingFocus::AboutCancelButton);
        }
    }
    if trigger_copy_cmd {
        ui.ctx().copy_text(UPDATE_CLI_COMMAND.to_owned());
        update_manager.mark_command_copied(ui.ctx());
    }
}

/// Renders a wrapped label with faux-bold emphasis so the text has visibly
/// heavier strokes in egui even when an explicit foreground color is applied
/// (egui's `RichText::strong()` only adjusts color when no explicit color is set).
fn show_bold_wrapped_label(ui: &mut Ui, text: &str, color: egui::Color32) -> egui::Response {
    let label = egui::Label::new(RichText::new(text).color(color))
        .wrap()
        .selectable(false);
    let (galley_pos, galley, response) = label.layout_in_ui(ui);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Label, ui.is_enabled(), galley.text())
    });
    if ui.is_rect_visible(response.rect) {
        let ppp = ui.ctx().pixels_per_point().max(0.1);
        // Offset by an exact integer number of physical pixels so epaint's
        // pixel-snapping produces a consistent horizontal thickening at every DPI/zoom.
        let bold_dx = (0.6 * ppp).round().max(1.0) / ppp;
        ui.painter().galley(galley_pos, galley.clone(), color);
        ui.painter()
            .galley(galley_pos + vec2(bold_dx, 0.0), galley, color);
    }
    response
}

fn show_about_install_status(
    ui: &mut Ui,
    install_state: &InAppUpdateState,
    update_manager: &mut UpdateManager,
    palette: &Palette,
    focus_tracker: &mut Option<&mut FocusTracker>,
    pending_focus: &mut Option<PendingFocus>,
    next_pending_focus: &mut Option<PendingFocus>,
) {
    if matches!(install_state, InAppUpdateState::Idle) {
        return;
    }

    ui.add_space(6.0);
    if update_manager.close_blocked_warning() {
        ui.add(
            egui::Label::new(
                RichText::new("Finish or cancel the running update before closing contra.")
                    .color(palette.status_error),
            )
            .wrap(),
        );
        ui.add_space(4.0);
    }

    let mut trigger_cancel = false;
    let output_lines: &[String] = match install_state {
        InAppUpdateState::Idle => &[],
        InAppUpdateState::Running {
            output_lines,
            cancelling,
        } => {
            ui.horizontal_wrapped(|ui| {
                let status_text = if *cancelling {
                    "Cancelling update..."
                } else {
                    "Installing update via cargo install..."
                };
                show_bold_wrapped_label(ui, status_text, palette.status_deleted);
                let cancel_resp = ui
                    .scope_builder(
                        egui::UiBuilder::new().id_salt("about_update_cancel_btn"),
                        |ui| ui.add_enabled(!*cancelling, Button::new("Cancel")),
                    )
                    .inner;
                if *pending_focus == Some(PendingFocus::AboutCancelButton) && cancel_resp.enabled() {
                    cancel_resp.request_focus();
                    *pending_focus = None;
                }
                if let Some(tracker) = focus_tracker.as_deref_mut() {
                    tracker.track(&cancel_resp);
                }
                if cancel_resp.clicked() {
                    trigger_cancel = true;
                    if cancel_resp.has_focus() {
                        *next_pending_focus = Some(PendingFocus::CloseButton);
                    }
                }
            });
            output_lines
        }
        InAppUpdateState::Succeeded { output_lines } => {
            ui.add(
                egui::Label::new(
                    RichText::new("Update installed. Restart contra to use the new version.")
                        .strong()
                        .color(palette.status_added),
                )
                .wrap(),
            );
            output_lines
        }
        InAppUpdateState::Cancelled { output_lines } => {
            ui.add(
                egui::Label::new(RichText::new("Update cancelled.").color(palette.muted)).wrap(),
            );
            output_lines
        }
        InAppUpdateState::Failed {
            message,
            output_lines,
        } => {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Update failed: {message}"))
                        .color(palette.status_error),
                )
                .wrap(),
            );
            output_lines
        }
    };

    if trigger_cancel {
        update_manager.cancel_in_app_update();
    }
    show_about_update_output_log(ui, output_lines, palette);
}

fn show_about_update_output_log(ui: &mut Ui, output_lines: &[String], palette: &Palette) {
    if output_lines.is_empty() {
        return;
    }
    ui.add_space(4.0);
    egui::Frame::NONE
        .fill(palette.editor_bg)
        .stroke(Stroke::new(1.0_f32, palette.gutter_border))
        .corner_radius(3.0)
        .inner_margin(6.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ScrollArea::vertical()
                .id_salt("about_update_output")
                .max_height(140.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for line in output_lines {
                        ui.add(egui::Label::new(RichText::new(line).monospace().small()).wrap());
                    }
                });
        });
}

fn show_about_updates_section(
    ui: &mut Ui,
    check_for_updates: &mut bool,
    update_manager: &mut UpdateManager,
    palette: &Palette,
    focus_tracker: &mut Option<&mut FocusTracker>,
    pending_focus: &mut Option<PendingFocus>,
    next_pending_focus: &mut Option<PendingFocus>,
) {
    ui.label(RichText::new("Updates").strong());
    ui.add_space(4.0);

    let auto_cb = ui.checkbox(
        check_for_updates,
        "Check for updates automatically on startup (once per day)",
    );
    if let Some(tracker) = focus_tracker.as_deref_mut() {
        tracker.track(&auto_cb);
    }
    update_manager.maybe_start_about_auto_check(ui.ctx(), *check_for_updates);
    ui.add_space(4.0);

    let check_state = update_manager.check_state().clone();
    let install_state = update_manager.install_state().clone();

    if !matches!(install_state, InAppUpdateState::Succeeded { .. }) {
        show_about_update_check_status(ui, &check_state, palette);
        ui.add_space(4.0);
    }
    show_about_update_actions(
        ui,
        &check_state,
        &install_state,
        update_manager,
        palette,
        focus_tracker,
        next_pending_focus,
    );
    show_about_install_status(
        ui,
        &install_state,
        update_manager,
        palette,
        focus_tracker,
        pending_focus,
        next_pending_focus,
    );
    #[cfg(not(test))]
    if let Some((running, expected)) = crate::self_update::non_cargo_install_path_mismatch() {
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "Note: running from {}; Cargo installs updates to {}.",
                    running.display(),
                    expected.display()
                ))
                .small()
                .color(palette.muted),
            )
            .wrap(),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn show_about_tab_tracked(
    ui: &mut Ui,
    config_path_label: &str,
    check_for_updates: &mut bool,
    update_manager: &mut UpdateManager,
    palette: &Palette,
    mut focus_tracker: Option<&mut FocusTracker>,
    pending_focus: &mut Option<PendingFocus>,
    next_pending_focus: &mut Option<PendingFocus>,
) -> Vec<(egui::Rect, egui::Rect, egui::Rect)> {
    let info = build_info();
    let build_profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };

    egui::Frame::NONE
        .fill(palette.gutter_bg)
        .stroke(Stroke::new(1.0_f32, palette.gutter_border))
        .corner_radius(3.0)
        .inner_margin(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                if crate::icon::show_app_icon(ui, 48.0).is_some() {
                    // Combine with default horizontal item spacing (8 pt) for a 12 pt gap matching ABOUT_COL_GAP.
                    ui.add_space(4.0);
                }
                ui.vertical(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(env!("CARGO_PKG_NAME")).heading().strong());
                        ui.label(
                            RichText::new(format!("v{}", info.version_with_commit()))
                                .color(palette.muted),
                        );
                    });
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(env!("CARGO_PKG_DESCRIPTION")).wrap());
                });
            });
        });

    let avail_w = ui.available_width().max(260.0);
    let meta_label_w = (avail_w * 0.28).clamp(96.0, 140.0);
    let meta_val_w = (avail_w - meta_label_w - ABOUT_COL_GAP).max(140.0);
    let credit_name_w = (avail_w * 0.36).clamp(110.0, 180.0);
    let credit_desc_w = (avail_w - credit_name_w - ABOUT_COL_GAP).max(140.0);

    let mut rows = Vec::new();
    ui.add_space(10.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        let version_text = format!("{} ({build_profile})", info.version);
        rows.push(show_about_row(
            ui,
            meta_label_w,
            meta_val_w,
            |ui| ui.add(egui::Label::new(RichText::new("Version").strong()).wrap()).rect,
            |ui| ui.add(egui::Label::new(&version_text).wrap()).rect,
        ));
        let commit_label = info
            .commit_display()
            .unwrap_or_else(|| "unknown".to_owned());
        rows.push(show_about_row(
            ui,
            meta_label_w,
            meta_val_w,
            |ui| ui.add(egui::Label::new(RichText::new("Commit").strong()).wrap()).rect,
            |ui| {
                let text = if info.commit.is_some() {
                    RichText::new(&commit_label).monospace()
                } else {
                    RichText::new(&commit_label).color(palette.muted)
                };
                let resp = ui.add(egui::Label::new(text).wrap());
                if let Some(full_sha) = info.commit {
                    resp.on_hover_text(full_sha).rect
                } else {
                    resp.rect
                }
            },
        ));
        rows.push(show_about_row(
            ui,
            meta_label_w,
            meta_val_w,
            |ui| ui.add(egui::Label::new(RichText::new("License").strong()).wrap()).rect,
            |ui| ui.add(egui::Label::new(env!("CARGO_PKG_LICENSE")).wrap()).rect,
        ));
        rows.push(show_about_row(
            ui,
            meta_label_w,
            meta_val_w,
            |ui| ui.add(egui::Label::new(RichText::new("Repository").strong()).wrap()).rect,
            |ui| {
                show_about_hyperlink(
                    ui,
                    None,
                    env!("CARGO_PKG_REPOSITORY"),
                    palette,
                    &mut focus_tracker,
                )
                .rect
            },
        ));
        let platform_text = format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH);
        rows.push(show_about_row(
            ui,
            meta_label_w,
            meta_val_w,
            |ui| ui.add(egui::Label::new(RichText::new("Platform").strong()).wrap()).rect,
            |ui| ui.add(egui::Label::new(&platform_text).wrap()).rect,
        ));
        rows.push(show_about_row(
            ui,
            meta_label_w,
            meta_val_w,
            |ui| {
                ui.add(egui::Label::new(RichText::new("Settings file").strong()).wrap())
                    .rect
            },
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(config_path_label)
                            .monospace()
                            .small()
                            .color(palette.muted),
                    )
                    .wrap(),
                )
                .rect
            },
        ));
    });

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(8.0);
    show_about_updates_section(
        ui,
        check_for_updates,
        update_manager,
        palette,
        &mut focus_tracker,
        pending_focus,
        next_pending_focus,
    );

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(8.0);
    ui.label(RichText::new("Built with").strong());
    ui.add_space(4.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        for &(name, summary) in ABOUT_CREDITS {
            rows.push(show_about_row(
                ui,
                credit_name_w,
                credit_desc_w,
                |ui| ui.add(egui::Label::new(RichText::new(name).monospace()).wrap()).rect,
                |ui| {
                    ui.add(egui::Label::new(RichText::new(summary).color(palette.muted)).wrap())
                        .rect
                },
            ));
        }
    });

    rows
}

fn show_filter_table(
    ui: &mut Ui,
    id_salt: &str,
    rows: &mut [(&mut bool, &mut String, &mut String, Option<String>)],
    selected: &mut Option<usize>,
    scroll_to_selected: bool,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();
    if let Some(sel) = *selected {
        if sel >= rows.len() {
            *selected = (!rows.is_empty()).then_some(rows.len().saturating_sub(1));
        }
    }
    let total_w = ui.available_width().max(360.0);
    let body_font = TextStyle::Body.resolve(ui.style());
    let header_h = ui.text_style_height(&TextStyle::Body).max(18.0);
    let active_w = ui
        .painter()
        .layout_no_wrap("Active".into(), body_font, ui.visuals().text_color())
        .size()
        .x
        .ceil()
        .max(46.0)
        + 6.0;
    let spacing = ui.spacing().item_spacing.x;
    let name_w = ((total_w - active_w - spacing * 2.0 - 24.0) * 0.34).clamp(110.0, 175.0);
    let pattern_w = (total_w - active_w - name_w - spacing * 2.0 - 24.0).max(160.0);

    egui::Frame::group(ui.style())
        .inner_margin(4.0)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(2.0);
                ui.add_sized([active_w, header_h], egui::Label::new(RichText::new("Active").strong()));
                ui.add_sized([name_w, header_h], egui::Label::new(RichText::new("Name").strong()));
                ui.label(RichText::new("Pattern").strong());
            });
            ui.separator();
            ScrollArea::vertical()
                .id_salt((id_salt, "scroll"))
                .max_height(210.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let row_h = ui.spacing().interact_size.y;
                    for (idx, (active, name, pattern, err)) in rows.iter_mut().enumerate() {
                        let is_selected = *selected == Some(idx);
                        let row_resp = egui::Frame::NONE
                            .fill(if is_selected {
                                palette.active_line_tint
                            } else {
                                egui::Color32::TRANSPARENT
                            })
                            .inner_margin(egui::Margin::symmetric(2, 2))
                            .show(ui, |ui| {
                                ui.push_id((id_salt, idx), |ui| {
                                    ui.horizontal(|ui| {
                                        ui.allocate_ui_with_layout(
                                            vec2(active_w, row_h),
                                            Layout::centered_and_justified(
                                                egui::Direction::LeftToRight,
                                            ),
                                            |ui| {
                                                let cb_resp = ui.checkbox(active, "");
                                                focus_tracker.track(&cb_resp);
                                                if focus_tracker.is_newly_focused(&cb_resp)
                                                    || cb_resp.clicked()
                                                {
                                                    *selected = Some(idx);
                                                }
                                            },
                                        );
                                        let name_resp = ui.add(
                                            TextEdit::singleline(*name).desired_width(name_w),
                                        );
                                        focus_tracker.track(&name_resp);
                                        if focus_tracker.is_newly_focused(&name_resp)
                                            || name_resp.clicked()
                                        {
                                            *selected = Some(idx);
                                        }
                                        interaction.escape_blocked |=
                                            name_resp.has_focus() || name_resp.lost_focus();
                                        interaction.editing_settings |= name_resp.has_focus();
                                        interaction.owns_vertical_arrows |= name_resp.has_focus();

                                        let mut pat_edit =
                                            TextEdit::singleline(*pattern).desired_width(pattern_w);
                                        if err.is_some() {
                                            pat_edit = pat_edit.text_color(palette.status_error);
                                        }
                                        let pat_resp = ui.add(pat_edit);
                                        focus_tracker.track(&pat_resp);
                                        if focus_tracker.is_newly_focused(&pat_resp)
                                            || pat_resp.clicked()
                                        {
                                            *selected = Some(idx);
                                        }
                                        interaction.escape_blocked |=
                                            pat_resp.has_focus() || pat_resp.lost_focus();
                                        interaction.editing_settings |= pat_resp.has_focus();
                                        interaction.owns_vertical_arrows |= pat_resp.has_focus();
                                        if let Some(msg) = err.as_deref() {
                                            pat_resp.on_hover_text(msg);
                                        }
                                    });
                                    if let Some(msg) = err.as_deref() {
                                        ui.label(
                                            RichText::new(format!("Invalid regex: {msg}"))
                                                .small()
                                                .color(palette.status_error),
                                        );
                                    }
                                });
                            });
                        if scroll_to_selected && is_selected {
                            row_resp.response.scroll_to_me(None);
                        }
                        if row_resp.response.contains_pointer()
                            && ui.input(|i| i.pointer.primary_clicked())
                        {
                            *selected = Some(idx);
                        }
                    }
                });
        });
    interaction
}

fn show_filter_list_controls<T>(
    ui: &mut Ui,
    items: &mut Vec<T>,
    selected: &mut Option<usize>,
    make_new: impl FnOnce() -> T,
    reset: &mut bool,
    focus_tracker: &mut FocusTracker,
) -> bool {
    show_ordered_list_controls(
        ui,
        items,
        selected,
        "Add filter",
        "Remove selected filter",
        make_new,
        "Reset defaults",
        true,
        false,
        reset,
        focus_tracker,
    )
}

/// Renders `+`, `-`, `^`, `v`, and a right-aligned reset/clear button for ordered
/// rule tables, returning `true` when the selected row moved or was added so the
/// caller can scroll it into view.
#[allow(clippy::too_many_arguments)]
fn show_ordered_list_controls<T>(
    ui: &mut Ui,
    items: &mut Vec<T>,
    selected: &mut Option<usize>,
    add_tooltip: &str,
    remove_tooltip: &str,
    make_new: impl FnOnce() -> T,
    right_button_label: &str,
    right_button_enabled: bool,
    focus_add_on_right_click: bool,
    right_clicked: &mut bool,
    focus_tracker: &mut FocusTracker,
) -> bool {
    let mut selection_moved = false;
    ui.horizontal(|ui| {
        let add_resp = ui.button("+").on_hover_text(add_tooltip);
        focus_tracker.track(&add_resp);
        if add_resp.clicked() {
            items.push(make_new());
            *selected = Some(items.len() - 1);
            selection_moved = true;
        }
        let can_remove = selected.is_some_and(|i| i < items.len());
        let remove_resp = ui
            .add_enabled(can_remove, Button::new("-"))
            .on_hover_text(remove_tooltip);
        focus_tracker.track(&remove_resp);
        if remove_resp.clicked() {
            let was_focused = remove_resp.has_focus();
            if let Some(idx) = *selected {
                items.remove(idx);
                *selected = if items.is_empty() {
                    None
                } else {
                    Some(idx.min(items.len() - 1))
                };
                selection_moved = true;
            }
            if was_focused && items.is_empty() {
                add_resp.request_focus();
                ui.ctx().request_repaint();
            }
        }
        ui.separator();
        let can_up = selected.is_some_and(|i| i > 0 && i < items.len());
        let up_resp = ui
            .add_enabled(can_up, Button::new("^"))
            .on_hover_text("Move up");
        focus_tracker.track(&up_resp);
        let mut up_became_disabled = false;
        if up_resp.clicked() {
            let was_focused = up_resp.has_focus();
            if let Some(idx) = *selected {
                items.swap(idx, idx - 1);
                *selected = Some(idx - 1);
                selection_moved = true;
                up_became_disabled = was_focused && idx - 1 == 0;
            }
        }
        let can_down = selected.is_some_and(|i| i + 1 < items.len());
        let down_resp = ui
            .add_enabled(can_down, Button::new("v"))
            .on_hover_text("Move down");
        focus_tracker.track(&down_resp);
        if up_became_disabled {
            if items.len() > 1 {
                down_resp.request_focus();
            } else {
                add_resp.request_focus();
            }
            ui.ctx().request_repaint();
        }
        if down_resp.clicked() {
            let was_focused = down_resp.has_focus();
            if let Some(idx) = *selected {
                items.swap(idx, idx + 1);
                *selected = Some(idx + 1);
                selection_moved = true;
                if was_focused && idx + 2 >= items.len() {
                    if items.len() > 1 {
                        up_resp.request_focus();
                    } else {
                        add_resp.request_focus();
                    }
                    ui.ctx().request_repaint();
                }
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let right_resp = ui.add_enabled(right_button_enabled, Button::new(right_button_label));
            focus_tracker.track(&right_resp);
            if right_resp.clicked() {
                let was_focused = right_resp.has_focus();
                *right_clicked = true;
                if was_focused && focus_add_on_right_click {
                    add_resp.request_focus();
                    ui.ctx().request_repaint();
                }
            }
        });
    });
    selection_moved
}

#[allow(clippy::too_many_arguments)]
fn show_font_picker(
    ui: &mut Ui,
    spec: &FontSlotSpec,
    selected_family: &mut Option<String>,
    query_buf: &mut String,
    cursor: &mut usize,
    filter_cache: &mut FontFilterCache,
    scroll_state: &mut FontListScrollState,
    list_state: &FontListState<'_>,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let current = selected_family
        .clone()
        .unwrap_or_else(|| spec.default_label.into());
    let mut default_clicked_focused = false;
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let default_resp =
                ui.add_enabled(selected_family.is_some(), Button::new("Default"));
            focus_tracker.track(&default_resp);
            if default_resp.clicked() {
                default_clicked_focused = default_resp.has_focus();
                *selected_family = None;
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.label(RichText::new("Family").strong());
                ui.add(egui::Label::new(RichText::new(current).color(palette.muted)).truncate());
            });
        });
    });
    let filter_resp = ui.add(
        TextEdit::singleline(query_buf)
            .desired_width(f32::INFINITY)
            .hint_text(spec.hint_text),
    );
    if default_clicked_focused {
        filter_resp.request_focus();
        ui.ctx().request_repaint();
    }
    focus_tracker.track(&filter_resp);
    ui.add_space(4.0);

    filter_cache.refresh(
        list_state.fonts,
        list_state.catalog_generation,
        list_state.scanning,
        query_buf,
        spec.default_label,
    );

    let listbox_id = ui.id().with("settings_font_listbox");
    let jumped_from_filter = filter_resp.has_focus()
        && !filter_cache.visible_indices.is_empty()
        && ui.input_mut(|i| {
            crate::consume_exact_binding(i, &[(Modifiers::NONE, Key::ArrowDown, ())]).is_some()
        });
    if jumped_from_filter {
        ui.memory_mut(|m| m.request_focus(listbox_id));
        ui.ctx().request_repaint();
    }

    let listbox_focused = show_font_listbox(
        ui,
        listbox_id,
        spec.default_label,
        list_state.fonts.unwrap_or(&[]),
        filter_cache,
        selected_family,
        cursor,
        scroll_state,
        list_state.scanning,
        jumped_from_filter,
        palette,
        focus_tracker,
    );

    if let Some(err) = list_state.scan_error {
        ui.label(RichText::new(err).small().color(palette.status_error));
    }
    if let Some(err) = list_state.font_error {
        ui.label(RichText::new(err).small().color(palette.status_error));
    }
    SectionInteraction {
        escape_blocked: filter_resp.has_focus() || filter_resp.lost_focus(),
        editing_settings: false,
        owns_vertical_arrows: filter_resp.has_focus() || listbox_focused,
    }
}

/// Renders the virtualized scrollable font list as a single keyboard Tab stop supporting
/// `ArrowUp`/`ArrowDown`/`PageUp`/`PageDown`/`Home`/`End` and `Enter`/`Space`.
#[allow(clippy::too_many_arguments)]
fn show_font_listbox(
    ui: &mut Ui,
    listbox_id: Id,
    default_label: &str,
    fonts: &[SystemFont],
    filter_cache: &FontFilterCache,
    selected_family: &mut Option<String>,
    cursor: &mut usize,
    scroll_state: &mut FontListScrollState,
    scanning: bool,
    jumped_from_filter: bool,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> bool {
    const LIST_MAX_HEIGHT: f32 = 150.0;
    let visible = &filter_cache.visible_indices;
    let lowercase_families = &filter_cache.lowercase_families;
    let selected_lower = selected_family
        .as_deref()
        .filter(|s| !s.is_ascii())
        .map(str::to_lowercase);
    let selected_visible_idx = visible.iter().position(|&entry| {
        match (entry, selected_family.as_deref()) {
            (None, None) => true,
            (Some(font_idx), Some(sel)) => match selected_lower.as_deref() {
                None => lowercase_families[font_idx].eq_ignore_ascii_case(sel),
                Some(sel_lower) => lowercase_families[font_idx] == sel_lower,
            },
            _ => false,
        }
    });

    let mut scroll_to_cursor = false;
    let newly_focused_before =
        jumped_from_filter || focus_tracker.just_focused == Some(listbox_id);
    if newly_focused_before && !visible.is_empty() {
        *cursor = selected_visible_idx.unwrap_or(0);
        scroll_to_cursor = true;
    } else if !visible.is_empty() {
        *cursor = (*cursor).min(visible.len() - 1);
    } else {
        *cursor = 0;
    }

    let listbox_has_focus_before = ui.memory(|m| m.has_focus(listbox_id));
    if listbox_has_focus_before && !jumped_from_filter && !visible.is_empty() {
        let len = visible.len();
        const NONE: Modifiers = Modifiers::NONE;
        const NAV: &[(Modifiers, Key, i32)] = &[
            (NONE, Key::ArrowDown, 1),
            (NONE, Key::ArrowUp, -1),
            (NONE, Key::PageDown, 6),
            (NONE, Key::PageUp, -6),
            (NONE, Key::Home, i32::MIN),
            (NONE, Key::End, i32::MAX),
        ];
        if let Some(delta) = ui.input_mut(|i| crate::consume_exact_binding(i, NAV)) {
            let next = match delta {
                i32::MIN => 0,
                i32::MAX => len - 1,
                d if d > 0 => (*cursor + d as usize).min(len - 1),
                d => cursor.saturating_sub(d.unsigned_abs() as usize),
            };
            if next != *cursor {
                *cursor = next;
                scroll_to_cursor = true;
            }
        }
        const ACTIVATE: &[(Modifiers, Key, ())] = &[
            (NONE, Key::Enter, ()),
            (NONE, Key::Space, ()),
        ];
        if ui.input_mut(|i| crate::consume_exact_binding(i, ACTIVATE).is_some()) {
            *selected_family = visible[*cursor].map(|font_idx| fonts[font_idx].family.clone());
        }
    }

    let mut group_frame = egui::Frame::group(ui.style()).inner_margin(4.0);
    if listbox_has_focus_before {
        group_frame = group_frame.stroke(Stroke::new(1.5_f32, palette.accent_color()));
    }
    let any_popup_open = egui::Popup::is_any_open(ui.ctx());
    let mut clicked_idx = None;
    let group_resp = group_frame
        .show(ui, |ui| {
            let row_h = ui.spacing().interact_size.y;
            let row_stride = row_h + ui.spacing().item_spacing.y;
            let mut scroll_area = ScrollArea::vertical()
                .id_salt("settings_font_list")
                .max_height(LIST_MAX_HEIGHT)
                .auto_shrink([false, false]);
            if scroll_to_cursor && !visible.is_empty() {
                let viewport_h = if scroll_state.viewport_h > 0.0 {
                    scroll_state.viewport_h
                } else {
                    LIST_MAX_HEIGHT
                };
                if let Some(target_y) = crate::scroll_row_into_view(
                    *cursor,
                    scroll_state.offset_y,
                    viewport_h,
                    row_stride,
                ) {
                    scroll_area = scroll_area.vertical_scroll_offset(target_y);
                }
            }
            let mut render_row = |ui: &mut Ui, idx: usize, row_w: f32| {
                let entry = visible[idx];
                let label = entry.map_or(default_label, |i| fonts[i].family.as_str());
                if paint_font_listbox_row(
                    ui,
                    label,
                    row_w,
                    row_h,
                    selected_visible_idx == Some(idx),
                    listbox_has_focus_before && *cursor == idx,
                    any_popup_open,
                    palette,
                ) {
                    *selected_family = entry.map(|i| fonts[i].family.clone());
                    *cursor = idx;
                    clicked_idx = Some(idx);
                    ui.memory_mut(|m| m.request_focus(listbox_id));
                    ui.ctx().request_repaint();
                }
            };
            let scroll_out = if scanning || visible.is_empty() {
                scroll_area.show(ui, |ui| {
                    let row_w = ui.available_width().max(120.0);
                    for idx in 0..visible.len() {
                        render_row(ui, idx, row_w);
                    }
                    if scanning {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Scanning system fonts...").color(palette.muted),
                            );
                        });
                    } else if !filter_cache.query_lower.is_empty() {
                        ui.label(RichText::new("No matching fonts.").color(palette.muted));
                    }
                })
            } else {
                scroll_area.show_rows(ui, row_h, visible.len(), |ui, row_range| {
                    let row_w = ui.available_width().max(120.0);
                    for idx in row_range {
                        render_row(ui, idx, row_w);
                    }
                })
            };
            scroll_state.offset_y = scroll_out.state.offset.y;
            scroll_state.viewport_h = scroll_out.inner_rect.height().max(row_h);
        })
        .response;

    let listbox_resp = ui.interact(
        group_resp.rect,
        listbox_id,
        egui::Sense::focusable_noninteractive(),
    );
    if listbox_resp.gained_focus() && !newly_focused_before && clicked_idx.is_none() {
        *cursor = selected_visible_idx.unwrap_or(0);
        ui.ctx().request_repaint();
    }
    focus_tracker.track(&listbox_resp);
    listbox_resp.has_focus()
}

#[allow(clippy::too_many_arguments)]
fn paint_font_listbox_row(
    ui: &mut Ui,
    label: &str,
    row_w: f32,
    row_h: f32,
    is_selected: bool,
    is_cursor: bool,
    any_popup_open: bool,
    palette: &Palette,
) -> bool {
    let (rect, row_resp) = ui.allocate_exact_size(vec2(row_w, row_h), egui::Sense::hover());
    let visuals = ui.visuals();
    if is_selected {
        ui.painter()
            .rect_filled(rect, 2.0, visuals.selection.bg_fill);
    } else if is_cursor || row_resp.hovered() {
        ui.painter()
            .rect_filled(rect, 2.0, visuals.widgets.hovered.weak_bg_fill);
    }
    if is_cursor {
        ui.painter().rect_stroke(
            rect,
            2.0,
            Stroke::new(1.0_f32, palette.accent_color()),
            StrokeKind::Inside,
        );
    }
    let text_color = if is_selected {
        visuals.strong_text_color()
    } else {
        visuals.text_color()
    };
    ui.painter_at(rect.shrink2(vec2(6.0, 0.0))).text(
        egui::pos2(rect.left() + 6.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        TextStyle::Body.resolve(ui.style()),
        text_color,
    );
    !any_popup_open && row_resp.hovered() && ui.input(|i| i.pointer.primary_clicked())
}

fn show_theme_picker(
    ui: &mut Ui,
    selected: &mut ThemeId,
    text_gamma: &TextGammaSettings,
    swatch_cursor: &mut usize,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();
    ui.horizontal(|ui| {
        ui.label(RichText::new("Theme").strong());
        let items: Vec<ComboItem<'_>> = ThemeId::ALL
            .iter()
            .map(|id| ComboItem {
                label: id.label(),
                hover_text: None,
                separator_after: false,
            })
            .collect();
        let current_idx = ThemeId::ALL.iter().position(|&id| id == *selected);
        let combo = show_keyboard_combo_box(
            ui,
            "settings_theme_combo",
            selected.label(),
            current_idx,
            &items,
            200.0,
            None,
            false,
            focus_tracker,
        );
        if let Some(chosen) = combo.chosen {
            *selected = ThemeId::ALL[chosen];
            *swatch_cursor = chosen;
        }
        interaction = interaction.merge(combo.interaction);
    });
    ui.add_space(6.0);
    interaction.owns_vertical_arrows |=
        show_theme_swatch_grid(ui, selected, text_gamma, swatch_cursor, palette, focus_tracker);
    interaction
}

/// Renders the visual theme swatch cards as a single keyboard Tab stop
/// navigable with arrow keys / `Home` / `End` and activatable with `Enter` /
/// `Space`, while keeping every card directly clickable with the mouse.
fn show_theme_swatch_grid(
    ui: &mut Ui,
    selected: &mut ThemeId,
    text_gamma: &TextGammaSettings,
    swatch_cursor: &mut usize,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> bool {
    let grid_id = ui.id().with("settings_theme_swatches");
    let count = ThemeId::ALL.len();
    let newly_focused_before = focus_tracker.just_focused == Some(grid_id);
    if newly_focused_before {
        *swatch_cursor = ThemeId::ALL
            .iter()
            .position(|&id| id == *selected)
            .unwrap_or(0);
    } else {
        *swatch_cursor = (*swatch_cursor).min(count.saturating_sub(1));
    }

    let grid_has_focus_before = ui.memory(|m| m.has_focus(grid_id));
    let cols = ((ui.available_width() + ui.spacing().item_spacing.x)
        / (252.0 + ui.spacing().item_spacing.x))
        .floor()
        .max(1.0) as usize;
    if grid_has_focus_before && count > 0 {
        #[derive(Clone, Copy)]
        enum GridNav {
            Left,
            Right,
            Up,
            Down,
            Home,
            End,
        }
        const NONE: Modifiers = Modifiers::NONE;
        const NAV: &[(Modifiers, Key, GridNav)] = &[
            (NONE, Key::ArrowLeft, GridNav::Left),
            (NONE, Key::ArrowRight, GridNav::Right),
            (NONE, Key::ArrowUp, GridNav::Up),
            (NONE, Key::ArrowDown, GridNav::Down),
            (NONE, Key::Home, GridNav::Home),
            (NONE, Key::End, GridNav::End),
        ];
        if let Some(nav) = ui.input_mut(|i| crate::consume_exact_binding(i, NAV)) {
            *swatch_cursor = match nav {
                GridNav::Left => (*swatch_cursor + count - 1) % count,
                GridNav::Right => (*swatch_cursor + 1) % count,
                GridNav::Up => swatch_cursor.saturating_sub(cols),
                GridNav::Down => {
                    if *swatch_cursor + cols < count {
                        *swatch_cursor + cols
                    } else {
                        *swatch_cursor
                    }
                }
                GridNav::Home => 0,
                GridNav::End => count - 1,
            };
        }
        const ACTIVATE: &[(Modifiers, Key, ())] = &[
            (NONE, Key::Enter, ()),
            (NONE, Key::Space, ()),
        ];
        if ui.input_mut(|i| crate::consume_exact_binding(i, ACTIVATE).is_some()) {
            *selected = ThemeId::ALL[*swatch_cursor];
        }
    }

    let any_popup_open = egui::Popup::is_any_open(ui.ctx());
    let grid_resp = ui
        .horizontal_wrapped(|ui| {
            for (idx, &id) in ThemeId::ALL.iter().enumerate() {
                let p = Palette::for_theme(id)
                    .with_text_color_gamma(text_gamma.color_gamma(id.is_dark()));
                let is_selected = *selected == id;
                let is_cursor = grid_has_focus_before && *swatch_cursor == idx;
                let (rect, resp) =
                    ui.allocate_exact_size(vec2(252.0, 26.0), egui::Sense::hover());
                let painter = ui.painter();
                painter.rect_filled(rect, 3.0, p.editor_bg);
                let border = if is_selected {
                    Stroke::new(2.0_f32, p.accent_color())
                } else if resp.hovered() {
                    Stroke::new(1.5_f32, palette.accent_color())
                } else {
                    Stroke::new(1.0_f32, p.gutter_border)
                };
                painter.rect_stroke(rect, 3.0, border, StrokeKind::Inside);
                if is_cursor {
                    painter.rect_stroke(
                        rect.expand(1.5),
                        4.0,
                        Stroke::new(2.0_f32, palette.cursor),
                        StrokeKind::Outside,
                    );
                }
                for (i, kind) in [
                    ChunkVisual::Insert,
                    ChunkVisual::Replace,
                    ChunkVisual::Delete,
                    ChunkVisual::Moved,
                    ChunkVisual::Conflict,
                ]
                .into_iter()
                .enumerate()
                {
                    let x = rect.right() - 8.0 - (4 - i) as f32 * 6.0;
                    let dot = egui::Rect::from_min_size(
                        egui::pos2(x, rect.top() + 5.0),
                        vec2(4.0, 16.0),
                    );
                    painter.rect_filled(dot, 1.0, p.map_color(kind));
                }
                let text_clip = egui::Rect::from_min_max(
                    rect.min,
                    egui::pos2(rect.right() - 38.0, rect.max.y),
                );
                ui.painter_at(text_clip).text(
                    egui::pos2(rect.left() + 8.0, rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    id.label(),
                    FontId::proportional(11.5),
                    p.editor_text,
                );
                if !any_popup_open && resp.hovered() && ui.input(|i| i.pointer.primary_clicked()) {
                    *selected = id;
                    *swatch_cursor = idx;
                }
            }
        })
        .response;

    let swatch_focus_resp = ui.interact(
        grid_resp.rect,
        grid_id,
        egui::Sense::focusable_noninteractive(),
    );
    if swatch_focus_resp.gained_focus() && !newly_focused_before {
        *swatch_cursor = ThemeId::ALL
            .iter()
            .position(|&id| id == *selected)
            .unwrap_or(0);
        ui.ctx().request_repaint();
    }
    focus_tracker.track(&swatch_focus_resp);
    swatch_focus_resp.has_focus()
}

fn show_diff_color_strength_picker(
    ui: &mut Ui,
    selected: &mut DiffColorStrength,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Diff colors").strong());
        for &strength in DiffColorStrength::ALL {
            let resp = ui
                .selectable_value(selected, strength, strength.label())
                .on_hover_text(strength.description());
            focus_tracker.track(&resp);
        }
        let preview_palette = palette.clone().with_diff_color_strength(*selected);
        ui.add_space(6.0);
        for kind in [
            ChunkVisual::Insert,
            ChunkVisual::Replace,
            ChunkVisual::Delete,
            ChunkVisual::Moved,
            ChunkVisual::Conflict,
        ] {
            let (rect, _) = ui.allocate_exact_size(vec2(18.0, 16.0), egui::Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 2.0, preview_palette.editor_bg);
            painter.rect_filled(rect, 2.0, preview_palette.line_bg(kind, false));
            painter.rect_stroke(
                rect,
                2.0,
                Stroke::new(1.0_f32, preview_palette.gutter_border),
                StrokeKind::Inside,
            );
        }
    });
}

const TEXT_COLOR_GAMMA_LABEL: &str = "Text color gamma";
const FONT_COVERAGE_GAMMA_LABEL: &str = "Font coverage gamma";
const WHEEL_SCROLL_SPEED_LABEL: &str = "Wheel scroll speed";

fn ui_slider_label_width(ui: &Ui) -> f32 {
    let body_font = TextStyle::Body.resolve(ui.style());
    let text_color = ui.visuals().strong_text_color();
    ui.fonts_mut(|f| {
        [
            TEXT_COLOR_GAMMA_LABEL,
            FONT_COVERAGE_GAMMA_LABEL,
            WHEEL_SCROLL_SPEED_LABEL,
        ]
        .into_iter()
        .map(|label| {
            f.layout_no_wrap(label.to_owned(), body_font.clone(), text_color)
                .size()
                .x
        })
        .fold(0.0_f32, f32::max)
        .ceil()
            + 6.0
    })
}

fn show_text_gamma_controls(
    ui: &mut Ui,
    theme: ThemeId,
    text_gamma: &mut TextGammaSettings,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let dark = theme.is_dark();
    let label_w = ui_slider_label_width(ui);

    // Scope slider/DragValue IDs by theme polarity so an in-progress DragValue
    // edit buffer for Light themes cannot carry into Dark themes on theme switch.
    let mut interaction = SectionInteraction::default();
    ui.push_id(("settings_text_gamma", dark), |ui| {
        interaction = interaction.merge(show_labeled_slider_row(
            ui,
            LabeledSliderSpec {
                label: TEXT_COLOR_GAMMA_LABEL,
                tooltip: "Applies c^(1/gamma) to text colors only, leaving backgrounds untouched (< 1.0 darkens, > 1.0 brightens). Saved separately for Light and Dark themes.",
                label_w,
                range: MIN_TEXT_COLOR_GAMMA..=MAX_TEXT_COLOR_GAMMA,
                step_by: Some(0.05),
                suffix: "",
                default_value: DEFAULT_TEXT_COLOR_GAMMA,
            },
            text_gamma.color_gamma_mut(dark),
            focus_tracker,
        ));
        interaction = interaction.merge(show_labeled_slider_row(
            ui,
            LabeledSliderSpec {
                label: FONT_COVERAGE_GAMMA_LABEL,
                tooltip: "Applies coverage^gamma to glyph anti-aliasing alpha without changing backgrounds or hues (< 1.0 heavier strokes, > 1.0 thinner strokes). Saved separately for Light and Dark themes.",
                label_w,
                range: MIN_FONT_COVERAGE_GAMMA..=MAX_FONT_COVERAGE_GAMMA,
                step_by: Some(0.05),
                suffix: "",
                default_value: DEFAULT_FONT_COVERAGE_GAMMA,
            },
            text_gamma.font_coverage_gamma_mut(dark),
            focus_tracker,
        ));
    });
    interaction
}

fn show_wheel_scroll_speed_control(
    ui: &mut Ui,
    wheel_scroll_speed: &mut f32,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    show_labeled_slider_row(
        ui,
        LabeledSliderSpec {
            label: WHEEL_SCROLL_SPEED_LABEL,
            tooltip: "Multiplier applied to mouse wheel scrolling across all views (1x to 10x).",
            label_w: ui_slider_label_width(ui),
            range: MIN_WHEEL_SCROLL_SPEED..=MAX_WHEEL_SCROLL_SPEED,
            step_by: Some(0.5),
            suffix: "x",
            default_value: DEFAULT_WHEEL_SCROLL_SPEED,
        },
        wheel_scroll_speed,
        focus_tracker,
    )
}

struct LabeledSliderSpec<'a> {
    label: &'a str,
    tooltip: &'a str,
    label_w: f32,
    range: std::ops::RangeInclusive<f32>,
    step_by: Option<f64>,
    suffix: &'a str,
    default_value: f32,
}

fn show_labeled_slider_row(
    ui: &mut Ui,
    spec: LabeledSliderSpec<'_>,
    value: &mut f32,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            vec2(spec.label_w, ui.spacing().interact_size.y),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.label(RichText::new(spec.label).strong())
                    .on_hover_text(spec.tooltip);
            },
        );
        ui.spacing_mut().slider_width = (ui.available_width() - 150.0).clamp(70.0, 220.0);
        let (slider_id, slider_interaction) = show_slider_with_drag_value(
            ui,
            value,
            spec.range,
            spec.step_by,
            spec.suffix,
            false,
            focus_tracker,
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let reset_resp = ui.add_enabled(
                (*value - spec.default_value).abs() > 1e-4,
                Button::new("Reset"),
            );
            focus_tracker.track(&reset_resp);
            if reset_resp.clicked() {
                let was_focused = reset_resp.has_focus();
                *value = spec.default_value;
                if was_focused {
                    ui.memory_mut(|m| m.request_focus(slider_id));
                    ui.ctx().request_repaint();
                }
            }
        });
        slider_interaction
    })
    .inner
}

fn show_vertical_tabs_checkbox(
    ui: &mut Ui,
    position: &mut TabBarPosition,
    focus_tracker: &mut FocusTracker,
) {
    let mut vertical = position.is_vertical();
    let resp = ui.checkbox(&mut vertical, "Show tabs vertically");
    if resp.changed() {
        *position = if vertical {
            TabBarPosition::Left
        } else {
            TabBarPosition::Top
        };
    }
    focus_tracker.track(&resp);
}

fn show_font_size_row(
    ui: &mut Ui,
    font_size: &mut f32,
    default_size: f32,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let mut reset_clicked_focused = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new("Font size").strong());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let reset_resp = ui.add_enabled(
                (*font_size - default_size).abs() > f32::EPSILON,
                Button::new("Reset"),
            );
            focus_tracker.track(&reset_resp);
            if reset_resp.clicked() {
                reset_clicked_focused = reset_resp.has_focus();
                *font_size = default_size;
            }
        });
    });
    // Place the slider on its own row so its left anchor stays fixed while dragging
    // the live UI font size instead of shifting as the label text resizes.
    ui.horizontal(|ui| {
        ui.spacing_mut().slider_width = (ui.available_width() - 96.0).clamp(120.0, 260.0);
        show_slider_with_drag_value(
            ui,
            font_size,
            MIN_FONT_SIZE..=MAX_FONT_SIZE,
            Some(0.5),
            " pt",
            reset_clicked_focused,
            focus_tracker,
        )
        .1
    })
    .inner
}

/// Renders an `egui::Slider` paired with a separate `egui::DragValue` so both
/// the slider handle and the numeric entry box are explicitly registered in the
/// Settings dialog's keyboard focus order and defer persistence while active.
fn show_slider_with_drag_value<Num: egui::emath::Numeric>(
    ui: &mut Ui,
    value: &mut Num,
    range: std::ops::RangeInclusive<Num>,
    step_by: Option<f64>,
    suffix: &str,
    request_slider_focus: bool,
    focus_tracker: &mut FocusTracker,
) -> (Id, SectionInteraction) {
    let mut slider = Slider::new(value, range.clone()).show_value(false);
    if let Some(step) = step_by {
        slider = slider.step_by(step);
    }
    let slider_resp = ui.add(slider);
    if request_slider_focus {
        slider_resp.request_focus();
        ui.ctx().request_repaint();
    }
    focus_tracker.track(&slider_resp);

    let mut drag = egui::DragValue::new(value)
        .range(range.clone())
        .update_while_editing(false);
    if let Some(step) = step_by {
        drag = drag.speed(step);
    }
    if !suffix.is_empty() {
        drag = drag.suffix(suffix);
    }
    let drag_resp = ui.add(drag);
    // When pre-`begin_pass` Tab/Shift+Tab moved focus off this `DragValue`,
    // `egui`'s `lost_focus()` is suppressed; commit any buffered edit text now.
    if focus_tracker.take_leaving_focus(drag_resp.id) {
        let buffered = ui
            .ctx()
            .data_mut(|d| d.remove_temp::<String>(drag_resp.id));
        if let Some(raw_text) = buffered {
            let trimmed = raw_text.trim();
            let without_suffix = if !suffix.is_empty() {
                trimmed
                    .strip_suffix(suffix)
                    .or_else(|| trimmed.strip_suffix(suffix.trim()))
                    .unwrap_or(trimmed)
                    .trim()
            } else {
                trimmed
            };
            if let Ok(parsed) = without_suffix.parse::<f64>() {
                if parsed.is_finite() {
                    let clamped = parsed.clamp(range.start().to_f64(), range.end().to_f64());
                    *value = Num::from_f64(clamped);
                    ui.ctx().request_repaint();
                }
            }
        }
    }
    focus_tracker.track(&drag_resp);

    let has_focus = slider_resp.has_focus() || drag_resp.has_focus();
    let lost_focus = slider_resp.lost_focus() || drag_resp.lost_focus();
    let dragged = slider_resp.dragged() || drag_resp.dragged();
    (
        slider_resp.id,
        SectionInteraction {
            escape_blocked: has_focus || lost_focus,
            editing_settings: dragged || has_focus,
            owns_vertical_arrows: has_focus,
        },
    )
}

/// Clears any stale transient `DragValue` edit buffer on `target_id` before a
/// pre-`begin_pass` focus transfer so newly focused `DragValue`s render their
/// current value rather than cached text from an earlier edit.
fn cleanup_widget_focus_target(ctx: &egui::Context, target_id: Id) {
    ctx.data_mut(|d| {
        d.remove::<String>(target_id);
    });
}

/// Renders the Settings tab header row as a single keyboard Tab stop (the active
/// tab), supporting `ArrowLeft`/`ArrowRight`/`Home`/`End` when focused while
/// keeping every inactive tab directly clickable with the mouse.
fn show_settings_tab_strip(
    ui: &mut Ui,
    active_tab: &mut SettingsTab,
    request_focus: bool,
    palette: &Palette,
    focus_tracker: &mut FocusTracker,
) -> bool {
    let active_tab_id = Id::new(SETTINGS_ACTIVE_TAB_ID);
    let mut tab_changed = false;

    if ui.memory(|m| m.has_focus(active_tab_id)) {
        #[derive(Clone, Copy)]
        enum TabNav {
            Prev,
            Next,
            First,
            Last,
        }
        const NONE: Modifiers = Modifiers::NONE;
        const NAV: &[(Modifiers, Key, TabNav)] = &[
            (NONE, Key::ArrowLeft, TabNav::Prev),
            (NONE, Key::ArrowRight, TabNav::Next),
            (NONE, Key::Home, TabNav::First),
            (NONE, Key::End, TabNav::Last),
        ];
        if let Some(nav) = ui.input_mut(|i| crate::consume_exact_binding(i, NAV)) {
            let next = match nav {
                TabNav::Prev => active_tab.step(-1),
                TabNav::Next => active_tab.step(1),
                TabNav::First => SettingsTab::ALL[0],
                TabNav::Last => *SettingsTab::ALL.last().unwrap(),
            };
            if next != *active_tab {
                *active_tab = next;
                tab_changed = true;
            }
        }
    }

    let any_popup_open = egui::Popup::is_any_open(ui.ctx());
    let mut clicked_tab = None;
    ui.horizontal_wrapped(|ui| {
        let padding = ui.spacing().button_padding;
        let min_h = ui.spacing().interact_size.y;
        let font_id = TextStyle::Button.resolve(ui.style());
        for &tab in SettingsTab::ALL {
            let is_active = *active_tab == tab;
            let text_galley = ui.painter().layout_no_wrap(
                tab.label().to_owned(),
                font_id.clone(),
                ui.visuals().text_color(),
            );
            let desired = vec2(
                text_galley.size().x + padding.x * 2.0,
                (text_galley.size().y + padding.y * 2.0).max(min_h),
            );
            let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
            let resp = if is_active {
                let r = ui.interact(rect, active_tab_id, egui::Sense::click());
                if request_focus {
                    r.request_focus();
                }
                focus_tracker.track(&r);
                r
            } else {
                ui.interact(
                    rect,
                    ui.id().with(("settings_tab", tab as u8)),
                    egui::Sense::hover(),
                )
            };

            let visuals = ui.visuals();
            let radius = visuals.widgets.inactive.corner_radius;
            let text_color = if is_active {
                ui.painter()
                    .rect_filled(rect, radius, visuals.selection.bg_fill);
                let stroke = if resp.has_focus() {
                    Stroke::new(1.5_f32, palette.accent_color())
                } else if resp.hovered() {
                    visuals.widgets.hovered.bg_stroke
                } else {
                    visuals.selection.stroke
                };
                ui.painter()
                    .rect_stroke(rect, radius, stroke, StrokeKind::Inside);
                visuals.selection.stroke.color
            } else if resp.hovered() {
                ui.painter()
                    .rect_filled(rect, radius, visuals.widgets.hovered.weak_bg_fill);
                ui.painter().rect_stroke(
                    rect,
                    radius,
                    visuals.widgets.hovered.bg_stroke,
                    StrokeKind::Inside,
                );
                visuals.widgets.hovered.text_color()
            } else {
                visuals.widgets.inactive.text_color()
            };
            let galley =
                ui.painter()
                    .layout_no_wrap(tab.label().to_owned(), font_id.clone(), text_color);
            let text_pos = egui::pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            );
            ui.painter().galley(text_pos, galley, text_color);

            if !is_active
                && !any_popup_open
                && resp.hovered()
                && ui.input(|i| i.pointer.primary_clicked())
            {
                clicked_tab = Some(tab);
            }
        }
    });
    if let Some(tab) = clicked_tab {
        *active_tab = tab;
        tab_changed = true;
        ui.ctx().request_repaint();
    }
    tab_changed
}

/// Handles vertical keyboard scrolling (`ArrowUp`/`ArrowDown`/`PageUp`/`PageDown`/
/// `Home`/`End`) on the active Settings body `ScrollArea` when no popup or
/// arrow-owning control (such as a `TextEdit`, `Slider`, `ComboBox`, or listbox)
/// has focus.
fn poll_body_keyboard_scroll(
    ctx: &egui::Context,
    metrics: BodyScrollMetrics,
) -> Option<f32> {
    let max_scroll = (metrics.content_h - metrics.viewport_h).max(0.0);
    if max_scroll <= 0.5 {
        return None;
    }
    #[derive(Clone, Copy)]
    enum ScrollKey {
        LineUp,
        LineDown,
        PageUp,
        PageDown,
        Home,
        End,
    }
    const NONE: Modifiers = Modifiers::NONE;
    const BINDINGS: &[(Modifiers, Key, ScrollKey)] = &[
        (NONE, Key::ArrowUp, ScrollKey::LineUp),
        (NONE, Key::ArrowDown, ScrollKey::LineDown),
        (NONE, Key::PageUp, ScrollKey::PageUp),
        (NONE, Key::PageDown, ScrollKey::PageDown),
        (NONE, Key::Home, ScrollKey::Home),
        (NONE, Key::End, ScrollKey::End),
    ];
    let key = ctx.input_mut(|i| crate::consume_exact_binding(i, BINDINGS))?;
    let page = (metrics.viewport_h * 0.85).max(48.0);
    let line = 48.0;
    let next = match key {
        ScrollKey::LineUp => (metrics.offset_y - line).max(0.0),
        ScrollKey::LineDown => (metrics.offset_y + line).min(max_scroll),
        ScrollKey::PageUp => (metrics.offset_y - page).max(0.0),
        ScrollKey::PageDown => (metrics.offset_y + page).min(max_scroll),
        ScrollKey::Home => 0.0,
        ScrollKey::End => max_scroll,
    };
    if (next - metrics.offset_y).abs() > 0.25 {
        Some(next)
    } else {
        None
    }
}

/// Renders a single-line filter input followed in LTR Tab order by an optional
/// right-aligned `"Clear"` button that returns focus to the input when activated
/// via keyboard.
fn show_filter_query_bar(
    ui: &mut Ui,
    query_buf: &mut String,
    hint_text: &str,
    focus_tracker: &mut FocusTracker,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();
    ui.horizontal(|ui| {
        let show_clear = !query_buf.is_empty();
        let clear_w = if show_clear {
            let font_id = TextStyle::Button.resolve(ui.style());
            let text_w = ui
                .fonts_mut(|f| {
                    f.layout_no_wrap("Clear".to_owned(), font_id, ui.visuals().text_color())
                        .size()
                        .x
                })
                .ceil();
            text_w + ui.spacing().button_padding.x * 2.0 + ui.spacing().item_spacing.x + 2.0
        } else {
            0.0
        };
        let input_w = (ui.available_width() - clear_w).max(120.0);
        let resp = ui.add(
            TextEdit::singleline(query_buf)
                .desired_width(input_w)
                .hint_text(hint_text),
        );
        focus_tracker.track(&resp);
        interaction.escape_blocked |= resp.has_focus() || resp.lost_focus();
        interaction.owns_vertical_arrows |= resp.has_focus();
        if show_clear {
            let clear_resp = ui.button("Clear");
            focus_tracker.track(&clear_resp);
            if clear_resp.clicked() {
                let was_focused = clear_resp.has_focus();
                query_buf.clear();
                if was_focused {
                    resp.request_focus();
                    ui.ctx().request_repaint();
                }
            }
        }
    });
    interaction
}

struct ComboItem<'a> {
    label: &'a str,
    hover_text: Option<&'a str>,
    separator_after: bool,
}

struct ComboBoxOutcome {
    response: egui::Response,
    chosen: Option<usize>,
    interaction: SectionInteraction,
}

#[derive(Clone, Default)]
struct KeyboardComboState {
    owner_combo_id: Option<Id>,
    button_id: Option<Id>,
    highlighted: Option<usize>,
    scroll_to_highlighted: bool,
}

fn clear_combo_kb_state(ctx: &egui::Context) {
    ctx.data_mut(|d| d.remove::<KeyboardComboState>(Id::new(SETTINGS_COMBO_STATE_ID)));
}

/// Handles keyboard navigation, type-ahead prefix search, confirmation, and
/// `Escape` dismissal for an already-open Settings `ComboBox` popup.
fn handle_open_combo_keyboard(
    ui: &Ui,
    ctx: &egui::Context,
    items: &[ComboItem<'_>],
    kb: &mut KeyboardComboState,
) -> (Option<usize>, bool) {
    let count = items.len();
    if ui.input_mut(crate::escape_shortcut_pressed) {
        let restore_id = kb.button_id;
        egui::Popup::close_all(ctx);
        if let Some(bid) = restore_id {
            ctx.memory_mut(|m| m.request_focus(bid));
        }
        clear_combo_kb_state(ctx);
        ctx.request_repaint();
        return (None, true);
    }

    const NONE: Modifiers = Modifiers::NONE;
    const SHIFT: Modifiers = Modifiers::SHIFT;
    const ACTIVATE: &[(Modifiers, Key, ())] = &[
        (NONE, Key::Enter, ()),
        (NONE, Key::Space, ()),
    ];
    if ui.input_mut(|i| crate::consume_exact_binding(i, ACTIVATE).is_some()) {
        let chosen = kb.highlighted.filter(|&idx| idx < count);
        let restore_id = kb.button_id;
        egui::Popup::close_all(ctx);
        if let Some(bid) = restore_id {
            ctx.memory_mut(|m| m.request_focus(bid));
        }
        clear_combo_kb_state(ctx);
        ctx.request_repaint();
        return (chosen, true);
    }

    if count == 0 {
        return (None, false);
    }

    #[derive(Clone, Copy)]
    enum ComboNav {
        Next,
        Prev,
        PageDown,
        PageUp,
        First,
        Last,
        NoOp,
    }
    const NAV: &[(Modifiers, Key, ComboNav)] = &[
        (NONE, Key::ArrowDown, ComboNav::Next),
        (NONE, Key::Tab, ComboNav::Next),
        (NONE, Key::ArrowUp, ComboNav::Prev),
        (SHIFT, Key::Tab, ComboNav::Prev),
        (NONE, Key::PageDown, ComboNav::PageDown),
        (NONE, Key::PageUp, ComboNav::PageUp),
        (NONE, Key::Home, ComboNav::First),
        (NONE, Key::End, ComboNav::Last),
        (NONE, Key::ArrowLeft, ComboNav::NoOp),
        (NONE, Key::ArrowRight, ComboNav::NoOp),
    ];
    if let Some(nav) = ui.input_mut(|i| crate::consume_exact_binding(i, NAV)) {
        let next = match nav {
            ComboNav::Next => kb.highlighted.map_or(0, |i| (i + 1) % count),
            ComboNav::Prev => kb.highlighted.map_or(count - 1, |i| (i + count - 1) % count),
            ComboNav::PageDown => kb.highlighted.map_or(0, |i| (i + 8).min(count - 1)),
            ComboNav::PageUp => kb.highlighted.map_or(0, |i| i.saturating_sub(8)),
            ComboNav::First => 0,
            ComboNav::Last => count - 1,
            ComboNav::NoOp => kb.highlighted.unwrap_or(0).min(count - 1),
        };
        if kb.highlighted != Some(next) {
            kb.highlighted = Some(next);
            kb.scroll_to_highlighted = true;
        }
        return (None, false);
    }

    let mut typed: Option<String> = None;
    ui.input_mut(|i| {
        i.events.retain(|ev| {
            if typed.is_none() {
                if let egui::Event::Text(text) = ev {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        typed = Some(trimmed.to_lowercase());
                        return false;
                    }
                }
            }
            true
        });
    });
    if let Some(prefix) = typed {
        let start = kb.highlighted.map_or(0, |i| (i + 1) % count);
        for offset in 0..count {
            let idx = (start + offset) % count;
            if items[idx].label.to_lowercase().starts_with(&prefix) {
                kb.highlighted = Some(idx);
                kb.scroll_to_highlighted = true;
                break;
            }
        }
    }
    (None, false)
}

fn render_combo_popup_items(
    ui: &mut Ui,
    items: &[ComboItem<'_>],
    selected_idx: Option<usize>,
    kb: &mut KeyboardComboState,
    pointer_moved: bool,
) -> Option<usize> {
    let mut chosen = None;
    for (idx, item) in items.iter().enumerate() {
        let is_selected = selected_idx == Some(idx);
        let is_highlighted = kb.highlighted == Some(idx);
        // Reserve a painter slot behind the selectable label so keyboard focus
        // highlights paint behind wrapped text without double-drawing text.
        let bg_idx = ui.painter().add(egui::Shape::Noop);
        let mut item_resp = ui.selectable_label(is_selected, item.label);
        if let Some(tip) = item.hover_text {
            item_resp = item_resp.on_hover_text(tip);
        }
        if is_highlighted {
            let hovered = ui.visuals().widgets.hovered;
            if !is_selected {
                ui.painter().set(
                    bg_idx,
                    egui::Shape::rect_filled(item_resp.rect, 2.0, hovered.weak_bg_fill),
                );
            }
            ui.painter().rect_stroke(
                item_resp.rect,
                2.0,
                hovered.bg_stroke,
                StrokeKind::Inside,
            );
        }
        if kb.scroll_to_highlighted && is_highlighted {
            item_resp.scroll_to_me(None);
        }
        if pointer_moved && item_resp.hovered() {
            kb.highlighted = Some(idx);
        }
        if item_resp.clicked() {
            chosen = Some(idx);
        }
        if item.separator_after {
            ui.separator();
        }
    }
    kb.scroll_to_highlighted = false;
    chosen
}

fn handle_closed_combo_step(
    ui: &Ui,
    selected_idx: Option<usize>,
    item_count: usize,
) -> Option<usize> {
    const NONE: Modifiers = Modifiers::NONE;
    const STEP: &[(Modifiers, Key, i32)] = &[
        (NONE, Key::ArrowDown, 1),
        (NONE, Key::ArrowUp, -1),
    ];
    let step = ui.input_mut(|i| crate::consume_exact_binding(i, STEP))?;
    let next = match (selected_idx, step) {
        (Some(cur), 1) => (cur + 1).min(item_count - 1),
        (Some(cur), -1) => cur.saturating_sub(1),
        (None, _) => 0,
        (Some(cur), _) => cur,
    };
    (selected_idx != Some(next)).then_some(next)
}

#[allow(clippy::too_many_arguments)]
fn show_keyboard_combo_box(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    selected_text: impl Into<egui::WidgetText>,
    selected_idx: Option<usize>,
    items: &[ComboItem<'_>],
    width: f32,
    max_height: Option<f32>,
    truncate: bool,
    focus_tracker: &mut FocusTracker,
) -> ComboBoxOutcome {
    let ctx = ui.ctx().clone();
    let kb_state_id = Id::new(SETTINGS_COMBO_STATE_ID);
    let combo_id = ui.make_persistent_id(&id_salt);
    let mut kb = ctx.data_mut(|d| {
        d.get_temp::<KeyboardComboState>(kb_state_id)
            .unwrap_or_default()
    });
    let any_popup_open = egui::Popup::is_any_open(&ctx);
    if !any_popup_open && kb.owner_combo_id == Some(combo_id) {
        kb = KeyboardComboState::default();
        ctx.data_mut(|d| d.remove::<KeyboardComboState>(kb_state_id));
    }

    let is_this_open = any_popup_open && kb.owner_combo_id == Some(combo_id);
    let (mut chosen, closed_by_kb) = if is_this_open {
        handle_open_combo_keyboard(ui, &ctx, items, &mut kb)
    } else {
        (None, false)
    };

    let pointer_moved = ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO);
    let mut popup_rendered = false;
    let mut combo = ComboBox::from_id_salt(id_salt)
        .selected_text(selected_text)
        .width(width);
    if let Some(h) = max_height {
        combo = combo.height(h);
    }
    if truncate {
        combo = combo.truncate();
    }

    let inner = combo.show_ui(ui, |ui| {
        popup_rendered = true;
        if !is_this_open {
            kb.owner_combo_id = Some(combo_id);
            kb.highlighted = selected_idx
                .filter(|&i| i < items.len())
                .or_else(|| (!items.is_empty()).then_some(0));
            kb.scroll_to_highlighted = true;
        }
        if let Some(idx) = render_combo_popup_items(ui, items, selected_idx, &mut kb, pointer_moved)
        {
            chosen = Some(idx);
        }
    });

    let resp = inner.response;
    focus_tracker.track(&resp);

    // Check whether the popup is still open after `combo.show_ui`: clicking an
    // item or clicking outside closes it during `show_ui`, so we must not leave
    // `COMBO_POPUP_LOCK_FILTER` installed on a closed ComboBox button.
    let popup_still_open = popup_rendered && egui::Popup::is_any_open(&ctx);
    if popup_still_open {
        kb.owner_combo_id = Some(combo_id);
        kb.button_id = Some(resp.id);
        ctx.data_mut(|d| d.insert_temp(kb_state_id, kb));
        ctx.memory_mut(|m| {
            if m.focused() != Some(resp.id) {
                m.request_focus(resp.id);
            }
            m.set_focus_lock_filter(resp.id, COMBO_POPUP_LOCK_FILTER);
        });
        if !is_this_open {
            ctx.request_repaint();
        }
    } else if popup_rendered || (is_this_open && !closed_by_kb) {
        clear_combo_kb_state(&ctx);
    } else if !any_popup_open && !closed_by_kb && resp.has_focus() && !items.is_empty() {
        if let Some(next) = handle_closed_combo_step(ui, selected_idx, items.len()) {
            chosen = Some(next);
        }
    }

    let interaction = SectionInteraction {
        escape_blocked: closed_by_kb || popup_still_open,
        editing_settings: false,
        owns_vertical_arrows: resp.has_focus() || popup_still_open,
    };
    ComboBoxOutcome {
        response: resp,
        chosen,
        interaction,
    }
}

fn show_editor_preview(
    ui: &mut Ui,
    font_size: f32,
    show_line_numbers: bool,
    wrap_lines: bool,
    wrap_to_window: bool,
    wrap_width: usize,
    palette: &Palette,
) {
    let font_id = FontId::monospace(font_size);
    let rows = [
        ("1", "fn diff(a: &str, b: &str) {", None),
        ("2", "    let mode = Algorithm::Histogram;", Some(ChunkVisual::Replace)),
        ("3", "    emit_added_chunk();", Some(ChunkVisual::Insert)),
        ("4", "    drop_removed_chunk();", Some(ChunkVisual::Delete)),
        ("5", "    moved_helper_block();", Some(ChunkVisual::Moved)),
        ("6", "    resolve_conflict();", Some(ChunkVisual::Conflict)),
    ];
    egui::Frame::NONE
        .fill(palette.editor_bg)
        .stroke(Stroke::new(1.0_f32, palette.gutter_border))
        .corner_radius(3.0)
        .inner_margin(4.0)
        .show(ui, |ui| {
            let width = ui.available_width();
            let row_h = editor_row_height(ui, &font_id);
            let gutter_w = if show_line_numbers {
                (ui.fonts_mut(|f| f.glyph_width(&font_id, '5')) + 14.0).ceil()
            } else {
                0.0
            };
            let effective_wrap = if wrap_lines {
                if wrap_to_window {
                    let char_w = ui.fonts_mut(|f| f.glyph_width(&font_id, 'M').max(4.0));
                    Some(((width - gutter_w - 12.0) / char_w).floor().max(1.0) as usize)
                } else {
                    Some(wrap_width)
                }
            } else {
                None
            };
            for (num, text, visual) in rows {
                let segments: Vec<&str> = match effective_wrap {
                    Some(w) if w > 0 => split_preview_chunks(text, w),
                    _ => vec![text],
                };
                for (seg_idx, seg) in segments.into_iter().enumerate() {
                    let (rect, _) = ui.allocate_exact_size(vec2(width, row_h), egui::Sense::hover());
                    let painter = ui.painter_at(rect);
                    if let Some(kind) = visual {
                        painter.rect_filled(rect, 0.0, palette.line_bg(kind, false));
                    }
                    let text_x = if show_line_numbers {
                        let gutter_r = egui::Rect::from_min_size(rect.min, vec2(gutter_w, row_h));
                        painter.rect_filled(gutter_r, 0.0, palette.gutter_bg);
                        if seg_idx == 0 {
                            painter.text(
                                egui::pos2(gutter_r.right() - 6.0, rect.center().y),
                                egui::Align2::RIGHT_CENTER,
                                num,
                                font_id.clone(),
                                palette.gutter_text,
                            );
                        }
                        gutter_r.right() + 6.0
                    } else {
                        rect.left() + 6.0
                    };
                    painter.text(
                        egui::pos2(text_x, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        seg,
                        font_id.clone(),
                        palette.editor_text,
                    );
                }
            }
        });
}

fn split_preview_chunks(text: &str, width: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut count = 0usize;
    for (idx, _) in text.char_indices() {
        if count == width {
            chunks.push(&text[start..idx]);
            start = idx;
            count = 0;
        }
        count += 1;
    }
    chunks.push(&text[start..]);
    chunks
}

fn show_tree_preview(ui: &mut Ui, font_size: f32, palette: &Palette) {
    let metrics = tree_font_metrics(ui, font_size);
    let arrow_w = tree_arrow_width(ui, &metrics.primary);
    let rows = [
        (0usize, true, "src/", "", palette.status_modified),
        (1, false, "app.rs", "31.4 KiB", palette.status_modified),
        (1, false, "fonts.rs", "10.2 KiB", palette.status_added),
    ];
    egui::Frame::NONE
        .fill(palette.editor_bg)
        .stroke(Stroke::new(1.0_f32, palette.gutter_border))
        .corner_radius(3.0)
        .inner_margin(4.0)
        .show(ui, |ui| {
            let width = ui.available_width();
            let text_color = ui.visuals().text_color();
            for (depth, is_dir, name, size_text, color) in rows {
                let (rect, _) =
                    ui.allocate_exact_size(vec2(width, metrics.row_height), egui::Sense::hover());
                let size_w = if size_text.is_empty() {
                    0.0
                } else {
                    let galley = ui.painter().layout_no_wrap(
                        size_text.to_owned(),
                        metrics.mono_small.clone(),
                        palette.muted,
                    );
                    let w = galley.size().x;
                    ui.painter_at(rect).galley(
                        egui::pos2(rect.right() - 6.0 - w, rect.center().y - galley.size().y * 0.5),
                        galley,
                        palette.muted,
                    );
                    w + 14.0
                };
                let left_clip = egui::Rect::from_min_max(
                    rect.min,
                    egui::pos2((rect.right() - size_w).max(rect.left()), rect.max.y),
                );
                let painter = ui.painter_at(left_clip);
                let x = rect.left() + depth as f32 * arrow_w + 6.0;
                if is_dir {
                    painter.text(
                        egui::pos2(x + arrow_w * 0.5, rect.center().y),
                        egui::Align2::CENTER_CENTER,
                        "v",
                        metrics.primary.clone(),
                        text_color,
                    );
                }
                painter.text(
                    egui::pos2(x + arrow_w + 4.0, rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    name,
                    metrics.primary.clone(),
                    color,
                );
            }
        });
}

fn show_ui_preview(ui: &mut Ui, palette: &Palette) {
    egui::Frame::NONE
        .fill(palette.gutter_bg)
        .stroke(Stroke::new(1.0_f32, palette.gutter_border))
        .corner_radius(3.0)
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Heading sample").heading());
            ui.label("Toolbar buttons, menus, tabs, and dialogs update immediately.");
            ui.label(RichText::new("Secondary caption and status text").small().color(palette.muted));
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_dialog_defers_filter_apply_and_persist_while_filter_text_is_focused() {
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::FileFilters,
            ..SettingsDialog::default()
        };

        let mut update_manager = UpdateManager::default();
        // Initial pass: no TextEdit focused -> nothing deferred.
        let mut status = SettingsDialogStatus::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert!(!status.defer_persist);
        assert!(!status.defer_file_filters);
        assert!(!status.defer_text_filters);

        // Focus a file-filter text field by pressing Tab until an input gains focus.
        let mut focused_input = false;
        for _ in 0..20 {
            let tab_input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let _ = ctx.run(tab_input, |ctx| {
                status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
            });
            if status.defer_file_filters && status.defer_persist {
                focused_input = true;
                break;
            }
        }
        assert!(
            focused_input,
            "expected focusing a file-filter text field to set defer_file_filters and defer_persist"
        );
        assert!(!status.defer_text_filters);

        // Pressing Enter blurs the singleline TextEdit, clearing deferral so edits apply & persist once.
        let enter_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(enter_input, |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert!(!status.defer_persist);
        assert!(!status.defer_file_filters);
    }

    #[test]
    fn shortcuts_tab_lists_non_empty_entries_and_renders_with_filter() {
        assert!(!SHORTCUT_SECTIONS.is_empty());
        let mut all_keys = Vec::new();
        for section in SHORTCUT_SECTIONS {
            assert!(!section.title.is_empty());
            assert!(!section.entries.is_empty());
            for entry in section.entries {
                assert!(!entry.keys.trim().is_empty());
                assert!(!entry.action.trim().is_empty());
                all_keys.push(entry.keys);
            }
        }
        assert!(all_keys.contains(&"Alt+X"));
        assert!(all_keys.contains(&"Alt+Enter"));
        assert!(all_keys.contains(&"F11"));
        assert!(all_keys.contains(&"Ctrl+Tab"));
        assert!(all_keys.contains(&"Shift+Ctrl+Tab"));
        assert!(all_keys.contains(&"Shift+Enter"));
        assert!(all_keys.contains(&"Ctrl+F"));
        assert!(all_keys.contains(&"Ctrl+0"));
        assert!(all_keys.contains(&"Ctrl+1..Ctrl+9 (Launcher)"));

        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::Shortcuts,
            ..SettingsDialog::default()
        };

        let mut update_manager = UpdateManager::default();
        let mut status = SettingsDialogStatus::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert!(!status.defer_persist);

        dialog.shortcut_query = "maximize".into();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert!(!status.defer_persist);
    }

    #[test]
    fn shortcut_rows_contain_wrapped_text_without_overlap_across_font_sizes() {
        for ui_size in [DEFAULT_UI_FONT_SIZE, 22.0_f32] {
            let ctx = egui::Context::default();
            crate::fonts::apply_ui_font_size(&ctx, ui_size);
            let palette = Palette::for_theme(ThemeId::Light);
            let entries = SHORTCUT_SECTIONS[0].entries;
            let mut rows = Vec::new();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    vec2(540.0, 1200.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let avail_w = ui.available_width().max(320.0);
                    let inner_w = (avail_w - 12.0).max(300.0);
                    let key_col_w = (inner_w * 0.42).clamp(160.0, 230.0);
                    let action_col_w = (inner_w - key_col_w - SHORTCUT_COL_GAP).max(120.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (idx, entry) in entries.iter().enumerate() {
                        rows.push(show_shortcut_row(
                            ui,
                            entry,
                            idx % 2 == 1,
                            key_col_w,
                            action_col_w,
                            &palette,
                        ));
                    }
                });
            });

            assert_eq!(rows.len(), entries.len());
            let expected_action_x = rows[0].2.left();
            for (idx, &(row_rect, key_rect, action_rect)) in rows.iter().enumerate() {
                assert!(
                    key_rect.top() >= row_rect.top() - 0.5
                        && key_rect.bottom() <= row_rect.bottom() + 0.5,
                    "ui_size={ui_size} row {idx}: key label {key_rect:?} escaped row {row_rect:?}"
                );
                assert!(
                    action_rect.top() >= row_rect.top() - 0.5
                        && action_rect.bottom() <= row_rect.bottom() + 0.5,
                    "ui_size={ui_size} row {idx}: action label {action_rect:?} escaped row {row_rect:?}"
                );
                assert!(
                    (action_rect.left() - expected_action_x).abs() <= 1.0,
                    "ui_size={ui_size} row {idx}: misaligned action column {} vs {}",
                    action_rect.left(),
                    expected_action_x
                );
                if idx > 0 {
                    let prev_bottom = rows[idx - 1].0.bottom();
                    assert!(
                        row_rect.top() >= prev_bottom - 0.5,
                        "ui_size={ui_size} row {idx} overlapped previous row: prev_bottom={prev_bottom}, top={}",
                        row_rect.top()
                    );
                }
            }
        }
    }

    #[test]
    fn about_tab_renders_package_metadata_and_wraps_within_bounds() {
        assert_eq!(env!("CARGO_PKG_NAME"), "contra");
        assert!(!env!("CARGO_PKG_VERSION").trim().is_empty());
        assert!(!env!("CARGO_PKG_DESCRIPTION").trim().is_empty());
        assert!(!env!("CARGO_PKG_LICENSE").trim().is_empty());
        assert!(!env!("CARGO_PKG_REPOSITORY").trim().is_empty());
        assert!(!ABOUT_CREDITS.is_empty());
        for &(name, summary) in ABOUT_CREDITS {
            assert!(!name.trim().is_empty());
            assert!(!summary.trim().is_empty());
        }

        let long_config_path =
            "/home/example-user/.config/some-very-long-xdg-directory-name/contra/settings.json";
        for width in [380.0_f32, 540.0_f32] {
            for ui_size in [DEFAULT_UI_FONT_SIZE, 22.0_f32, 32.0_f32] {
                let ctx = egui::Context::default();
                ThemeId::Light.apply_to_ctx(&ctx);
                crate::fonts::apply_ui_font_size(&ctx, ui_size);
                let palette = Palette::for_theme(ThemeId::Light);
                assert_eq!(
                    ctx.style().visuals.hyperlink_color,
                    palette.status_modified
                );

                // Verify SettingsDialog renders the About tab without deferring persistence.
                let mut settings = Settings::default();
                let font_catalog = FontCatalogState::default();
                let mut dialog = SettingsDialog {
                    open: true,
                    active_tab: SettingsTab::About,
                    config_path_label: long_config_path.into(),
                    ..SettingsDialog::default()
                };
                let mut update_manager = UpdateManager::default();
                update_manager.set_check_state_for_test(UpdateCheckState::LocalNewer {
                    current_commit: "bb9ff961234567890abcdef1234567890abcdef1".into(),
                    remote_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                    current_dirty: false,
                });
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        vec2(width + 60.0, 1400.0),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(input.clone(), |ctx| {
                    let _ = dialog.show(
                        ctx,
                        &mut settings,
                        &palette,
                        &font_catalog,
                        &mut update_manager,
                    );
                });
                update_manager.set_check_state_for_test(UpdateCheckState::UpdateAvailable {
                    current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                    remote_commit: "ff3a86d1234567890abcdef1234567890abcdef1".into(),
                    current_dirty: false,
                });
                let mut status = SettingsDialogStatus::default();
                let _ = ctx.run(input.clone(), |ctx| {
                    status = dialog.show(
                        ctx,
                        &mut settings,
                        &palette,
                        &font_catalog,
                        &mut update_manager,
                    );
                });
                assert!(!status.defer_persist);
                assert!(!status.defer_file_filters);
                assert!(!status.defer_text_filters);

                // Verify every metadata and credit row stays inside the constrained panel width
                // and never overlaps vertically, even with a long path and 32 pt UI text.
                let mut panel_rect = egui::Rect::NOTHING;
                let mut rows = Vec::new();
                let panel_input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        vec2(width, 2000.0),
                    )),
                    ..Default::default()
                };
                let out = ctx.run(panel_input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        panel_rect = ui.max_rect();
                        rows = show_about_tab(
                            ui,
                            long_config_path,
                            &mut settings.check_for_updates,
                            &mut update_manager,
                            &palette,
                        );
                    });
                });
                let app_icon_id = crate::icon::ui_texture(&ctx)
                    .expect("app icon texture should be cached on About tab")
                    .id();
                let icon_rect = crate::icon::find_texture_bounds(&out.shapes, app_icon_id)
                    .expect("About tab should paint the embedded app icon");
                assert!(
                    icon_rect.left() >= panel_rect.left() - 0.5
                        && icon_rect.right() <= panel_rect.right() + 1.0,
                    "width={width} ui_size={ui_size}: icon overflowed panel: {icon_rect:?} vs {panel_rect:?}"
                );
                assert!(
                    (icon_rect.width() - 48.0).abs() <= 1.0
                        && (icon_rect.height() - 48.0).abs() <= 1.0,
                    "width={width} ui_size={ui_size}: unexpected icon size: {icon_rect:?}"
                );
                fn check_shapes(
                    shape: &egui::epaint::Shape,
                    width: f32,
                    ui_size: f32,
                    panel_rect: egui::Rect,
                    icon_rect: egui::Rect,
                ) {
                    if let egui::epaint::Shape::Vec(nested) = shape {
                        for child in nested {
                            check_shapes(child, width, ui_size, panel_rect, icon_rect);
                        }
                        return;
                    }
                    let bounds = shape.visual_bounding_rect();
                    if bounds.is_positive() {
                        assert!(
                            bounds.right() <= width + 1.0,
                            "width={width} ui_size={ui_size}: shape overflowed window width {width}: {bounds:?}"
                        );
                        if matches!(shape, egui::epaint::Shape::Text(_)) {
                            assert!(
                                bounds.right() <= panel_rect.right() + 1.0,
                                "width={width} ui_size={ui_size}: text overflowed panel right {}: {bounds:?}",
                                panel_rect.right()
                            );
                            if bounds.top() < icon_rect.bottom() - 0.5
                                && bounds.bottom() > icon_rect.top() + 0.5
                            {
                                assert!(
                                    bounds.left() >= icon_rect.right() - 0.5,
                                    "width={width} ui_size={ui_size}: header text overlapped icon: text={bounds:?} vs icon={icon_rect:?}"
                                );
                            }
                        }
                    }
                }
                for clipped in &out.shapes {
                    check_shapes(&clipped.shape, width, ui_size, panel_rect, icon_rect);
                }
                assert_eq!(rows.len(), 6 + ABOUT_CREDITS.len());
                for (idx, &(row_rect, left_rect, right_rect)) in rows.iter().enumerate() {
                    assert!(
                        left_rect.right() <= panel_rect.right() + 1.0
                            && right_rect.right() <= panel_rect.right() + 1.0,
                        "width={width} ui_size={ui_size} row {idx}: overflowed panel right {}: left={left_rect:?}, right={right_rect:?}",
                        panel_rect.right()
                    );
                    assert!(
                        left_rect.right() <= right_rect.left() + 0.5,
                        "width={width} ui_size={ui_size} row {idx}: left col overlapped right col: left={left_rect:?}, right={right_rect:?}"
                    );
                    if idx > 0 {
                        let prev_bottom = rows[idx - 1].0.bottom();
                        assert!(
                            row_rect.top() >= prev_bottom - 0.5,
                            "width={width} ui_size={ui_size} row {idx}: overlapped previous row: prev_bottom={prev_bottom}, top={}",
                            row_rect.top()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn supported_filetypes_tab_filters_entries_and_renders_without_overlap() {
        let entries = supported_filetypes();
        let rust = entries.iter().find(|e| e.name == "Rust").expect("Rust entry");
        assert!(filetype_matches_query(rust, ""));
        assert!(filetype_matches_query(rust, "rust"));
        assert!(filetype_matches_query(rust, ".rs"));
        assert!(filetype_matches_query(rust, "*.RS"));
        assert!(!filetype_matches_query(rust, "*.py"));

        for ui_size in [DEFAULT_UI_FONT_SIZE, 22.0_f32] {
            let ctx = egui::Context::default();
            crate::fonts::apply_ui_font_size(&ctx, ui_size);
            let palette = Palette::for_theme(ThemeId::Light);
            let sample = &entries[..entries.len().min(12)];
            let mut rows = Vec::new();
            let mut panel_rect = egui::Rect::NOTHING;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    vec2(540.0, 1400.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    panel_rect = ui.max_rect();
                    let avail_w = ui.available_width().max(320.0);
                    let inner_w = (avail_w - 12.0).max(300.0);
                    let name_col_w = (inner_w * 0.38).clamp(130.0, 210.0);
                    let ext_col_w = (inner_w - name_col_w - SHORTCUT_COL_GAP).max(120.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (idx, entry) in sample.iter().enumerate() {
                        rows.push(show_filetype_row(
                            ui,
                            entry,
                            idx % 2 == 1,
                            name_col_w,
                            ext_col_w,
                            &palette,
                        ));
                    }
                });
            });
            assert_eq!(rows.len(), sample.len());
            for (idx, &(row_rect, name_rect, ext_rect)) in rows.iter().enumerate() {
                assert!(
                    name_rect.right() <= ext_rect.left() + 0.5,
                    "ui_size={ui_size} row {idx}: name overlapped ext: {name_rect:?} vs {ext_rect:?}"
                );
                assert!(
                    ext_rect.right() <= panel_rect.right() + 1.0,
                    "ui_size={ui_size} row {idx}: ext overflowed panel right {}",
                    panel_rect.right()
                );
                if idx > 0 {
                    let prev_bottom = rows[idx - 1].0.bottom();
                    assert!(
                        row_rect.top() >= prev_bottom - 0.5,
                        "ui_size={ui_size} row {idx}: overlapped previous row"
                    );
                }
            }
        }
    }

    #[test]
    fn supported_filetypes_tab_defers_apply_while_mapping_pattern_is_focused() {
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        settings.filetype_mappings.push(FiletypeMappingRule {
            active: true,
            pattern: "*.bp".into(),
            syntax: "Python".into(),
        });
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::SupportedFiletypes,
            selected_filetype_mapping: Some(0),
            ..SettingsDialog::default()
        };

        let mut update_manager = UpdateManager::default();
        let mut status = SettingsDialogStatus::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert!(!status.defer_persist);
        assert!(!status.defer_filetype_mappings);

        let mut focused = false;
        for _ in 0..20 {
            let tab_input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let _ = ctx.run(tab_input, |ctx| {
                status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
            });
            if status.defer_filetype_mappings && status.defer_persist {
                focused = true;
                break;
            }
        }
        assert!(
            focused,
            "expected focusing custom filetype pattern input to set defer_filetype_mappings and defer_persist"
        );

        let enter_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(enter_input, |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert!(!status.defer_persist);
        assert!(!status.defer_filetype_mappings);

        // Unknown and empty syntax names render error cues cleanly without closing on Escape while focused.
        settings.filetype_mappings.push(FiletypeMappingRule {
            active: true,
            pattern: "*.weird".into(),
            syntax: "NotALanguage".into(),
        });
        settings.filetype_mappings.push(FiletypeMappingRule {
            active: true,
            pattern: "*.blank".into(),
            syntax: String::new(),
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert!(dialog.open);

        // Re-focus a text input and press Escape: the input blurs, and the Settings window stays open.
        for _ in 0..20 {
            let tab_input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let _ = ctx.run(tab_input, |ctx| {
                status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
            });
            if status.defer_filetype_mappings {
                break;
            }
        }
        assert!(status.defer_filetype_mappings);
        let esc_input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(esc_input, |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert!(
            dialog.open,
            "Escape while editing a filetype mapping pattern must blur the input instead of closing Settings"
        );
    }

    #[test]
    fn repo_frequently_modified_dirs_tab_supports_add_edit_delete_reorder_and_reset() {
        assert_eq!(SettingsTab::RepoFrequentlyModifiedDirs.label(), "Repo");
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        assert_eq!(
            settings.repo_frequently_modified_dirs,
            vec!["frameworks/base", "frameworks/native", "cts", "build"]
        );
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::RepoFrequentlyModifiedDirs,
            ..SettingsDialog::default()
        };
        let mut update_manager = UpdateManager::default();

        let mut run = |dialog: &mut SettingsDialog,
                       settings: &mut Settings,
                       events: Vec<egui::Event>|
         -> SettingsDialogStatus {
            let mut raw = egui::RawInput {
                events,
                ..Default::default()
            };
            dialog.preprocess_raw_input(&ctx, &mut raw);
            let mut status = SettingsDialogStatus::default();
            let _ = ctx.run(raw, |ctx| {
                status = dialog.show(ctx, settings, &palette, &font_catalog, &mut update_manager);
            });
            status
        };

        // Initial render does not defer persistence.
        let status = run(&mut dialog, &mut settings, vec![]);
        assert!(!status.defer_persist);

        // Focus ring on this tab with 4 rows:
        // ActiveTab, row0..row3 (4 edits), '+', '-', 'v' (up is disabled for row 0), Reset, Close.
        // Tab twice: ActiveTab -> row0 (first inline editbox).
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Tab, Modifiers::NONE)]);
        let status = run(&mut dialog, &mut settings, vec![key_evt(Key::Tab, Modifiers::NONE)]);
        assert!(
            status.defer_persist,
            "focusing a directory editbox should defer persistence while editing"
        );
        // Edit row 0 inline and verify Escape blurs the editbox without closing Settings.
        let _ = run(&mut dialog, &mut settings, vec![egui::Event::Text("/packages".into())]);
        assert_eq!(settings.repo_frequently_modified_dirs[0], "frameworks/base/packages");
        let status = run(&mut dialog, &mut settings, vec![key_evt(Key::Escape, Modifiers::NONE)]);
        assert!(dialog.open);
        assert!(!status.defer_persist);

        // Tab to '+' (row0..row3 + '+') and press Space to add a new row; it focuses the new row.
        // Focus order from blurred -> ActiveTab (1), row0 (2), row1 (3), row2 (4), row3 (5), '+' (6).
        for _ in 0..6 {
            let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Tab, Modifiers::NONE)]);
        }
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Space, Modifiers::NONE)]);
        assert_eq!(settings.repo_frequently_modified_dirs.len(), 5);
        assert_eq!(settings.repo_frequently_modified_dirs[4], "");
        // Next frame delivers focus to the newly added row's inline editbox.
        let status = run(&mut dialog, &mut settings, vec![]);
        assert!(status.defer_persist);
        let _ = run(&mut dialog, &mut settings, vec![egui::Event::Text("art".into())]);
        assert_eq!(settings.repo_frequently_modified_dirs[4], "art");

        // Tab from row4 -> '+' -> '-' and press Space to delete the selected row ("art").
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Tab, Modifiers::NONE)]);
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Tab, Modifiers::NONE)]);
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Space, Modifiers::NONE)]);
        assert_eq!(
            settings.repo_frequently_modified_dirs,
            vec!["frameworks/base/packages", "frameworks/native", "cts", "build"]
        );
        assert_eq!(dialog.selected_repo_frequently_modified_dir, Some(3));

        // Tab from '-' -> '^' (enabled for row 3) and press Space to move "build" up.
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Tab, Modifiers::NONE)]);
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Space, Modifiers::NONE)]);
        assert_eq!(
            settings.repo_frequently_modified_dirs,
            vec!["frameworks/base/packages", "frameworks/native", "build", "cts"]
        );
        assert_eq!(dialog.selected_repo_frequently_modified_dir, Some(2));

        // Tab from '^' -> 'v' and press Space to move "build" back down.
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Tab, Modifiers::NONE)]);
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Space, Modifiers::NONE)]);
        assert_eq!(
            settings.repo_frequently_modified_dirs,
            vec!["frameworks/base/packages", "frameworks/native", "cts", "build"]
        );
        assert_eq!(dialog.selected_repo_frequently_modified_dir, Some(3));

        // After 'v' becomes disabled at the bottom, focus falls back to '^';
        // Tab from '^' -> 'Reset defaults' and press Space to restore defaults.
        let _ = run(&mut dialog, &mut settings, vec![]);
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Tab, Modifiers::NONE)]);
        let _ = run(&mut dialog, &mut settings, vec![key_evt(Key::Space, Modifiers::NONE)]);
        assert_eq!(
            settings.repo_frequently_modified_dirs,
            default_repo_frequently_modified_dirs()
        );

        // Invalid path (`..`) renders cleanly without panicking or closing the dialog.
        settings.repo_frequently_modified_dirs = vec!["../invalid".into()];
        let _ = run(&mut dialog, &mut settings, vec![]);
        assert!(dialog.open);

        // Emptying the list renders the empty placeholder cleanly and clears selection.
        settings.repo_frequently_modified_dirs.clear();
        let _ = run(&mut dialog, &mut settings, vec![]);
        assert_eq!(dialog.selected_repo_frequently_modified_dir, None);
        assert!(dialog.open);
    }

    fn key_evt(key: Key, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn run_dialog(
        ctx: &egui::Context,
        dialog: &mut SettingsDialog,
        settings: &mut Settings,
        palette: &Palette,
        font_catalog: &FontCatalogState,
        events: Vec<egui::Event>,
    ) -> SettingsDialogStatus {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(800.0, 620.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        dialog.preprocess_raw_input(ctx, &mut raw);
        let mut update_manager = UpdateManager::default();
        let mut status = SettingsDialogStatus::default();
        let _ = ctx.run(raw, |ctx| {
            status = dialog.show(ctx, settings, palette, font_catalog, &mut update_manager);
        });
        status
    }

    #[test]
    fn settings_keyboard_combo_box_navigation_type_ahead_confirm_and_cancel() {
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::Ui,
            ..SettingsDialog::default()
        };

        // Settle initial frame, then Tab to ActiveTab -> Tab to Theme ComboBox.
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        assert_eq!(ctx.memory(|m| m.focused()), Some(Id::new(SETTINGS_ACTIVE_TAB_ID)));

        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        let theme_combo_id = ctx.memory(|m| m.focused()).expect("Theme ComboBox should be focused");
        assert_ne!(theme_combo_id, Id::new(SETTINGS_ACTIVE_TAB_ID));

        // While closed and focused, ArrowDown / ArrowUp step themes directly.
        assert_eq!(settings.theme, ThemeId::Dark);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::ArrowDown, Modifiers::NONE)],
        );
        assert_eq!(settings.theme, ThemeId::Light);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::ArrowUp, Modifiers::NONE)],
        );
        assert_eq!(settings.theme, ThemeId::Dark);

        // Space opens the Theme popup, ArrowDown moves highlight, Enter confirms and keeps focus on the ComboBox.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Space, Modifiers::NONE)],
        );
        assert!(egui::Popup::is_any_open(&ctx));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::End, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Enter, Modifiers::NONE)],
        );
        assert_eq!(settings.theme, *ThemeId::ALL.last().unwrap());
        assert!(!egui::Popup::is_any_open(&ctx));
        assert_eq!(ctx.memory(|m| m.focused()), Some(theme_combo_id));

        // Re-open with Enter, navigate, and press Escape: theme stays unchanged, popup closes,
        // Settings remains open, and focus stays on the Theme ComboBox.
        let before_cancel = settings.theme;
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Enter, Modifiers::NONE)],
        );
        assert!(egui::Popup::is_any_open(&ctx));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Home, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Escape, Modifiers::NONE)],
        );
        assert!(dialog.open);
        assert!(!egui::Popup::is_any_open(&ctx));
        assert_eq!(settings.theme, before_cancel);
        assert_eq!(ctx.memory(|m| m.focused()), Some(theme_combo_id));

        // Test Syntax ComboBox type-ahead on Supported filetypes tab.
        settings.filetype_mappings.push(FiletypeMappingRule {
            active: true,
            pattern: "*.rsx".into(),
            syntax: PLAIN_TEXT_SYNTAX_NAME.into(),
        });
        dialog.active_tab = SettingsTab::SupportedFiletypes;
        ctx.memory_mut(|m| m.surrender_focus(theme_combo_id));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        // Tab order: ActiveTab -> Active checkbox -> Pattern TextEdit -> Syntax ComboBox.
        for _ in 0..4 {
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![key_evt(Key::Tab, Modifiers::NONE)],
            );
        }
        assert_eq!(dialog.selected_filetype_mapping, Some(0));
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Space, Modifiers::NONE)],
        );
        assert!(egui::Popup::is_any_open(&ctx));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![egui::Event::Text("rust".into())],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Enter, Modifiers::NONE)],
        );
        assert_eq!(settings.filetype_mappings[0].syntax, "Rust");
        assert!(!egui::Popup::is_any_open(&ctx));
    }

    #[test]
    fn settings_ui_tab_theme_swatches_font_listbox_and_slider_keyboard_operation() {
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let palette = Palette::dark();
        let mock_fonts: Vec<SystemFont> = (0..25)
            .map(|i| SystemFont {
                family: format!("TestMono {i:02}"),
                path: std::path::PathBuf::from(format!("/fake/font_{i:02}.ttf")),
                index: 0,
            })
            .collect();
        let font_catalog = FontCatalogState::from_catalog(crate::fonts::FontCatalog {
            monospace: mock_fonts.clone(),
            all: mock_fonts,
        });
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::Ui,
            ..SettingsDialog::default()
        };
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);

        // Walk the entire UI tab from ActiveTab to Close and verify it completes in < 30 Tabs
        // despite 25 system fonts (proving the font listbox and theme swatches are single Tab stops).
        let mut visited = Vec::new();
        for _ in 0..30 {
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![key_evt(Key::Tab, Modifiers::NONE)],
            );
            let focused = ctx.memory(|m| m.focused()).expect("Tab must focus a Settings control");
            visited.push(focused);
            if visited.len() > 1 && focused == Id::new(SETTINGS_ACTIVE_TAB_ID) {
                break;
            }
        }
        assert_eq!(
            visited.first().copied(),
            Some(Id::new(SETTINGS_ACTIVE_TAB_ID)),
            "first Tab must land on ActiveTab"
        );
        assert_eq!(
            visited.last().copied(),
            Some(Id::new(SETTINGS_ACTIVE_TAB_ID)),
            "Tab must wrap cleanly from Close back to ActiveTab within < 30 stops (visited={})",
            visited.len()
        );
        assert!(
            visited.len() <= 24,
            "25 system fonts must not create 25 Tab stops; got {} stops",
            visited.len()
        );
        assert_eq!(
            visited[visited.len() - 2],
            dialog.close_btn_id.unwrap(),
            "Close button must immediately precede wrap back to ActiveTab"
        );

        // Theme swatch grid (stop index 2): ArrowRight + Enter selects Light theme.
        let swatch_id = visited[2];
        ctx.memory_mut(|m| m.request_focus(swatch_id));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::ArrowRight, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Enter, Modifiers::NONE)],
        );
        assert_eq!(settings.theme, ThemeId::Light);

        // Font filter TextEdit -> ArrowDown jumps into Font listbox -> End + Enter selects last font.
        // Locate filter input by tabbing from ActiveTab until font filter accepts text.
        ctx.memory_mut(|m| m.request_focus(Id::new(SETTINGS_ACTIVE_TAB_ID)));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        let mut found_font_filter = false;
        for _ in 0..20 {
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![key_evt(Key::Tab, Modifiers::NONE)],
            );
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![egui::Event::Text("TestMono".into())],
            );
            if !dialog.font_queries[FontSlot::Editor.index()].is_empty() {
                found_font_filter = true;
                break;
            }
        }
        assert!(found_font_filter, "Tab must reach font filter TextEdit");
        dialog.font_queries[FontSlot::Editor.index()].clear();
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);

        // ArrowDown from font filter focuses the font listbox.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::ArrowDown, Modifiers::NONE)],
        );
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::End, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Enter, Modifiers::NONE)],
        );
        assert_eq!(settings.font_family.as_deref(), Some("TestMono 24"));

        // Tab from font listbox reaches Font size Slider; ArrowRight increases font size.
        let size_before = settings.font_size;
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::ArrowRight, Modifiers::NONE)],
        );
        assert!(
            settings.font_size > size_before,
            "ArrowRight on focused Font size Slider must increase font_size ({} -> {})",
            size_before,
            settings.font_size
        );
    }

    #[test]
    fn settings_tabs_filters_clear_and_body_scroll_keyboard_operation() {
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::Ui,
            ..SettingsDialog::default()
        };
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);

        // Focus ActiveTab and switch tabs with ArrowRight / ArrowLeft / End / Home.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::ArrowRight, Modifiers::NONE)],
        );
        assert_eq!(dialog.active_tab(), SettingsTab::Editor);
        assert_eq!(ctx.memory(|m| m.focused()), Some(Id::new(SETTINGS_ACTIVE_TAB_ID)));

        // First Tab on Editor focuses "Show line numbers" checkbox; Space toggles it.
        let line_nums_before = settings.show_line_numbers;
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Space, Modifiers::NONE)],
        );
        assert_eq!(settings.show_line_numbers, !line_nums_before);

        // Ctrl+Tab switches Editor -> FileFilters; Tab onto row 1 Active checkbox selects row 1.
        let ctrl = Modifiers::CTRL.plus(Modifiers::COMMAND);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, ctrl)],
        );
        assert_eq!(dialog.active_tab(), SettingsTab::FileFilters);
        assert_eq!(dialog.selected_file_filter, Some(0));
        // Tab 4 times from ActiveTab: row0(cb, name, pat) -> row1(cb).
        for _ in 0..4 {
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![key_evt(Key::Tab, Modifiers::NONE)],
            );
        }
        assert_eq!(
            dialog.selected_file_filter,
            Some(1),
            "focusing row 1's Active checkbox via Tab must select row 1"
        );

        // Switch to Shortcuts tab: verify LTR Clear button returns focus to filter TextEdit
        // and PageDown scrolls the body when filter TextEdit is not focused.
        dialog.active_tab = SettingsTab::Shortcuts;
        dialog.shortcut_query = "zoom".into();
        ctx.memory_mut(|m| m.request_focus(Id::new(SETTINGS_ACTIVE_TAB_ID)));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        // Tab 1 -> filter TextEdit; Tab 2 -> Clear button.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        let filter_id = ctx.memory(|m| m.focused()).unwrap();
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        let clear_id = ctx.memory(|m| m.focused()).unwrap();
        assert_ne!(clear_id, filter_id);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Space, Modifiers::NONE)],
        );
        assert!(dialog.shortcut_query.is_empty());
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(filter_id),
            "activating Clear via keyboard must return focus to the filter input"
        );

        // Move focus back to ActiveTab and press PageDown to scroll the Shortcuts list.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::SHIFT)],
        );
        assert_eq!(ctx.memory(|m| m.focused()), Some(Id::new(SETTINGS_ACTIVE_TAB_ID)));
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::PageDown, Modifiers::NONE)],
        );
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        assert!(
            dialog.body_scroll_metrics[SettingsTab::Shortcuts.index()].offset_y > 10.0,
            "PageDown must scroll the Shortcuts tab body when filter input is not focused"
        );
    }

    #[test]
    fn settings_review_regressions_drag_value_combo_click_dismiss_and_ordered_handoff() {
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::Ui,
            ..SettingsDialog::default()
        };
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);

        // 1. DragValue Tab round-trip: typing into DragValue then tabbing out and resetting
        // font_size must not leave a stale String buffer cached under the DragValue's Id.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::SHIFT)],
        );
        // One Shift+Tab from ActiveTab lands on Close; one more Shift+Tab lands on Font size DragValue.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::SHIFT)],
        );
        let drag_id = ctx.memory(|m| m.focused()).expect("DragValue should be focused");
        ctx.data_mut(|d| d.insert_temp(drag_id, "22".to_owned()));
        // Tab away from DragValue clears its cached String buffer.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        assert!(
            ctx.data(|d| d.get_temp::<String>(drag_id)).is_none(),
            "Tabbing out of DragValue must clear its cached text buffer"
        );

        // 2. Mouse-dismissing an open ComboBox popup (click outside) must clear
        // COMBO_POPUP_LOCK_FILTER so the very next Escape closes Settings.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Space, Modifiers::NONE)],
        );
        assert!(egui::Popup::is_any_open(&ctx));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        // Click outside the popup to dismiss it with the pointer.
        let outside = egui::pos2(780.0, 600.0);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![
                egui::Event::PointerMoved(outside),
                egui::Event::PointerButton {
                    pos: outside,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: outside,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        assert!(!egui::Popup::is_any_open(&ctx));
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Escape, Modifiers::NONE)],
        );
        assert!(
            !dialog.open,
            "Escape after mouse-dismissing a ComboBox popup must close Settings cleanly"
        );

        // 3. Immediate ArrowRight right after Ctrl+Tab (without an empty settle frame)
        // steps another tab cleanly while keeping focus on ActiveTab.
        dialog.open();
        dialog.active_tab = SettingsTab::Ui;
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        let ctrl = Modifiers::CTRL.plus(Modifiers::COMMAND);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, ctrl)],
        );
        assert_eq!(dialog.active_tab(), SettingsTab::Editor);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::ArrowRight, Modifiers::NONE)],
        );
        assert_eq!(dialog.active_tab(), SettingsTab::FileFilters);
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(Id::new(SETTINGS_ACTIVE_TAB_ID))
        );

        // 4. Ordered list controls: removing the last row via '-' hands focus to '+'.
        settings.file_filters.truncate(1);
        dialog.selected_file_filter = Some(0);
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        // Focus order on FileFilters with 1 row: ActiveTab, cb, name, pat, '+', '-', Reset, Close.
        let plus_id = dialog.focus_order[4];
        let minus_id = dialog.focus_order[5];
        ctx.memory_mut(|m| m.request_focus(minus_id));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Space, Modifiers::NONE)],
        );
        assert!(settings.file_filters.is_empty());
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(plus_id),
            "removing the last filter row with '-' must hand focus to '+'"
        );

        // 5. Pressing Escape while a non-text Settings control is focused closes
        // Settings on the first press (not blocked by `non_settings_widget_focused_before_pass`).
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Escape, Modifiers::NONE)],
        );
        assert!(
            !dialog.open,
            "single Escape from a focused Settings button must close Settings"
        );

        // 6. Editing a DragValue (`update_while_editing(false)`) and pressing Tab
        // commits the typed value instead of discarding it.
        dialog.open();
        dialog.active_tab = SettingsTab::Ui;
        settings.font_size = 13.0;
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        // Focus order on Ui tab ends with Slider, DragValue, Close -> DragValue is second from end.
        let drag_id = dialog.focus_order[dialog.focus_order.len() - 2];
        ctx.memory_mut(|m| m.request_focus(drag_id));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        ctx.data_mut(|d| d.insert_temp(drag_id, "22".to_owned()));
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        assert!(
            (settings.font_size - 22.0).abs() < 0.01,
            "Tabbing out of a DragValue must commit its buffered edit, got {}",
            settings.font_size
        );
    }

    #[test]
    fn text_gamma_sliders_edit_active_polarity_independently_and_defer_persist() {
        let ctx = egui::Context::default();
        let mut settings = Settings {
            theme: ThemeId::Light,
            ..Settings::default()
        };
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::Ui,
            ..SettingsDialog::default()
        };

        let light_palette = Palette::for_theme(ThemeId::Light);
        let mut update_manager = UpdateManager::default();
        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(900.0, 800.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw_input.clone(), |ctx| {
            let _ = dialog.show(
                ctx,
                &mut settings,
                &light_palette,
                &font_catalog,
                &mut update_manager,
            );
        });
        let painted_out = ctx.run(raw_input, |ctx| {
            let _ = dialog.show(
                ctx,
                &mut settings,
                &light_palette,
                &font_catalog,
                &mut update_manager,
            );
        });
        fn collect_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Vec(children) => {
                    for child in children {
                        collect_texts(child, out);
                    }
                }
                egui::epaint::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                _ => {}
            }
        }
        let mut rendered_texts = Vec::new();
        for clipped in &painted_out.shapes {
            collect_texts(&clipped.shape, &mut rendered_texts);
        }
        assert!(rendered_texts.iter().any(|t| t == "Text color gamma"));
        assert!(rendered_texts.iter().any(|t| t == "Font coverage gamma"));
        assert!(!rendered_texts.iter().any(|t| t == "Text gamma"));
        assert!(!rendered_texts.iter().any(|t| t.contains("Light themes")));

        // Tab through UI controls to find the Text color gamma slider (first slider that
        // modifies `light_color` on ArrowLeft) and verify `defer_persist` activates while focused.
        let mut adjusted_color = false;
        let mut adjusted_coverage = false;
        let mut saw_defer_persist = false;
        for _ in 0..20 {
            let status = run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &light_palette,
                &font_catalog,
                vec![key_evt(Key::Tab, Modifiers::NONE)],
            );
            if ctx.memory(|m| m.focused()) == Some(Id::new(SETTINGS_ACTIVE_TAB_ID)) {
                continue;
            }
            let before_color = settings.text_gamma.light_color;
            let before_cov = settings.text_gamma.light_font_coverage;
            let status_after = run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &light_palette,
                &font_catalog,
                vec![key_evt(Key::ArrowLeft, Modifiers::NONE)],
            );
            if settings.text_gamma.light_color < before_color {
                adjusted_color = true;
                saw_defer_persist |= status.defer_persist || status_after.defer_persist;
            }
            if settings.text_gamma.light_font_coverage < before_cov {
                adjusted_coverage = true;
                saw_defer_persist |= status.defer_persist || status_after.defer_persist;
            }
            if adjusted_color && adjusted_coverage {
                break;
            }
        }
        assert!(adjusted_color, "ArrowLeft on Text color gamma slider must decrease light_color");
        assert!(
            adjusted_coverage,
            "ArrowLeft on Font coverage gamma slider must decrease light_font_coverage"
        );
        assert!(
            saw_defer_persist,
            "focusing a gamma slider must defer disk persistence until editing finishes"
        );
        // Dark polarity values must remain untouched while Light theme is active.
        assert_eq!(settings.text_gamma.dark_color, DEFAULT_TEXT_COLOR_GAMMA);
        assert_eq!(
            settings.text_gamma.dark_font_coverage,
            DEFAULT_FONT_COVERAGE_GAMMA
        );

        // Switching to a Dark theme targets Dark polarity without disturbing Light values.
        let saved_light_color = settings.text_gamma.light_color;
        let saved_light_cov = settings.text_gamma.light_font_coverage;
        settings.theme = ThemeId::Dark;
        let dark_palette = Palette::for_theme(ThemeId::Dark);
        ctx.memory_mut(|m| m.request_focus(Id::new(SETTINGS_ACTIVE_TAB_ID)));
        run_dialog(&ctx, &mut dialog, &mut settings, &dark_palette, &font_catalog, vec![]);

        let mut adjusted_dark_color = false;
        for _ in 0..20 {
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &dark_palette,
                &font_catalog,
                vec![key_evt(Key::Tab, Modifiers::NONE)],
            );
            let before_dark = settings.text_gamma.dark_color;
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &dark_palette,
                &font_catalog,
                vec![key_evt(Key::ArrowRight, Modifiers::NONE)],
            );
            if settings.text_gamma.dark_color > before_dark {
                adjusted_dark_color = true;
                break;
            }
        }
        assert!(adjusted_dark_color, "Dark theme must edit dark_color");
        assert_eq!(settings.text_gamma.light_color, saved_light_color);
        assert_eq!(settings.text_gamma.light_font_coverage, saved_light_cov);

        // Next Tab lands on Dark Text color DragValue: buffered text commits and clamps on Tab.
        let slider_id = ctx.memory(|m| m.focused()).expect("Dark color slider should be focused");
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &dark_palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        let drag_id = ctx.memory(|m| m.focused()).expect("Dark color DragValue should be focused");
        ctx.data_mut(|d| d.insert_temp(drag_id, "9.0".to_owned()));
        // Tab from DragValue commits & clamps to MAX_TEXT_COLOR_GAMMA and lands on Reset.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &dark_palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        assert!(
            (settings.text_gamma.dark_color - MAX_TEXT_COLOR_GAMMA).abs() < 1e-4,
            "Tabbing out of gamma DragValue must commit and clamp, got {}",
            settings.text_gamma.dark_color
        );
        // Pressing Space on Reset restores DEFAULT_TEXT_COLOR_GAMMA and hands focus back to the slider.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &dark_palette,
            &font_catalog,
            vec![key_evt(Key::Space, Modifiers::NONE)],
        );
        assert!(
            (settings.text_gamma.dark_color - DEFAULT_TEXT_COLOR_GAMMA).abs() < 1e-4,
            "Reset must restore default dark_color, got {}",
            settings.text_gamma.dark_color
        );
        run_dialog(&ctx, &mut dialog, &mut settings, &dark_palette, &font_catalog, vec![]);
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(slider_id),
            "Activating Reset via keyboard must hand focus back to the gamma slider"
        );
    }

    #[test]
    fn about_install_running_label_is_red_and_bold() {
        fn collect_matching_text_shapes(
            shape: &egui::epaint::Shape,
            needle: &str,
            out: &mut Vec<(egui::Pos2, egui::Color32)>,
        ) {
            match shape {
                egui::epaint::Shape::Vec(children) => {
                    for child in children {
                        collect_matching_text_shapes(child, needle, out);
                    }
                }
                egui::epaint::Shape::Text(text) if text.galley.text() == needle => {
                    let color = text
                        .galley
                        .job
                        .sections
                        .first()
                        .map_or(text.fallback_color, |s| s.format.color);
                    out.push((text.pos, color));
                }
                _ => {}
            }
        }

        for &theme in ThemeId::ALL {
            for zoom in [0.75_f32, 1.0_f32] {
                let ctx = egui::Context::default();
                ctx.set_zoom_factor(zoom);
                theme.apply_to_ctx(&ctx);
                let palette = Palette::for_theme(theme);
                let mut check_for_updates = false;
                let mut update_manager = UpdateManager::default();
                update_manager.set_install_state_for_test(InAppUpdateState::Running {
                    output_lines: vec![],
                    cancelling: false,
                });
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        vec2(560.0, 1200.0),
                    )),
                    ..Default::default()
                };
                let out = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = show_about_tab(
                            ui,
                            "/tmp/contra/settings.json",
                            &mut check_for_updates,
                            &mut update_manager,
                            &palette,
                        );
                    });
                });
                let mut matches = Vec::new();
                for clipped in &out.shapes {
                    collect_matching_text_shapes(
                        &clipped.shape,
                        "Installing update via cargo install...",
                        &mut matches,
                    );
                }
                assert_eq!(
                    matches.len(),
                    2,
                    "{theme:?} zoom={zoom}: running install label should paint two horizontally offset text passes for bold emphasis"
                );
                let ppp = ctx.pixels_per_point();
                let px0 = (matches[0].0.x * ppp).round();
                let px1 = (matches[1].0.x * ppp).round();
                assert!(
                    px1 >= px0 + 1.0 && (matches[1].0.y - matches[0].0.y).abs() < 1e-4,
                    "{theme:?} zoom={zoom}: bold passes should be separated by at least 1 physical pixel on the same baseline: {matches:?} (ppp={ppp})"
                );
                assert_eq!(matches[0].1, palette.status_deleted);
                assert_eq!(matches[1].1, palette.status_deleted);
            }
        }
    }

    #[test]
    fn about_tab_triggers_auto_update_check_once_per_process_when_enabled() {
        use std::cell::Cell;
        use std::rc::Rc;

        use crate::self_update::{StartupUpdateCheck, UpdateCheckHandle, UpdateCheckOutcome};

        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut settings = Settings {
            check_for_updates: true,
            ..Settings::default()
        };
        let mut dialog = SettingsDialog::default();
        dialog.open();

        let mut update_manager = UpdateManager::from_startup(StartupUpdateCheck::Cached(
            UpdateCheckOutcome::UpToDate {
                current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                remote_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
            },
        ));
        let spawn_count = Rc::new(Cell::new(0usize));
        let spawn_count_clone = Rc::clone(&spawn_count);
        update_manager.set_check_spawner_for_test(move |_notifier, _timeout| {
            spawn_count_clone.set(spawn_count_clone.get() + 1);
            let (handle, tx) = UpdateCheckHandle::dummy_pending();
            let _ = tx.send(Ok(UpdateCheckOutcome::UpToDate {
                current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                remote_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
            }));
            handle
        });

        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(900.0, 800.0),
            )),
            ..Default::default()
        };

        // Showing a non-About tab does not trigger the About auto-check.
        let _ = ctx.run(input.clone(), |ctx| {
            let _ = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert_eq!(spawn_count.get(), 0);

        // Switching to About triggers one check, ignoring the cached startup check.
        dialog.open_about();
        let _ = ctx.run(input.clone(), |ctx| {
            let _ = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert_eq!(spawn_count.get(), 1);
        assert_eq!(update_manager.check_state(), &UpdateCheckState::Checking);

        // Complete the check, close and reopen About: it must not trigger a second check.
        update_manager.poll(&ctx);
        assert!(matches!(
            update_manager.check_state(),
            UpdateCheckState::UpToDate { .. }
        ));
        dialog.close();
        dialog.open_about();
        let _ = ctx.run(input.clone(), |ctx| {
            let _ = dialog.show(ctx, &mut settings, &palette, &font_catalog, &mut update_manager);
        });
        assert_eq!(spawn_count.get(), 1);

        // When automatic update check is disabled, showing About never triggers a check.
        let mut disabled_settings = Settings {
            check_for_updates: false,
            ..Settings::default()
        };
        let mut disabled_mgr = UpdateManager::default();
        let disabled_spawns = Rc::new(Cell::new(0usize));
        let disabled_spawns_clone = Rc::clone(&disabled_spawns);
        disabled_mgr.set_check_spawner_for_test(move |_notifier, _timeout| {
            disabled_spawns_clone.set(disabled_spawns_clone.get() + 1);
            UpdateCheckHandle::dummy_pending().0
        });
        let _ = ctx.run(input, |ctx| {
            let _ = dialog.show(
                ctx,
                &mut disabled_settings,
                &palette,
                &font_catalog,
                &mut disabled_mgr,
            );
        });
        assert_eq!(disabled_spawns.get(), 0);
    }

    #[test]
    fn font_filter_cache_reuses_lowercase_entries_and_invalidates_on_changes() {
        let make_font = |name: &str| SystemFont {
            family: name.into(),
            path: std::path::PathBuf::from(format!("/fake/{name}.ttf")),
            index: 0,
        };
        let fonts = vec![
            make_font("DejaVu Sans Mono"),
            make_font("JetBrains Mono"),
            make_font("Café Serif"),
        ];
        let mut cache = FontFilterCache::default();

        // While scanning, only the built-in default row is listed.
        cache.refresh(None, 0, true, "", "Built-in (Hack)");
        assert_eq!(cache.visible_indices, vec![None]);
        assert!(cache.lowercase_families.is_empty());

        // Populating the catalog caches lowercased family names and exposes all rows.
        cache.refresh(Some(&fonts), 1, false, "", "Built-in (Hack)");
        assert_eq!(
            cache.visible_indices,
            vec![None, Some(0), Some(1), Some(2)]
        );
        let lower_ptr = cache.lowercase_families.as_ptr();
        let vis_ptr = cache.visible_indices.as_ptr();

        // Identical trimmed query and catalog generation reuse existing allocations.
        cache.refresh(Some(&fonts), 1, false, "   ", "Built-in (Hack)");
        assert_eq!(cache.lowercase_families.as_ptr(), lower_ptr);
        assert_eq!(cache.visible_indices.as_ptr(), vis_ptr);

        // Changing query updates visible indices without reallocating lowercase_families.
        cache.refresh(Some(&fonts), 1, false, "MONO", "Built-in (Hack)");
        assert_eq!(cache.visible_indices, vec![Some(0), Some(1)]);
        assert_eq!(cache.lowercase_families.as_ptr(), lower_ptr);

        cache.refresh(Some(&fonts), 1, false, "CAFÉ", "Built-in (Hack)");
        assert_eq!(cache.visible_indices, vec![Some(2)]);

        // Advancing catalog generation refreshes the cached lowercase family list.
        let updated = vec![make_font("Fira Code"), make_font("Source Code Pro")];
        cache.refresh(Some(&updated), 2, false, "fira", "Built-in (Hack)");
        assert_eq!(cache.lowercase_families, vec!["fira code", "source code pro"]);
        assert_eq!(cache.visible_indices, vec![Some(0)]);
    }

    #[test]
    fn settings_font_listbox_virtualizes_and_scrolls_to_far_cursor() {
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let palette = Palette::dark();
        let mock_fonts: Vec<SystemFont> = (0..500)
            .map(|i| SystemFont {
                family: format!("MockFont {i:03}"),
                path: std::path::PathBuf::from(format!("/fake/mock_{i:03}.ttf")),
                index: 0,
            })
            .collect();
        let font_catalog = FontCatalogState::from_catalog(crate::fonts::FontCatalog {
            monospace: mock_fonts.clone(),
            all: mock_fonts,
        });
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::Ui,
            ..SettingsDialog::default()
        };
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);

        let slot_idx = FontSlot::Editor.index();
        ctx.memory_mut(|m| m.request_focus(Id::new(SETTINGS_ACTIVE_TAB_ID)));
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        let mut found_filter = false;
        for _ in 0..20 {
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![key_evt(Key::Tab, Modifiers::NONE)],
            );
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![egui::Event::Text("Mock".into())],
            );
            if !dialog.font_queries[slot_idx].is_empty() {
                found_filter = true;
                break;
            }
        }
        assert!(found_filter, "Tab must reach font filter TextEdit");
        dialog.font_queries[slot_idx].clear();
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);

        // Jump into the listbox, press End to scroll to the last row, then confirm with Enter.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::ArrowDown, Modifiers::NONE)],
        );
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::End, Modifiers::NONE)],
        );
        assert_eq!(dialog.font_cursors[slot_idx], 500);
        assert!(
            dialog.font_list_scroll[slot_idx].offset_y > 0.0,
            "End must scroll virtualized font listbox down to the last row"
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Enter, Modifiers::NONE)],
        );
        assert_eq!(settings.font_family.as_deref(), Some("MockFont 499"));

        // Pressing Home returns both the cursor and scroll offset to the top.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Home, Modifiers::NONE)],
        );
        assert_eq!(dialog.font_cursors[slot_idx], 0);
        assert_eq!(dialog.font_list_scroll[slot_idx].offset_y, 0.0);
    }

    #[test]
    fn wheel_scroll_speed_slider_edits_clamps_and_resets_to_default() {
        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::Ui,
            ..SettingsDialog::default()
        };
        run_dialog(&ctx, &mut dialog, &mut settings, &palette, &font_catalog, vec![]);
        assert_eq!(settings.wheel_scroll_speed, DEFAULT_WHEEL_SCROLL_SPEED);

        // Tab through the UI tab until ArrowRight changes `wheel_scroll_speed`,
        // locating its slider in the keyboard focus order.
        let mut slider_id = None;
        for _ in 0..25 {
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![key_evt(Key::Tab, Modifiers::NONE)],
            );
            if ctx.memory(|m| m.focused()) == Some(Id::new(SETTINGS_ACTIVE_TAB_ID)) {
                continue;
            }
            let before = settings.wheel_scroll_speed;
            let status = run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![key_evt(Key::ArrowRight, Modifiers::NONE)],
            );
            if settings.wheel_scroll_speed > before {
                assert!(
                    status.defer_persist,
                    "focused wheel scroll speed slider must defer settings persistence"
                );
                slider_id = ctx.memory(|m| m.focused());
                break;
            }
        }
        let slider_id = slider_id.expect("Tab must reach the Wheel scroll speed slider");

        // Stepping right clamps cleanly at MAX_WHEEL_SCROLL_SPEED (10x).
        for _ in 0..20 {
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![key_evt(Key::ArrowRight, Modifiers::NONE)],
            );
        }
        assert!((settings.wheel_scroll_speed - MAX_WHEEL_SCROLL_SPEED).abs() < 1e-4);

        // Tab past the DragValue to the now-enabled Reset button and activate it.
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Tab, Modifiers::NONE)],
        );
        run_dialog(
            &ctx,
            &mut dialog,
            &mut settings,
            &palette,
            &font_catalog,
            vec![key_evt(Key::Enter, Modifiers::NONE)],
        );
        assert!(
            (settings.wheel_scroll_speed - DEFAULT_WHEEL_SCROLL_SPEED).abs() < 1e-4,
            "Reset must restore DEFAULT_WHEEL_SCROLL_SPEED (3x), got {}",
            settings.wheel_scroll_speed
        );
        // Reset becoming disabled must hand focus back to the slider so stepping left
        // clamps cleanly at MIN_WHEEL_SCROLL_SPEED (1x).
        assert_eq!(ctx.memory(|m| m.focused()), Some(slider_id));
        for _ in 0..10 {
            run_dialog(
                &ctx,
                &mut dialog,
                &mut settings,
                &palette,
                &font_catalog,
                vec![key_evt(Key::ArrowLeft, Modifiers::NONE)],
            );
        }
        assert!((settings.wheel_scroll_speed - MIN_WHEEL_SCROLL_SPEED).abs() < 1e-4);
    }
}
