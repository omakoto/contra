use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui::{
    self, vec2, Align, ComboBox, FontId, Id, Key, Layout, RichText, ScrollArea, Slider, Stroke,
    StrokeKind, TextEdit, TextStyle, Ui, Window,
};

use crate::diff_engine::WhitespaceMode;
use crate::editor_pane::editor_row_height;
use crate::fonts::{
    spawn_font_scan, tree_arrow_width, tree_font_metrics, FontCatalog, FontSlot, SystemFont,
};
use crate::settings::{
    settings_path, Settings, DEFAULT_FONT_SIZE, DEFAULT_UI_FONT_SIZE, DEFAULT_WRAP_WIDTH,
    MAX_FONT_SIZE, MAX_WRAP_WIDTH, MIN_FONT_SIZE, MIN_WRAP_WIDTH,
};
use crate::theme::{ChunkVisual, Palette, ThemeId};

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
struct SectionInteraction {
    input_active: bool,
    slider_dragging: bool,
}

pub struct SettingsDialog {
    pub open: bool,
    font_tab: FontSlot,
    catalog: Option<FontCatalog>,
    scan_rx: Option<Receiver<Result<FontCatalog, String>>>,
    scan_error: Option<String>,
    font_errors: [Option<String>; 3],
    font_queries: [String; 3],
    config_path_label: String,
}

impl Default for SettingsDialog {
    fn default() -> Self {
        let config_path_label = settings_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(unavailable: no absolute XDG_CONFIG_HOME or HOME)".into());
        Self {
            open: false,
            font_tab: FontSlot::Editor,
            catalog: None,
            scan_rx: None,
            scan_error: None,
            font_errors: [None, None, None],
            font_queries: [String::new(), String::new(), String::new()],
            config_path_label,
        }
    }
}

impl SettingsDialog {
    pub fn open(&mut self, ctx: &egui::Context) {
        self.open = true;
        if self.catalog.is_none() && self.scan_rx.is_none() {
            self.scan_rx = Some(spawn_font_scan(ctx.clone()));
        }
    }

    pub fn known_fonts(&self, slot: FontSlot) -> Option<&[SystemFont]> {
        self.catalog.as_ref().map(|c| c.for_slot(slot))
    }

    pub fn set_font_error(&mut self, slot: FontSlot, err: Option<String>) {
        self.font_errors[slot.index()] = err;
    }

    fn poll_font_scan(&mut self) {
        let Some(rx) = &self.scan_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(catalog)) => {
                self.scan_rx = None;
                self.scan_error = None;
                self.catalog = Some(catalog);
            }
            Ok(Err(err)) => {
                self.scan_rx = None;
                self.scan_error = Some(err);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.scan_rx = None;
                self.scan_error = Some("Font discovery thread terminated unexpectedly.".into());
            }
        }
    }

    /// Renders the Settings dialog and returns `true` while any slider
    /// is actively dragged so disk persistence can wait until the drag finishes.
    pub fn show(&mut self, ctx: &egui::Context, settings: &mut Settings, palette: &Palette) -> bool {
        if !self.open {
            return false;
        }
        self.poll_font_scan();
        let popup_was_open = ctx.memory(|m| m.any_popup_open());
        let body_pt = ctx
            .style()
            .text_styles
            .get(&TextStyle::Body)
            .map_or(DEFAULT_UI_FONT_SIZE, |f| f.size);
        let chrome_h = body_pt * 4.5 + 72.0;
        let max_body_h = (ctx.screen_rect().height() - chrome_h).max(100.0);
        let max_win_w = (ctx.screen_rect().width() - 40.0).max(320.0);
        let mut keep_open = true;
        let mut filter_active = false;
        let mut slider_dragging = false;

        Window::new("Settings")
            .id(Id::new("meldrs_settings_window"))
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .max_width(max_win_w)
            .open(&mut keep_open)
            .show(ctx, |ui| {
                ui.set_min_width(440.0f32.min(max_win_w - 20.0));
                ScrollArea::vertical()
                    .id_salt("settings_dialog_body")
                    .max_height(max_body_h)
                    .show(ui, |ui| {
                        show_theme_picker(ui, &mut settings.theme);
                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(8.0);
                        let editor = show_editor_diff_section(ui, settings);
                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(8.0);
                        let font = self.show_font_section(ui, settings, palette);
                        filter_active = editor.input_active || font.input_active;
                        slider_dragging = editor.slider_dragging || font.slider_dragging;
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

        const ESC: &[(egui::Modifiers, Key, ())] = &[(egui::Modifiers::NONE, Key::Escape, ())];
        let close_via_esc = !popup_was_open
            && !filter_active
            && ctx.memory(|m| m.focused()).is_none()
            && ctx.input_mut(|i| crate::consume_exact_binding(i, ESC).is_some());
        if !keep_open || close_via_esc {
            self.open = false;
        }
        slider_dragging
    }

    fn show_font_section(
        &mut self,
        ui: &mut Ui,
        settings: &mut Settings,
        palette: &Palette,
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
            fonts: self.catalog.as_ref().map(|c| c.for_slot(slot)),
            scanning: self.scan_rx.is_some(),
            scan_error: self.scan_error.as_deref(),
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
                    settings.wrap_lines.then_some(settings.wrap_width),
                    palette,
                ),
                FontSlot::Tree => show_tree_preview(ui, *font_size, palette),
                FontSlot::Ui => show_ui_preview(ui, palette),
            }
            SectionInteraction {
                input_active: filter_active || slider.input_active,
                slider_dragging: slider.slider_dragging,
            }
        })
        .inner
    }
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
                .add_enabled(selected_family.is_some(), egui::Button::new("Default"))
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
            let (rect, resp) = ui.allocate_exact_size(vec2(214.0, 26.0), egui::Sense::click());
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

