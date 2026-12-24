use std::collections::HashMap;

use eframe::egui::{
    self, vec2, Align, Button, ComboBox, FontId, Id, Layout, RichText, ScrollArea, Slider, Stroke,
    StrokeKind, TextEdit, TextStyle, Ui, Window,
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
use crate::settings::{
    settings_path, Settings, DEFAULT_FONT_SIZE, DEFAULT_TAB_WIDTH, DEFAULT_UI_FONT_SIZE,
    DEFAULT_WRAP_WIDTH, MAX_FONT_SIZE, MAX_TAB_WIDTH, MAX_WRAP_WIDTH, MIN_FONT_SIZE, MIN_TAB_WIDTH,
    MIN_WRAP_WIDTH,
};
use crate::syntax::{
    is_plain_text_name, selectable_syntaxes, supported_filetypes, validate_filetype_mapping_syntax,
    FiletypeEntry, FiletypeMappingRule, PLAIN_TEXT_SYNTAX_NAME,
};
use crate::theme::{ChunkVisual, DiffColorStrength, Palette, ThemeId};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SettingsTab {
    #[default]
    Ui,
    Editor,
    FileFilters,
    TextFilters,
    SupportedFiletypes,
    Shortcuts,
    About,
}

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
            ShortcutEntry { keys: "Ctrl+Q", action: "Quit application" },
            ShortcutEntry { keys: "F11", action: "Toggle fullscreen" },
            ShortcutEntry { keys: "Alt+X", action: "Toggle maximize" },
            ShortcutEntry {
                keys: "Ctrl+Tab",
                action: "Switch to next tab (wraps around)",
            },
            ShortcutEntry {
                keys: "Shift+Ctrl+Tab",
                action: "Switch to previous tab (wraps around)",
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
                action: "Move active tab left",
            },
            ShortcutEntry {
                keys: "Shift+Ctrl+Alt+PageDown / Shift+Ctrl+PageDown",
                action: "Move active tab right",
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
                keys: "Ctrl+? (Shift+Ctrl+/)",
                action: "Open keyboard shortcuts reference",
            },
            ShortcutEntry {
                keys: "F10",
                action: "Open context menu for focused pane or selected row",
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
                keys: "Tab",
                action: "Toggle base commit for inclusive range diff",
            },
            ShortcutEntry {
                keys: "Ctrl+K",
                action: "Inject selected dirty files into commit",
            },
            ShortcutEntry {
                keys: "Space (Inject)",
                action: "Toggle selected file in Inject dialog",
            },
            ShortcutEntry {
                keys: "Ctrl+G",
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
    scanning: bool,
    scan_error: Option<&'a str>,
    font_error: Option<&'a str>,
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
}

impl SectionInteraction {
    fn merge(self, other: Self) -> Self {
        Self {
            escape_blocked: self.escape_blocked || other.escape_blocked,
            editing_settings: self.editing_settings || other.editing_settings,
        }
    }
}

pub struct SettingsDialog {
    pub open: bool,
    active_tab: SettingsTab,
    font_tab: FontSlot,
    font_errors: [Option<String>; 3],
    font_queries: [String; 3],
    filetype_query: String,
    shortcut_query: String,
    selected_file_filter: Option<usize>,
    selected_text_filter: Option<usize>,
    selected_filetype_mapping: Option<usize>,
    text_regex_validation_cache: HashMap<String, Option<String>>,
    editor_env_hint: String,
    config_path_label: String,
}

impl Default for SettingsDialog {
    fn default() -> Self {
        let config_path_label = settings_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(unavailable: no absolute XDG_CONFIG_HOME or HOME)".into());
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
            filetype_query: String::new(),
            shortcut_query: String::new(),
            selected_file_filter: Some(0),
            selected_text_filter: Some(0),
            selected_filetype_mapping: None,
            text_regex_validation_cache: HashMap::new(),
            editor_env_hint,
            config_path_label,
        }
    }
}

impl SettingsDialog {
    pub fn open(&mut self) {
        self.open = true;
    }

    pub fn open_shortcuts(&mut self) {
        self.open = true;
        self.active_tab = SettingsTab::Shortcuts;
    }

