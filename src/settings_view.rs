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
use crate::theme::{ChunkVisual, DiffColorStrength, Palette, ThemeId};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SettingsTab {
    #[default]
    Ui,
    Editor,
    FileFilters,
    TextFilters,
}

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
    selected_file_filter: Option<usize>,
    selected_text_filter: Option<usize>,
    text_regex_validation_cache: HashMap<String, Option<String>>,
    editor_env_hint: String,
    config_path_label: String,
}

impl Default for SettingsDialog {
    fn default() -> Self {
        let config_path_label = settings_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(unavailable: no absolute XDG_CONFIG_HOME or HOME)".into());
        let editor_env_hint = match std::env::var("EDITOR") {
            Ok(v) if !v.trim().is_empty() => format!("$EDITOR ({})", v.trim()),
            _ => "$EDITOR (e.g. code -g {file}:{line})".into(),
        };
        Self {
            open: false,
            active_tab: SettingsTab::Ui,
            font_tab: FontSlot::Editor,
            font_errors: [None, None, None],
            font_queries: [String::new(), String::new(), String::new()],
            selected_file_filter: Some(0),
            selected_text_filter: Some(0),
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
            .id(Id::new("meldrs_settings_window"))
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
            "Leave empty to use $EDITOR. Optional {file} and {line} placeholders are substituted; otherwise the file path is appended.",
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
    ui.horizontal(|ui| {
        if ui
            .button("+")
            .on_hover_text("Add filter")
            .clicked()
        {
            items.push(make_new());
            *selected = Some(items.len() - 1);
        }
        let can_remove = selected.is_some_and(|i| i < items.len());
        if ui
            .add_enabled(can_remove, Button::new("-"))
            .on_hover_text("Remove selected filter")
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
            if ui.button("Reset defaults").clicked() {
                *reset = true;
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
                Stroke::new(2.0, p.status_modified)
            } else {
                Stroke::new(1.0, p.gutter_border)
            };
            painter.rect_stroke(rect, 3.0, border, StrokeKind::Inside);
            for (i, kind) in [
                ChunkVisual::Insert,
                ChunkVisual::Replace,
                ChunkVisual::Delete,
                ChunkVisual::Conflict,
            ]
            .into_iter()
            .enumerate()
            {
                let x = rect.right() - 8.0 - (3 - i) as f32 * 6.0;
                let dot = egui::Rect::from_min_size(egui::pos2(x, rect.top() + 5.0), vec2(4.0, 16.0));
                painter.rect_filled(dot, 1.0, p.map_color(kind));
            }
            let text_clip =
                egui::Rect::from_min_max(rect.min, egui::pos2(rect.right() - 32.0, rect.max.y));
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
        ("5", "    resolve_conflict();", Some(ChunkVisual::Conflict)),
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
        .stroke(Stroke::new(1.0, palette.gutter_border))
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
        .stroke(Stroke::new(1.0, palette.gutter_border))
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
}