fn show_editor_diff_section(ui: &mut Ui, settings: &mut Settings) -> SectionInteraction {
    ui.label(RichText::new("Editor & Diff").strong());
    ui.add_space(4.0);
    ui.checkbox(&mut settings.show_line_numbers, "Show line numbers");
    ui.horizontal(|ui| {
        ui.checkbox(&mut settings.wrap_lines, "Wrap lines");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(
                    settings.wrap_lines && settings.wrap_width != DEFAULT_WRAP_WIDTH,
                    egui::Button::new("Reset"),
                )
                .clicked()
            {
                settings.wrap_width = DEFAULT_WRAP_WIDTH;
            }
        });
    });
    let wrap_slider = ui
        .add_enabled_ui(settings.wrap_lines, |ui| {
            ui.horizontal(|ui| {
                ui.label("Wrap width");
                ui.spacing_mut().slider_width = (ui.available_width() - 104.0).clamp(100.0, 220.0);
                let resp = ui.add(
                    Slider::new(&mut settings.wrap_width, MIN_WRAP_WIDTH..=MAX_WRAP_WIDTH)
                        .suffix(" cols"),
                );
                SectionInteraction {
                    input_active: resp.has_focus() || resp.lost_focus(),
                    slider_dragging: resp.dragged(),
                }
            })
            .inner
        })
        .inner;
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Ignore whitespace");
        ComboBox::from_id_salt("settings_whitespace_combo")
            .selected_text(settings.file_diff.ignore_whitespace.label())
            .width(240.0)
            .show_ui(ui, |ui| {
                for mode in WhitespaceMode::ALL {
                    ui.selectable_value(
                        &mut settings.file_diff.ignore_whitespace,
                        mode,
                        mode.label(),
                    );
                }
            });
    });
    wrap_slider
}

fn show_font_size_row(ui: &mut Ui, font_size: &mut f32, default_size: f32) -> SectionInteraction {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Font size").strong());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(
                    (*font_size - default_size).abs() > f32::EPSILON,
                    egui::Button::new("Reset"),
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
            input_active: resp.has_focus() || resp.lost_focus(),
            slider_dragging: resp.dragged(),
        }
    })
    .inner
}

fn show_editor_preview(
    ui: &mut Ui,
    font_size: f32,
    show_line_numbers: bool,
    wrap_width: Option<usize>,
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
        .stroke(Stroke::new(1.0, palette.gutter_border))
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
            for (num, text, visual) in rows {
                let segments: Vec<&str> = match wrap_width {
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