    #[cfg(test)]
    pub(crate) fn is_shortcuts_tab_active(&self) -> bool {
        self.active_tab == SettingsTab::Shortcuts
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
    ) -> SettingsDialogStatus {
        if !self.open {
            return SettingsDialogStatus::default();
        }
        let popup_was_open = ctx.memory(|m| m.any_popup_open());
        let body_pt = ctx
            .style()
            .text_styles
            .get(&TextStyle::Body)
            .map_or(DEFAULT_UI_FONT_SIZE, |f| f.size);
        let chrome_h = body_pt * 6.0 + 96.0;
        let max_body_h = (ctx.screen_rect().height() - chrome_h).max(160.0);
        let max_win_w = (ctx.screen_rect().width() - 40.0).max(360.0);
        let mut keep_open = true;
        let mut interaction = SectionInteraction::default();

        Window::new("Settings")
            .id(Id::new("contra_settings_window"))
            .collapsible(false)
            .resizable(false)
            .default_width(580.0)
            .max_width(max_win_w)
            .open(&mut keep_open)
            .show(ctx, |ui| {
                ui.set_min_width(540.0f32.min(max_win_w - 20.0));
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut self.active_tab, SettingsTab::Ui, "UI");
                    ui.selectable_value(&mut self.active_tab, SettingsTab::Editor, "Editor");
                    ui.selectable_value(
                        &mut self.active_tab,
                        SettingsTab::FileFilters,
                        "File Filters",
                    );
                    ui.selectable_value(
                        &mut self.active_tab,
                        SettingsTab::TextFilters,
                        "Text Filters",
                    );
                    ui.selectable_value(
                        &mut self.active_tab,
                        SettingsTab::SupportedFiletypes,
                        "Supported filetypes",
                    );
                    ui.selectable_value(
                        &mut self.active_tab,
                        SettingsTab::Shortcuts,
                        "Shortcuts",
                    );
                    ui.selectable_value(&mut self.active_tab, SettingsTab::About, "About");
                });
                ui.separator();
                ui.add_space(4.0);

                ScrollArea::vertical()
                    .id_salt(("settings_dialog_body", self.active_tab as u8))
                    .max_height(max_body_h)
                    .show(ui, |ui| match self.active_tab {
                        SettingsTab::Ui => {
                            show_theme_picker(ui, &mut settings.theme);
                            ui.add_space(8.0);
                            show_diff_color_strength_picker(
                                ui,
                                &mut settings.diff_color_strength,
                                palette,
                            );
                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(8.0);
                            interaction = self.show_font_section(ui, settings, palette, font_catalog);
                        }
                        SettingsTab::Editor => {
                            interaction =
                                show_editor_tab(ui, settings, &self.editor_env_hint, palette);
                        }
                        SettingsTab::FileFilters => {
                            interaction = show_file_filters_tab(
                                ui,
                                &mut settings.file_filters,
                                &mut self.selected_file_filter,
                                palette,
                            );
                        }
                        SettingsTab::TextFilters => {
                            interaction = show_text_filters_tab(
                                ui,
                                settings,
                                &mut self.selected_text_filter,
                                &mut self.text_regex_validation_cache,
                                palette,
                            );
                        }
                        SettingsTab::SupportedFiletypes => {
                            interaction = show_supported_filetypes_tab(
                                ui,
                                &mut settings.filetype_mappings,
                                &mut self.selected_filetype_mapping,
                                &mut self.filetype_query,
                                palette,
                            );
                        }
                        SettingsTab::Shortcuts => {
                            interaction =
                                show_shortcuts_tab(ui, &mut self.shortcut_query, palette);
                        }
                        SettingsTab::About => {
                            show_about_tab(ui, &self.config_path_label, palette);
                        }
                    });

                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Close").clicked() {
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

        let close_via_esc = !popup_was_open
            && !interaction.escape_blocked
            && ctx.memory(|m| m.focused()).is_none()
            && ctx.input_mut(crate::escape_shortcut_pressed);
        if !keep_open || close_via_esc {
            self.open = false;
        }
        if !self.open {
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
    ) -> SectionInteraction {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Fonts").strong());
            ui.selectable_value(&mut self.font_tab, FontSlot::Editor, "Editor");
            ui.selectable_value(&mut self.font_tab, FontSlot::Tree, "Tree view");
            ui.selectable_value(&mut self.font_tab, FontSlot::Ui, "UI");
        });
        ui.add_space(6.0);

        let slot = self.font_tab;
        let spec = slot_spec(slot);
        let idx = slot.index();
        let list_state = FontListState {
            fonts: font_catalog.fonts_for(slot),
            scanning: font_catalog.is_scanning(),
            scan_error: font_catalog.scan_error(),
            font_error: self.font_errors[idx].as_deref(),
        };
        let query = &mut self.font_queries[idx];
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
            let filter_active = show_font_picker(ui, &spec, family, query, &list_state, palette);
            ui.add_space(8.0);
            let slider = show_font_size_row(ui, font_size, spec.default_size);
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
            SectionInteraction {
                escape_blocked: filter_active || slider.escape_blocked,
                editing_settings: slider.editing_settings,
            }
        })
        .inner
    }
}

fn show_editor_tab(
    ui: &mut Ui,
    settings: &mut Settings,
    editor_env_hint: &str,
    palette: &Palette,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();

    ui.label(RichText::new("Display & Wrapping").strong());
    ui.add_space(4.0);
    ui.checkbox(&mut settings.show_line_numbers, "Show line numbers");
    ui.checkbox(&mut settings.highlight_current_line, "Highlight current line");
    ui.checkbox(&mut settings.syntax_highlight, "Syntax highlighting");
    ui.checkbox(&mut settings.show_whitespace, "Show whitespace");
    ui.horizontal(|ui| {
        ui.checkbox(&mut settings.wrap_lines, "Wrap lines");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(
                    settings.wrap_lines
                        && !settings.wrap_to_window
                        && settings.wrap_width != DEFAULT_WRAP_WIDTH,
                    Button::new("Reset"),
                )
                .clicked()
            {
                settings.wrap_width = DEFAULT_WRAP_WIDTH;
            }
        });
    });
    ui.add_enabled_ui(settings.wrap_lines, |ui| {
        ui.horizontal(|ui| {
            ui.add_space(18.0);
            ui.checkbox(&mut settings.wrap_to_window, "Wrap at window width")
                .on_hover_text("Dynamically wrap lines to fit each diff pane's visible width");
        });
    });
    let wrap_slider = ui
        .add_enabled_ui(settings.wrap_lines && !settings.wrap_to_window, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                ui.label("Wrap width");
                ui.spacing_mut().slider_width = (ui.available_width() - 104.0).clamp(120.0, 260.0);
                let resp = ui.add(
                    Slider::new(&mut settings.wrap_width, MIN_WRAP_WIDTH..=MAX_WRAP_WIDTH)
                        .suffix(" cols"),
                );
                SectionInteraction {
                    escape_blocked: resp.has_focus() || resp.lost_focus(),
                    editing_settings: resp.dragged() || resp.has_focus(),
                }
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
        let resp = ui.add(Slider::new(
            &mut settings.tab_width,
            MIN_TAB_WIDTH..=MAX_TAB_WIDTH,
        ));
        interaction = interaction.merge(SectionInteraction {
            escape_blocked: resp.has_focus() || resp.lost_focus(),
            editing_settings: resp.dragged() || resp.has_focus(),
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(settings.tab_width != DEFAULT_TAB_WIDTH, Button::new("Reset"))
                .clicked()
            {
                settings.tab_width = DEFAULT_TAB_WIDTH;
            }
        });
    });
    ui.checkbox(
        &mut settings.insert_spaces_for_tabs,
        "Insert spaces instead of tabs",
    );

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(8.0);

    ui.label(RichText::new("External Editor").strong());
    ui.add_space(4.0);
    ui.checkbox(
        &mut settings.use_default_system_editor,
        "Use default system editor",
    );
    let cmd_interaction = ui
        .add_enabled_ui(!settings.use_default_system_editor, |ui| {
            ui.horizontal(|ui| {
                ui.label("Editor command");
                let resp = ui.add(
                    TextEdit::singleline(&mut settings.external_editor_command)
                        .desired_width(f32::INFINITY)
                        .hint_text(editor_env_hint),
                );
                SectionInteraction {
                    escape_blocked: resp.has_focus() || resp.lost_focus(),
                    editing_settings: resp.has_focus(),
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
    palette: &Palette,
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

    let mut rows: Vec<(&mut bool, &mut String, &mut String, Option<String>)> = rules
        .iter_mut()
        .map(|r| (&mut r.active, &mut r.name, &mut r.pattern, None))
        .collect();
    let interaction = show_filter_table(ui, "file_filters", &mut rows, selected, palette);

    ui.add_space(6.0);
    let mut reset = false;
    show_filter_list_controls(
        ui,
        rules,
        selected,
        || FileFilterRule {
            active: true,
            name: "New filter".into(),
            pattern: String::new(),
        },
        &mut reset,
    );
    if reset {
        *rules = default_file_filters();
        *selected = (!rules.is_empty()).then_some(0);
    }

    interaction
}

fn show_text_filters_tab(
    ui: &mut Ui,
    settings: &mut Settings,
    selected: &mut Option<usize>,
    validation_cache: &mut HashMap<String, Option<String>>,
    palette: &Palette,
) -> SectionInteraction {
    ui.label(RichText::new("Whitespace").strong());
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Ignore whitespace");
        ComboBox::from_id_salt("settings_whitespace_combo")
            .selected_text(settings.file_diff.ignore_whitespace.label())
            .width(260.0)
            .show_ui(ui, |ui| {
                for mode in WhitespaceMode::ALL {
                    ui.selectable_value(
                        &mut settings.file_diff.ignore_whitespace,
                        mode,
                        mode.label(),
                    )
                    .on_hover_text(mode.description());
                }
            });
    });

    ui.add_space(8.0);
    ui.separator();
    ui.add_space(6.0);

    ui.label(RichText::new("Change trimming").strong());
    ui.add_space(2.0);
    ui.checkbox(
        &mut settings.trim_blank_lines,
        "Trim blank line differences from the start and end of changes",
    );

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
    let mut rows: Vec<(&mut bool, &mut String, &mut String, Option<String>)> = settings
        .text_filters
        .iter_mut()
        .zip(errors)
        .map(|(r, err)| (&mut r.active, &mut r.name, &mut r.pattern, err))
        .collect();
    let interaction = show_filter_table(ui, "text_filters", &mut rows, selected, palette);

    ui.add_space(6.0);
    let mut reset = false;
    show_filter_list_controls(
        ui,
        &mut settings.text_filters,
        selected,
        || TextFilterRule {
            active: true,
            name: "New filter".into(),
            pattern: String::new(),
        },
        &mut reset,
    );
    if reset {
        settings.text_filters = default_text_filters();
        *selected = (!settings.text_filters.is_empty()).then_some(0);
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
    active_w: f32,
    pattern_w: f32,
    syntax_w: f32,
    row_h: f32,
    palette: &Palette,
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
                            if ui.checkbox(&mut rule.active, "").clicked() {
                                *selected = Some(idx);
                            }
                        },
                    );
                    let pat_resp = ui.add(
                        TextEdit::singleline(&mut rule.pattern)
                            .desired_width(pattern_w)
                            .hint_text("*.bp BUILD"),
                    );
                    if pat_resp.gained_focus() || pat_resp.clicked() {
                        *selected = Some(idx);
                    }
                    interaction.escape_blocked |= pat_resp.has_focus() || pat_resp.lost_focus();
                    interaction.editing_settings |= pat_resp.has_focus();

                    let selected_label = if rule.syntax.trim().is_empty() {
                        "Select syntax..."
                    } else {
                        rule.syntax.as_str()
                    };
                    let mut selected_rich = RichText::new(selected_label);
                    if syntax_err.is_some() {
                        selected_rich = selected_rich.color(palette.status_error);
                    }
                    let combo_resp = ComboBox::from_id_salt(("filetype_mapping_syntax", idx))
                        .selected_text(selected_rich)
                        .width(syntax_w)
                        .height(260.0)
                        .truncate()
                        .show_ui(ui, |ui| {
                            let is_plain = is_plain_text_name(&rule.syntax);
                            if ui
                                .selectable_label(is_plain, PLAIN_TEXT_SYNTAX_NAME)
                                .clicked()
                            {
                                rule.syntax = PLAIN_TEXT_SYNTAX_NAME.into();
                                *selected = Some(idx);
                            }
                            ui.separator();
                            for info in selectable_syntaxes() {
                                let chosen = rule.syntax.trim().eq_ignore_ascii_case(info.name);
                                if ui.selectable_label(chosen, info.name).clicked() {
                                    rule.syntax = info.name.into();
                                    *selected = Some(idx);
                                }
                            }
                        })
                        .response;
                    if combo_resp.clicked() {
                        *selected = Some(idx);
                    }
                    if let Some(msg) = syntax_err.as_deref() {
                        combo_resp.on_hover_text(msg);
                    }
                });
                if let Some(msg) = syntax_err.as_deref() {
                    ui.label(RichText::new(msg).small().color(palette.status_error));
                }
            });
        });
    if row_resp.response.contains_pointer() && ui.input(|i| i.pointer.primary_clicked()) {
        *selected = Some(idx);
    }
    interaction
}

fn show_custom_filetype_mappings_table(
    ui: &mut Ui,
    rules: &mut [FiletypeMappingRule],
    selected: &mut Option<usize>,
    palette: &Palette,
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
        .fonts(|f| {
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
                            active_w,
                            pattern_w,
                            syntax_w,
                            row_h,
                            palette,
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
    query_buf: &mut String,
    palette: &Palette,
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

    let mut interaction = show_custom_filetype_mappings_table(ui, rules, selected, palette);

    ui.add_space(6.0);
    let mut clear_all = false;
    show_ordered_list_controls(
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
        &mut clear_all,
    );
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

    let mut filter_active = false;
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if !query_buf.is_empty() && ui.button("Clear").clicked() {
                query_buf.clear();
            }
            let resp = ui.add(
                TextEdit::singleline(query_buf)
                    .desired_width(f32::INFINITY)
                    .hint_text("Filter by language or extension (e.g. rust, .py, Makefile)..."),
            );
            filter_active = resp.has_focus() || resp.lost_focus();
        });
    });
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

    interaction.escape_blocked |= filter_active;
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
) -> SectionInteraction {
    ui.label(
        RichText::new(
            "Keyboard shortcuts reference (read-only). On macOS, Ctrl corresponds to Cmd.",
        )
        .small()
        .color(palette.muted),
    );
    ui.add_space(6.0);

    let mut filter_active = false;
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if !query_buf.is_empty() && ui.button("Clear").clicked() {
                query_buf.clear();
            }
            let resp = ui.add(
                TextEdit::singleline(query_buf)
                    .desired_width(f32::INFINITY)
                    .hint_text("Filter shortcuts by key or action..."),
            );
            filter_active = resp.has_focus() || resp.lost_focus();
        });
    });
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

    SectionInteraction {
        escape_blocked: filter_active,
        editing_settings: false,
    }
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

fn show_about_tab(
    ui: &mut Ui,
    config_path_label: &str,
    palette: &Palette,
) -> Vec<(egui::Rect, egui::Rect, egui::Rect)> {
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
                            RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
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
        let version_text = format!("{} ({build_profile})", env!("CARGO_PKG_VERSION"));
        rows.push(show_about_row(
            ui,
            meta_label_w,
            meta_val_w,
            |ui| ui.add(egui::Label::new(RichText::new("Version").strong()).wrap()).rect,
            |ui| ui.add(egui::Label::new(&version_text).wrap()).rect,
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
            |ui| ui.hyperlink(env!("CARGO_PKG_REPOSITORY")).rect,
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
    palette: &Palette,
) -> SectionInteraction {
    let mut interaction = SectionInteraction::default();
    if let Some(sel) = *selected {
        if sel >= rows.len() {
            *selected = (!rows.is_empty()).then_some(rows.len().saturating_sub(1));
        }
    }
    let total_w = ui.available_width().max(360.0);
    let active_w = 46.0;
    let spacing = ui.spacing().item_spacing.x;
    let name_w = ((total_w - active_w - spacing * 2.0 - 24.0) * 0.34).clamp(110.0, 175.0);
    let pattern_w = (total_w - active_w - name_w - spacing * 2.0 - 24.0).max(160.0);

    egui::Frame::group(ui.style())
        .inner_margin(4.0)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(2.0);
                ui.add_sized([active_w, 18.0], egui::Label::new(RichText::new("Active").strong()));
                ui.add_sized([name_w, 18.0], egui::Label::new(RichText::new("Name").strong()));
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
                                                if ui.checkbox(active, "").clicked() {
                                                    *selected = Some(idx);
                                                }
                                            },
                                        );
                                        let name_resp = ui.add(
                                            TextEdit::singleline(*name).desired_width(name_w),
                                        );
                                        if name_resp.gained_focus() || name_resp.clicked() {
                                            *selected = Some(idx);
                                        }
                                        interaction.escape_blocked |=
                                            name_resp.has_focus() || name_resp.lost_focus();
                                        interaction.editing_settings |= name_resp.has_focus();

                                        let mut pat_edit =
                                            TextEdit::singleline(*pattern).desired_width(pattern_w);
                                        if err.is_some() {
                                            pat_edit = pat_edit.text_color(palette.status_error);
                                        }
                                        let pat_resp = ui.add(pat_edit);
                                        if pat_resp.gained_focus() || pat_resp.clicked() {
                                            *selected = Some(idx);
                                        }
                                        interaction.escape_blocked |=
                                            pat_resp.has_focus() || pat_resp.lost_focus();
                                        interaction.editing_settings |= pat_resp.has_focus();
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
) {
    show_ordered_list_controls(
        ui,
        items,
        selected,
        "Add filter",
        "Remove selected filter",
        make_new,
        "Reset defaults",
        true,
        reset,
    );
}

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
    right_clicked: &mut bool,
) {
    ui.horizontal(|ui| {
        if ui.button("+").on_hover_text(add_tooltip).clicked() {
            items.push(make_new());
            *selected = Some(items.len() - 1);
        }
        let can_remove = selected.is_some_and(|i| i < items.len());
        if ui
            .add_enabled(can_remove, Button::new("-"))
            .on_hover_text(remove_tooltip)
            .clicked()
        {
            if let Some(idx) = *selected {
                items.remove(idx);
                *selected = if items.is_empty() {
                    None
                } else {
                    Some(idx.min(items.len() - 1))
                };
            }
        }
        ui.separator();
        let can_up = selected.is_some_and(|i| i > 0 && i < items.len());
        if ui
            .add_enabled(can_up, Button::new("^"))
            .on_hover_text("Move up")
            .clicked()
        {
            if let Some(idx) = *selected {
                items.swap(idx, idx - 1);
                *selected = Some(idx - 1);
            }
        }
        let can_down = selected.is_some_and(|i| i + 1 < items.len());
        if ui
            .add_enabled(can_down, Button::new("v"))
            .on_hover_text("Move down")
            .clicked()
        {
            if let Some(idx) = *selected {
                items.swap(idx, idx + 1);
                *selected = Some(idx + 1);
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(right_button_enabled, Button::new(right_button_label))
                .clicked()
            {
                *right_clicked = true;
            }
        });
    });
}

fn show_font_picker(
    ui: &mut Ui,
    spec: &FontSlotSpec,
    selected_family: &mut Option<String>,
    query_buf: &mut String,
    list_state: &FontListState<'_>,
    palette: &Palette,
) -> bool {
    let current = selected_family
        .clone()
        .unwrap_or_else(|| spec.default_label.into());
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(selected_family.is_some(), Button::new("Default"))
                .clicked()
            {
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
    ui.add_space(4.0);

    let query = query_buf.trim().to_lowercase();
    let default_lower = spec.default_label.to_lowercase();
    egui::Frame::group(ui.style())
        .inner_margin(4.0)
        .show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("settings_font_list")
                .max_height(150.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let mut any = false;
                    if query.is_empty() || default_lower.contains(&query) {
                        any = true;
                        let selected = selected_family.is_none();
                        if ui.selectable_label(selected, spec.default_label).clicked() {
                            *selected_family = None;
                        }
                    }
                    if list_state.scanning {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new("Scanning system fonts...").color(palette.muted));
                        });
                    } else if let Some(fonts) = list_state.fonts {
                        let selected_lower = selected_family.as_deref().map(str::to_lowercase);
                        for font in fonts {
                            let family_lower = font.family.to_lowercase();
                            if !query.is_empty() && !family_lower.contains(&query) {
                                continue;
                            }
                            any = true;
                            let selected = selected_lower.as_deref() == Some(family_lower.as_str());
                            if ui.selectable_label(selected, &font.family).clicked() {
                                *selected_family = Some(font.family.clone());
                            }
                        }
                        if !any && !query.is_empty() {
                            ui.label(RichText::new("No matching fonts.").color(palette.muted));
                        }
                    }
                });
        });

    if let Some(err) = list_state.scan_error {
        ui.label(RichText::new(err).small().color(palette.status_error));
    }
    if let Some(err) = list_state.font_error {
        ui.label(RichText::new(err).small().color(palette.status_error));
    }
    filter_resp.has_focus() || filter_resp.lost_focus()
}

fn show_theme_picker(ui: &mut Ui, selected: &mut ThemeId) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Theme").strong());
        ComboBox::from_id_salt("settings_theme_combo")
            .selected_text(selected.label())
            .width(200.0)
            .show_ui(ui, |ui| {
                for &id in ThemeId::ALL {
                    ui.selectable_value(selected, id, id.label());
                }
            });
    });
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        for &id in ThemeId::ALL {
            let p = Palette::for_theme(id);
            let is_selected = *selected == id;
            let (rect, resp) = ui.allocate_exact_size(vec2(252.0, 26.0), egui::Sense::click());
            let painter = ui.painter();
            painter.rect_filled(rect, 3.0, p.editor_bg);
            let border = if is_selected {
                Stroke::new(2.0_f32, p.status_modified)
            } else {
                Stroke::new(1.0_f32, p.gutter_border)
            };
            painter.rect_stroke(rect, 3.0, border, StrokeKind::Inside);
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
                let dot = egui::Rect::from_min_size(egui::pos2(x, rect.top() + 5.0), vec2(4.0, 16.0));
                painter.rect_filled(dot, 1.0, p.map_color(kind));
            }
            let text_clip =
                egui::Rect::from_min_max(rect.min, egui::pos2(rect.right() - 38.0, rect.max.y));
            ui.painter_at(text_clip).text(
                egui::pos2(rect.left() + 8.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                id.label(),
                FontId::proportional(11.5),
                p.editor_text,
            );
            if resp.clicked() {
                *selected = id;
            }
        }
    });
}

fn show_diff_color_strength_picker(
    ui: &mut Ui,
    selected: &mut DiffColorStrength,
    palette: &Palette,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Diff colors").strong());
        for &strength in DiffColorStrength::ALL {
            ui.selectable_value(selected, strength, strength.label())
                .on_hover_text(strength.description());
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

fn show_font_size_row(ui: &mut Ui, font_size: &mut f32, default_size: f32) -> SectionInteraction {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Font size").strong());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(
                    (*font_size - default_size).abs() > f32::EPSILON,
                    Button::new("Reset"),
                )
                .clicked()
            {
                *font_size = default_size;
            }
        });
    });
    // Place the slider on its own row so its left anchor stays fixed while dragging
    // the live UI font size instead of shifting as the label text resizes.
    ui.scope(|ui| {
        ui.spacing_mut().slider_width = (ui.available_width() - 96.0).clamp(120.0, 260.0);
        let resp = ui.add(
            Slider::new(font_size, MIN_FONT_SIZE..=MAX_FONT_SIZE)
                .step_by(0.5)
                .suffix(" pt"),
        );
        SectionInteraction {
            escape_blocked: resp.has_focus() || resp.lost_focus(),
            editing_settings: resp.dragged() || resp.has_focus(),
        }
    })
    .inner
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
                (ui.fonts(|f| f.glyph_width(&font_id, '5')) + 14.0).ceil()
            } else {
                0.0
            };
            let effective_wrap = if wrap_lines {
                if wrap_to_window {
                    let char_w = ui.fonts(|f| f.glyph_width(&font_id, 'M').max(4.0));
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

        // Initial pass: no TextEdit focused -> nothing deferred.
        let mut status = SettingsDialogStatus::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
                status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
        assert!(all_keys.contains(&"F11"));
        assert!(all_keys.contains(&"Ctrl+Tab"));
        assert!(all_keys.contains(&"Shift+Ctrl+Tab"));
        assert!(all_keys.contains(&"Shift+Enter"));
        assert!(all_keys.contains(&"Ctrl+F"));
        assert!(all_keys.contains(&"Ctrl+0"));

        let ctx = egui::Context::default();
        let mut settings = Settings::default();
        let palette = Palette::dark();
        let font_catalog = FontCatalogState::default();
        let mut dialog = SettingsDialog {
            open: true,
            active_tab: SettingsTab::Shortcuts,
            ..SettingsDialog::default()
        };

        let mut status = SettingsDialogStatus::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
        });
        assert!(!status.defer_persist);

        dialog.shortcut_query = "maximize".into();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
                let mut status = SettingsDialogStatus::default();
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        vec2(width + 60.0, 1400.0),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(input.clone(), |ctx| {
                    status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
                        rows = show_about_tab(ui, long_config_path, &palette);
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
                assert_eq!(rows.len(), 5 + ABOUT_CREDITS.len());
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

        let mut status = SettingsDialogStatus::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
                status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
                status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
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
            status = dialog.show(ctx, &mut settings, &palette, &font_catalog);
        });
        assert!(
            dialog.open,
            "Escape while editing a filetype mapping pattern must blur the input instead of closing Settings"
        );
    }
}
