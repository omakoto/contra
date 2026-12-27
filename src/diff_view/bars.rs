use eframe::egui::{
    self, vec2, Align, Button, ComboBox, Id, Key, Layout, Modifiers, Pos2, Rect, RichText,
    Stroke, StrokeKind, Ui,
};

use crate::editor_pane::EditorPane;
use crate::fonts::{FontCatalogState, FontSlot};
use crate::git_vcs::format_byte_size;
use crate::markdown_view::MarkdownCache;
use crate::settings::{DiffPaneSplits, DEFAULT_UI_FONT_SIZE};
use crate::syntax::{selectable_syntaxes, SyntaxSelection, PLAIN_TEXT_SYNTAX_NAME};
use crate::theme::{DiffColorStrength, Palette, ThemeId};

use super::link_map::{DIFFMAP_WIDTH, LINK_MAP_WIDTH};
use super::loader::PaneLfsState;
use super::{ChunkShortcut, TabShortcut};

pub(super) const DIFF_FONT_SIZE_PRESETS: &[f32] = &[
    8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 18.0, 20.0, 22.0, 24.0, 28.0, 32.0,
];
const WRAP_WIDTH_PRESETS: &[usize] = &[80, 100, 120, 160];

/// Global appearance and wrapping controls exposed in the diff view toolbars.
pub struct DiffAppearance<'a> {
    pub theme: &'a mut ThemeId,
    pub diff_color_strength: &'a mut DiffColorStrength,
    pub font_family: &'a mut Option<String>,
    pub font_size: &'a mut f32,
    pub wrap_lines: &'a mut bool,
    pub wrap_to_window: &'a mut bool,
    pub wrap_width: &'a mut usize,
    pub syntax_highlight: &'a mut bool,
    /// Persisted positions of the draggable bars between panes.
    pub pane_splits: &'a mut DiffPaneSplits,
    pub font_catalog: &'a FontCatalogState,
    pub markdown_cache: &'a mut MarkdownCache,
}

/// Width shared by all editor panes once the overview maps and link maps are subtracted.
pub(super) fn pane_area_width(full_width: f32, pane_count: usize, show_overview_map: bool) -> f32 {
    let map_w = if show_overview_map { DIFFMAP_WIDTH } else { 0.0 };
    let link_count = pane_count.saturating_sub(1);
    (full_width - map_w * 2.0 - LINK_MAP_WIDTH * link_count as f32).max(0.0)
}

fn equal_pane_splits(pane_count: usize) -> Vec<f32> {
    (1..pane_count).map(|i| i as f32 / pane_count as f32).collect()
}

/// Resolves the requested bar positions (cumulative fractions of `avail`) into
/// positions that keep every pane at least `min_pane_w` wide. Falls back to an
/// even split when the request is malformed or the panes cannot all fit.
pub(super) fn effective_pane_splits(
    requested: &[f32],
    pane_count: usize,
    avail: f32,
    min_pane_w: f32,
) -> Vec<f32> {
    if pane_count < 2
        || requested.len() != pane_count - 1
        || requested.iter().any(|s| !s.is_finite())
        || avail <= 0.0
        || min_pane_w * pane_count as f32 > avail
    {
        return equal_pane_splits(pane_count);
    }
    let min_frac = (min_pane_w / avail).max(0.0);
    let mut splits = requested.to_vec();
    // Forward pass enforces the minimum to the left of each bar, backward pass the
    // minimum to the right; since all minimums fit, the backward pass cannot undo
    // the forward pass's guarantees.
    let mut prev = 0.0_f32;
    for s in splits.iter_mut() {
        *s = s.max(prev + min_frac);
        prev = *s;
    }
    let mut next = 1.0_f32;
    for s in splits.iter_mut().rev() {
        *s = s.min(next - min_frac);
        next = *s;
    }
    splits
}

/// Moves bar `bar` to `target` (a fraction of the pane area), clamped between its
/// neighbours so neither adjacent pane shrinks below `min_pane_w`.
pub(super) fn drag_pane_split(
    splits: &mut [f32],
    bar: usize,
    target: f32,
    avail: f32,
    min_pane_w: f32,
) {
    if bar >= splits.len() || avail <= 0.0 || !target.is_finite() {
        return;
    }
    let min_frac = min_pane_w / avail;
    let lo = if bar == 0 { 0.0 } else { splits[bar - 1] } + min_frac;
    let hi = splits.get(bar + 1).copied().unwrap_or(1.0) - min_frac;
    if lo <= hi {
        splits[bar] = target.clamp(lo, hi);
    }
}

pub(super) fn compute_diff_layout(
    full: Rect,
    pane_count: usize,
    show_overview_map: bool,
    splits: &[f32],
    min_pane_w: f32,
) -> (Rect, Rect, Vec<Rect>, Vec<Rect>) {
    let link_count = pane_count - 1;
    let map_w = if show_overview_map { DIFFMAP_WIDTH } else { 0.0 };
    let avail = pane_area_width(full.width(), pane_count, show_overview_map);
    let pane_widths: Vec<f32> = if min_pane_w * pane_count as f32 > avail {
        // Too narrow for every pane's minimum: split evenly and let the panes overflow
        // rather than collapsing them to nothing.
        vec![(avail / pane_count as f32).max(min_pane_w); pane_count]
    } else {
        let splits = effective_pane_splits(splits, pane_count, avail, min_pane_w);
        let mut prev = 0.0_f32;
        splits
            .iter()
            .chain(std::iter::once(&1.0))
            .map(|&s| {
                let w = (s - prev) * avail;
                prev = s;
                w
            })
            .collect()
    };
    let left_map = Rect::from_min_size(full.min, vec2(map_w, full.height()));
    let right_map = Rect::from_min_size(
        Pos2::new(full.max.x - map_w, full.min.y),
        vec2(map_w, full.height()),
    );
    let mut pane_rects = Vec::with_capacity(pane_count);
    let mut link_rects = Vec::with_capacity(link_count);
    let mut cursor_x = left_map.max.x;
    for (i, &pane_w) in pane_widths.iter().enumerate() {
        pane_rects.push(Rect::from_min_size(Pos2::new(cursor_x, full.min.y), vec2(pane_w, full.height())));
        cursor_x += pane_w;
        if i < link_count {
            link_rects.push(Rect::from_min_size(
                Pos2::new(cursor_x, full.min.y),
                vec2(LINK_MAP_WIDTH, full.height()),
            ));
            cursor_x += LINK_MAP_WIDTH;
        }
    }
    (left_map, right_map, pane_rects, link_rects)
}

pub(super) fn pane_side_name(pane_count: usize, idx: usize) -> &'static str {
    match (pane_count, idx) {
        (3, 0) => "Left",
        (3, 1) => "Middle",
        (3, 2) => "Right",
        (_, 0) => "Left",
        _ => "Right",
    }
}

pub(super) struct PaneHeaderOutput {
    pub(super) editor_rect: Rect,
    pub(super) ext_clicked: bool,
    pub(super) markdown_toggled: bool,
    pub(super) picked_syntax: Option<SyntaxSelection>,
    pub(super) toggled_lfs: Option<bool>,
}

pub(super) fn format_size_with_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format_byte_size(bytes)
    } else {
        format!("{} ({bytes} bytes)", format_byte_size(bytes))
    }
}

#[allow(clippy::too_many_arguments)]
fn show_pane_lfs_checkbox(
    ui: &mut Ui,
    tab_id: Id,
    pane_idx: usize,
    pane: &EditorPane,
    lfs_state: &PaneLfsState,
    save_as_open: bool,
    fetching_lfs: bool,
    pane_width: f32,
) -> Option<bool> {
    let info = lfs_state.info.as_ref()?;
    let mut checked = lfs_state.requested_content;
    let enabled = !pane.loading && !pane.buf.is_dirty() && !save_as_open && !fetching_lfs;
    let size_text = format_size_with_bytes(info.pointer.size);
    let enabled_tip = if checked && lfs_state.content_loaded {
        format!(
            "Showing Git LFS content from local cache (uncheck to view raw LFS pointer)\nOID: sha256:{}\nSize: {size_text}",
            info.pointer.oid,
        )
    } else if checked {
        format!(
            "Git LFS object unavailable in local cache; showing raw LFS pointer (uncheck to dismiss or press Ctrl+R after 'git lfs fetch')\nOID: sha256:{}\nSize: {size_text}",
            info.pointer.oid,
        )
    } else {
        format!(
            "Show actual Git LFS content (read-only; prompts before fetching if not cached locally)\nOID: sha256:{}\nSize: {size_text}",
            info.pointer.oid,
        )
    };
    let disabled_tip = if fetching_lfs && pane.loading {
        "Fetching Git LFS object... (press Escape to cancel)"
    } else if fetching_lfs {
        "Wait for the current Git LFS fetch to finish (or press Escape to cancel)"
    } else if pane.loading {
        "Loading..."
    } else if pane.buf.is_dirty() {
        "Save or discard unsaved edits before viewing Git LFS content"
    } else {
        "Close the Save As dialog before toggling Git LFS content"
    };
    let label = if pane_width < 420.0 * toolbar_ui_scale(ui) {
        "LFS"
    } else {
        "LFS content"
    };
    let mut toggled = None;
    ui.push_id(tab_id.with(("pane_lfs", pane_idx)), |ui| {
        ui.spacing_mut().button_padding.y = 1.0;
        let resp = ui
            .add_enabled(
                enabled,
                egui::Checkbox::new(&mut checked, RichText::new(label).small()),
            )
            .on_hover_text(enabled_tip)
            .on_disabled_hover_text(disabled_tip);
        if resp.changed() {
            toggled = Some(checked);
        }
    });
    toggled
}

#[allow(clippy::too_many_arguments)]
fn show_pane_syntax_combo(
    ui: &mut Ui,
    tab_id: Id,
    pane_idx: usize,
    pane: &EditorPane,
    syntax_highlight: bool,
    defer_syntax: bool,
    pane_width: f32,
    has_lfs_checkbox: bool,
    palette: &Palette,
) -> Option<SyntaxSelection> {
    let mut picked_syntax = None;
    let current_sel = pane.syntax.selection();
    let resolve_syntax = (syntax_highlight && !defer_syntax) || pane.syntax.has_resolved_target();
    let active_name = match current_sel {
        SyntaxSelection::PlainText => PLAIN_TEXT_SYNTAX_NAME,
        SyntaxSelection::Auto if !resolve_syntax => "Auto",
        SyntaxSelection::Auto | SyntaxSelection::Syntax(_) => pane.syntax.syntax_name(),
    };
    let combo_label = if syntax_highlight {
        active_name.to_owned()
    } else {
        format!("{active_name} (off)")
    };
    let mut combo_rich = RichText::new(combo_label).small();
    if !syntax_highlight {
        combo_rich = combo_rich.color(palette.muted);
    }
    let width_cap = if has_lfs_checkbox {
        (pane_width * 0.28).max(60.0)
    } else {
        (pane_width * 0.36).max(68.0)
    };
    let combo_w = (118.0 * toolbar_ui_scale(ui)).min(width_cap);
    let syntax_tooltip = if !syntax_highlight {
        "Syntax highlighting is disabled (selecting Auto or a language enables it). Applies to all panes in this tab."
            .to_owned()
    } else if current_sel == SyntaxSelection::Auto && !resolve_syntax {
        "Syntax: Auto (pending). Click to change for all panes in this tab.".to_owned()
    } else if current_sel == SyntaxSelection::Auto {
        format!("Syntax: {active_name} (auto-detected). Click to change for all panes in this tab.")
    } else {
        format!("Syntax: {active_name} (manual). Click to change for all panes in this tab.")
    };
    ui.scope(|ui| {
        ui.spacing_mut().button_padding.y = 1.0;
        ComboBox::from_id_salt(tab_id.with(("pane_syntax", pane_idx)))
            .selected_text(combo_rich)
            .width(combo_w)
            .height(320.0)
            .truncate()
            .show_ui(ui, |ui| {
                let load_catalog = !defer_syntax || pane.syntax.has_resolved_target();
                let auto_label = if load_catalog {
                    format!("Auto ({})", pane.syntax.detected_syntax_name())
                } else {
                    "Auto".to_owned()
                };
                if ui
                    .selectable_label(current_sel == SyntaxSelection::Auto, auto_label)
                    .clicked()
                {
                    picked_syntax = Some(SyntaxSelection::Auto);
                }
                if ui
                    .selectable_label(
                        current_sel == SyntaxSelection::PlainText,
                        PLAIN_TEXT_SYNTAX_NAME,
                    )
                    .clicked()
                {
                    picked_syntax = Some(SyntaxSelection::PlainText);
                }
                if load_catalog {
                    ui.separator();
                    for info in selectable_syntaxes() {
                        let target = SyntaxSelection::Syntax(info.index);
                        if ui.selectable_label(current_sel == target, info.name).clicked() {
                            picked_syntax = Some(target);
                        }
                    }
                }
            })
            .response
            .on_hover_text(syntax_tooltip);
    });
    picked_syntax
}

pub(super) fn pane_header_height(ui: &Ui) -> f32 {
    let small_h = ui.text_style_height(&egui::TextStyle::Small);
    (small_h + 10.0)
        .max(ui.spacing().interact_size.y + 6.0)
        .max(24.0)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn show_pane_header(
    ui: &mut Ui,
    tab_id: Id,
    pane_idx: usize,
    pane: &EditorPane,
    lfs_state: &PaneLfsState,
    save_as_open: bool,
    fetching_lfs: bool,
    focused: bool,
    syntax_highlight: bool,
    defer_syntax: bool,
    markdown_preview: Option<bool>,
    area: Rect,
    palette: &Palette,
) -> PaneHeaderOutput {
    let header_h = pane_header_height(ui);
    let header_rect = Rect::from_min_size(area.min, vec2(area.width(), header_h));
    ui.painter().rect_filled(header_rect, 0.0, palette.gutter_bg);
    ui.painter().rect_stroke(
        header_rect,
        0.0,
        Stroke::new(1.0_f32, palette.gutter_border),
        StrokeKind::Inside,
    );
    let mut header_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(header_rect.shrink2(vec2(6.0, 0.0)))
            .layout(Layout::right_to_left(Align::Center)),
    );
    header_ui.set_clip_rect(header_rect.intersect(ui.clip_rect()));
    let mut ext_clicked = false;
    let mut markdown_toggled = false;

    let has_path = pane.path.is_some();
    let ext_resp = header_ui
        .add_enabled(has_path, Button::new(RichText::new("Ext").small()).small())
        .on_hover_text("Open file in external editor")
        .on_disabled_hover_text("No file on disk to open externally");
    if ext_resp.clicked() {
        ext_clicked = true;
    }

    if let Some(preview_on) = markdown_preview {
        let md_resp = header_ui
            .add(Button::selectable(preview_on, RichText::new("MD").small()).small())
            .on_hover_text(if preview_on {
                "Switch this pane back to raw diff editor"
            } else {
                "Preview rendered Markdown in this pane"
            });
        if md_resp.clicked() {
            markdown_toggled = true;
        }
    }

    let picked_syntax = show_pane_syntax_combo(
        &mut header_ui,
        tab_id,
        pane_idx,
        pane,
        syntax_highlight,
        defer_syntax,
        area.width(),
        lfs_state.info.is_some() || markdown_preview.is_some(),
        palette,
    );

    let toggled_lfs = show_pane_lfs_checkbox(
        &mut header_ui,
        tab_id,
        pane_idx,
        pane,
        lfs_state,
        save_as_open,
        fetching_lfs,
        area.width(),
    );

    if markdown_preview != Some(true) {
        header_ui.label(
            RichText::new(format!(
                "Ln {}, Col {}",
                pane.cursor.line + 1,
                pane.cursor.col + 1,
            ))
            .small()
            .color(palette.muted),
        );
    }

    header_ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        if pane.read_only {
            ui.label(RichText::new("[RO]").small().color(palette.muted));
        }
        let mut title = String::new();
        if pane.buf.is_dirty() {
            title.push('*');
        }
        title.push_str(&pane.label);
        if let (Some(src), Some(dst)) = (&pane.path, &pane.save_path) {
            if src != dst {
                title.push_str(&format!(" -> {}", crate::path_display_name(dst)));
            }
        }
        let mut rich = RichText::new(title).small();
        if focused {
            rich = rich.strong();
        }
        let label_resp = ui.add(egui::Label::new(rich).truncate());
        if let Some(path) = &pane.path {
            label_resp.on_hover_text(path.display().to_string());
        }
    });

    let mut top = header_rect.max.y;
    if let Some(notice) = &pane.notice {
        let banner_h = 22.0;
        let banner_rect = Rect::from_min_size(Pos2::new(area.min.x, top), vec2(area.width(), banner_h));
        ui.painter()
            .rect_filled(banner_rect, 0.0, crate::theme::translucent(210, 140, 32, 48));
        let mut banner_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(banner_rect.shrink2(vec2(6.0, 0.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        banner_ui
            .add(
                egui::Label::new(RichText::new(notice).small().color(palette.status_error))
                    .truncate(),
            )
            .on_hover_text(notice);
        top = banner_rect.max.y;
    }
    PaneHeaderOutput {
        editor_rect: Rect::from_min_max(Pos2::new(area.min.x, top), area.max),
        ext_clicked,
        markdown_toggled,
        picked_syntax,
        toggled_lfs,
    }
}

fn parse_positive_1based(s: &str) -> Option<usize> {
    let s = s.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: usize = s.parse().ok()?;
    value.checked_sub(1)
}

/// Parses a 1-based `line` or `line:col` specification into 0-based indices.
pub(super) fn parse_goto_line_spec(input: &str) -> Option<(usize, Option<usize>)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split(':');
    let line = parse_positive_1based(parts.next()?)?;
    let col = match parts.next() {
        None => None,
        Some(col_str) => {
            if parts.next().is_some() {
                return None;
            }
            Some(parse_positive_1based(col_str)?)
        }
    };
    Some((line, col))
}

pub(super) fn poll_tab_shortcut(ui: &Ui, bar_input_focused: bool) -> Option<TabShortcut> {
    if crate::refresh_shortcut_pressed(ui) {
        return Some(TabShortcut::Refresh);
    }
    const NONE: Modifiers = Modifiers::NONE;
    const SHIFT: Modifiers = Modifiers::SHIFT;
    const CMD: Modifiers = Modifiers::COMMAND;
    const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
    const ALT: Modifiers = Modifiers::ALT;
    const ALT_SHIFT: Modifiers = Modifiers::ALT.plus(Modifiers::SHIFT);

    const ALWAYS_BINDINGS: &[(Modifiers, Key, TabShortcut)] = &[
        (CMD, Key::F, TabShortcut::Find),
        (CMD, Key::H, TabShortcut::Replace),
        (CMD, Key::G, TabShortcut::GotoLine),
        (NONE, Key::F3, TabShortcut::FindNext(false)),
        (SHIFT, Key::F3, TabShortcut::FindNext(true)),
        (CMD, Key::S, TabShortcut::Save),
        (CMD_SHIFT, Key::S, TabShortcut::SaveAs),
        (CMD_SHIFT, Key::L, TabShortcut::SaveAll),
        (ALT, Key::E, TabShortcut::OpenExternal),
    ];
    const PANE_BINDINGS: &[(Modifiers, Key, TabShortcut)] = &[
        (NONE, Key::Escape, TabShortcut::StopAction),
        (NONE, Key::F9, TabShortcut::ToggleOverviewMap),
        (CMD, Key::D, TabShortcut::StepChange(1)),
        (CMD, Key::E, TabShortcut::StepChange(-1)),
        (CMD, Key::I, TabShortcut::StepConflict(-1)),
        (CMD, Key::J, TabShortcut::StepConflict(-1)),
        (CMD, Key::K, TabShortcut::StepConflict(1)),
        (ALT, Key::ArrowDown, TabShortcut::StepChange(1)),
        (ALT, Key::ArrowUp, TabShortcut::StepChange(-1)),
        (ALT, Key::PageDown, TabShortcut::StepPane(1)),
        (ALT, Key::PageUp, TabShortcut::StepPane(-1)),
        (ALT, Key::ArrowLeft, TabShortcut::Chunk(ChunkShortcut::PushLeft)),
        (ALT, Key::ArrowRight, TabShortcut::Chunk(ChunkShortcut::PushRight)),
        (ALT_SHIFT, Key::ArrowLeft, TabShortcut::Chunk(ChunkShortcut::PullLeft)),
        (ALT_SHIFT, Key::ArrowRight, TabShortcut::Chunk(ChunkShortcut::PullRight)),
        (ALT, Key::OpenBracket, TabShortcut::Chunk(ChunkShortcut::CopyLeftUp)),
        (ALT, Key::CloseBracket, TabShortcut::Chunk(ChunkShortcut::CopyRightUp)),
        (ALT, Key::Semicolon, TabShortcut::Chunk(ChunkShortcut::CopyLeftDown)),
        (ALT, Key::Quote, TabShortcut::Chunk(ChunkShortcut::CopyRightDown)),
        (ALT, Key::Delete, TabShortcut::Chunk(ChunkShortcut::Delete)),
        (ALT, Key::Backslash, TabShortcut::SwapPanes),
        (ALT, Key::M, TabShortcut::ToggleMarkdownPreview),
    ];

    ui.input_mut(|i| {
        crate::consume_exact_binding(i, ALWAYS_BINDINGS).or_else(|| {
            (!bar_input_focused)
                .then(|| crate::consume_exact_binding(i, PANE_BINDINGS))
                .flatten()
        })
    })
}


pub(super) fn wrap_toolbar_label(wrap_lines: bool, wrap_to_window: bool, wrap_width: usize) -> String {
    if !wrap_lines {
        "Wrap: Off".into()
    } else if wrap_to_window {
        "Wrap: Window".into()
    } else {
        format!("Wrap: {wrap_width}")
    }
}

pub(super) fn wrap_width_options(current: usize) -> Vec<usize> {
    let mut widths = Vec::with_capacity(WRAP_WIDTH_PRESETS.len() + 1);
    let mut inserted_current = WRAP_WIDTH_PRESETS.contains(&current);
    for &preset in WRAP_WIDTH_PRESETS {
        if !inserted_current && current < preset {
            widths.push(current);
            inserted_current = true;
        }
        widths.push(preset);
    }
    if !inserted_current {
        widths.push(current);
    }
    widths
}

pub(super) fn show_wrap_toolbar_combo(ui: &mut Ui, id: Id, appearance: &mut DiffAppearance<'_>) {
    show_toolbar_combo(ui, 120.0, |ui, width| {
        let label = wrap_toolbar_label(
            *appearance.wrap_lines,
            *appearance.wrap_to_window,
            *appearance.wrap_width,
        );
        ComboBox::from_id_salt(id.with("wrap_mode"))
            .selected_text(label)
            .width(width)
            .truncate()
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(!*appearance.wrap_lines, "Off")
                    .on_hover_text("Do not wrap long lines")
                    .clicked()
                {
                    *appearance.wrap_lines = false;
                }
                if ui
                    .selectable_label(
                        *appearance.wrap_lines && *appearance.wrap_to_window,
                        "Window width",
                    )
                    .on_hover_text("Wrap lines dynamically to fit each diff pane's visible width")
                    .clicked()
                {
                    *appearance.wrap_lines = true;
                    *appearance.wrap_to_window = true;
                }
                ui.separator();
                for cols in wrap_width_options(*appearance.wrap_width) {
                    let selected = *appearance.wrap_lines
                        && !*appearance.wrap_to_window
                        && *appearance.wrap_width == cols;
                    if ui
                        .selectable_label(selected, format!("{cols} columns"))
                        .clicked()
                    {
                        *appearance.wrap_lines = true;
                        *appearance.wrap_to_window = false;
                        *appearance.wrap_width = cols;
                    }
                }
            })
            .response
            .on_hover_text("Line wrapping: Off, Window width, or fixed column width");
    });
}

pub(super) fn format_font_size(size: f32) -> String {
    if (size - size.round()).abs() < 0.05 {
        format!("{:.0} pt", size.round())
    } else {
        format!("{size:.1} pt")
    }
}

pub(super) fn font_size_options(current: f32) -> Vec<f32> {
    let mut sizes = Vec::with_capacity(DIFF_FONT_SIZE_PRESETS.len() + 1);
    let mut inserted_current = DIFF_FONT_SIZE_PRESETS
        .iter()
        .any(|&preset| (preset - current).abs() < 0.05);
    for &preset in DIFF_FONT_SIZE_PRESETS {
        if !inserted_current && current < preset {
            sizes.push(current);
            inserted_current = true;
        }
        sizes.push(preset);
    }
    if !inserted_current {
        sizes.push(current);
    }
    sizes
}

fn toolbar_ui_scale(ui: &Ui) -> f32 {
    let body_pt = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Body)
        .map_or(DEFAULT_UI_FONT_SIZE, |f| f.size);
    (body_pt / DEFAULT_UI_FONT_SIZE).max(1.0)
}

/// Allocates a fixed-width horizontal slot inside `ui.horizontal_wrapped` so egui's
/// `ComboBox` wraps cleanly onto the next row when space runs out and `.truncate()`
/// bounds label width to the slot width rather than expanding to the full row.
pub(super) fn show_toolbar_combo<R>(
    ui: &mut Ui,
    base_width: f32,
    add_contents: impl FnOnce(&mut Ui, f32) -> R,
) -> R {
    let width = (base_width * toolbar_ui_scale(ui)).min(ui.max_rect().width().max(64.0));
    ui.allocate_ui_with_layout(
        vec2(width, ui.spacing().interact_size.y),
        Layout::left_to_right(Align::Center),
        |ui| add_contents(ui, width),
    )
    .inner
}

/// Groups a toolbar label with its fixed-width `ComboBox` inside a single wrapped
/// item so the label never splits across lines or separates from its dropdown when
/// `ui.horizontal_wrapped` wraps to a new row.
fn show_labeled_toolbar_combo<R>(
    ui: &mut Ui,
    label: &str,
    base_combo_width: f32,
    palette: &Palette,
    add_contents: impl FnOnce(&mut Ui, f32) -> R,
) -> R {
    let combo_width =
        (base_combo_width * toolbar_ui_scale(ui)).min(ui.max_rect().width().max(64.0));
    let font_id = egui::TextStyle::Body.resolve(ui.style());
    let label_width = ui
        .fonts_mut(|f| {
            f.layout_no_wrap(label.to_owned(), font_id, palette.muted)
                .size()
                .x
        })
        .ceil();
    let spacing = ui.spacing().item_spacing.x;
    let total_width =
        (label_width + spacing + combo_width + 4.0).min(ui.max_rect().width().max(64.0));
    let bounded_combo_width = (total_width - label_width - spacing).clamp(48.0, combo_width);
    ui.allocate_ui_with_layout(
        vec2(total_width, ui.spacing().interact_size.y),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add(egui::Label::new(RichText::new(label).color(palette.muted)).extend());
            add_contents(ui, bounded_combo_width)
        },
    )
    .inner
}

pub(super) fn show_appearance_controls(
    ui: &mut Ui,
    id: Id,
    appearance: &mut DiffAppearance<'_>,
    palette: &Palette,
) {
    show_labeled_toolbar_combo(ui, "Theme:", 144.0, palette, |ui, width| {
        ComboBox::from_id_salt(id.with("theme"))
            .selected_text(appearance.theme.label())
            .width(width)
            .truncate()
            .show_ui(ui, |ui| {
                for &theme_id in ThemeId::ALL {
                    ui.selectable_value(appearance.theme, theme_id, theme_id.label());
                }
            })
            .response
            .on_hover_text("Color theme for the application and diff panes");
    });

    show_labeled_toolbar_combo(ui, "Diff colors:", 92.0, palette, |ui, width| {
        ComboBox::from_id_salt(id.with("diff_color_strength"))
            .selected_text(appearance.diff_color_strength.label())
            .width(width)
            .truncate()
            .show_ui(ui, |ui| {
                for &strength in DiffColorStrength::ALL {
                    ui.selectable_value(appearance.diff_color_strength, strength, strength.label())
                        .on_hover_text(strength.description());
                }
            })
            .response
            .on_hover_text("Strength of diff highlight backgrounds (Subtle, Medium, or Strong)");
    });

    show_labeled_toolbar_combo(ui, "Font:", 180.0, palette, |ui, width| {
        let font_label = appearance
            .font_family
            .as_deref()
            .unwrap_or("Default font");
        ComboBox::from_id_salt(id.with("font_family"))
            .selected_text(font_label)
            .width(width)
            .height(320.0)
            .truncate()
            .show_ui(ui, |ui| {
                let is_default = appearance.font_family.is_none();
                if ui
                    .selectable_label(is_default, "Default (built-in monospace)")
                    .clicked()
                {
                    *appearance.font_family = None;
                }
                let selected_lower = appearance.font_family.as_deref().map(str::to_lowercase);
                let fonts = appearance.font_catalog.fonts_for(FontSlot::Editor);
                let in_list = fonts.zip(selected_lower.as_deref()).is_some_and(|(list, sel)| {
                    list.iter().any(|f| f.family.to_lowercase() == sel)
                });
                if let Some(custom) = appearance.font_family.as_deref().filter(|_| !in_list) {
                    let _ = ui.selectable_label(true, custom);
                }
                if appearance.font_catalog.is_scanning() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Scanning system fonts...").color(palette.muted));
                    });
                } else if let Some(fonts) = fonts {
                    for font in fonts {
                        let selected =
                            selected_lower.as_deref() == Some(font.family.to_lowercase().as_str());
                        if ui.selectable_label(selected, &font.family).clicked() {
                            *appearance.font_family = Some(font.family.clone());
                        }
                    }
                }
                if let Some(err) = appearance.font_catalog.scan_error() {
                    ui.label(RichText::new(err).small().color(palette.status_error));
                }
            })
            .response
            .on_hover_text("Monospace font family for diff text");
    });

    show_labeled_toolbar_combo(ui, "Size:", 68.0, palette, |ui, width| {
        ComboBox::from_id_salt(id.with("font_size"))
            .selected_text(format_font_size(*appearance.font_size))
            .width(width)
            .truncate()
            .show_ui(ui, |ui| {
                for size in font_size_options(*appearance.font_size) {
                    let selected = (*appearance.font_size - size).abs() < 0.05;
                    if ui.selectable_label(selected, format_font_size(size)).clicked() {
                        *appearance.font_size = size;
                    }
                }
            })
            .response
            .on_hover_text("Font size for diff text");
    });

    ui.checkbox(appearance.syntax_highlight, "Syntax highlight")
        .on_hover_text("Enable or disable language syntax highlighting in diff panes");
}

/// Width reserved for `egui::Separator::default()` in a horizontal row.
const TOOLBAR_SEPARATOR_WIDTH: f32 = 6.0;

/// Extra horizontal allowance for the `Cancel` small button's stroke and hover expansion.
const TOOLBAR_BUTTON_STROKE_ALLOWANCE: f32 = 4.0;

const LFS_CANCEL_LABEL: &str = "Cancel";

/// Primary status indicator displayed at the trailing edge of the diff view toolbar.
pub(super) enum ToolbarStatusPrimary {
    FetchingLfs,
    Loading,
    Diffing,
    Summary {
        text: String,
        conflicts: Option<String>,
    },
}

impl ToolbarStatusPrimary {
    fn spinner_label(&self) -> Option<&'static str> {
        match self {
            Self::FetchingLfs => Some("Fetching LFS..."),
            Self::Loading => Some("Loading..."),
            Self::Diffing => Some("Diffing..."),
            Self::Summary { .. } => None,
        }
    }
}

/// Diff toolbar status content that right-aligns inline when space remains on the
/// current toolbar row and wraps onto its own row otherwise so it never overlaps
/// preceding toolbar controls.
pub(super) struct ToolbarStatus<'a> {
    pub(super) primary: &'a ToolbarStatusPrimary,
    pub(super) message: Option<&'a str>,
}

fn muted_status_text(text: &str, palette: &Palette) -> RichText {
    RichText::new(text).color(palette.muted)
}

fn conflict_status_text(text: &str, palette: &Palette) -> RichText {
    RichText::new(text).strong().color(palette.status_conflict)
}

fn transient_status_text(text: &str, palette: &Palette) -> RichText {
    RichText::new(text).color(palette.status_modified)
}

fn show_lfs_cancel_button(ui: &mut Ui, cancel_load: &mut bool) {
    if ui
        .small_button(LFS_CANCEL_LABEL)
        .on_hover_text("Cancel Git LFS fetch (Escape)")
        .clicked()
    {
        *cancel_load = true;
    }
}

fn measure_widget_text_width(
    ui: &Ui,
    text: impl Into<egui::WidgetText>,
    style: egui::TextStyle,
) -> f32 {
    text.into()
        .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, style)
        .size()
        .x
        .ceil()
}

impl ToolbarStatus<'_> {
    fn primary_width(&self, ui: &Ui, palette: &Palette) -> f32 {
        let spacing = ui.spacing().item_spacing.x;
        let spinner_w = ui.spacing().interact_size.y;
        if let Some(label) = self.primary.spinner_label() {
            let label_w = measure_widget_text_width(
                ui,
                muted_status_text(label, palette),
                egui::TextStyle::Body,
            );
            let mut width = spinner_w + spacing + label_w;
            if matches!(self.primary, ToolbarStatusPrimary::FetchingLfs) {
                let cancel_w =
                    measure_widget_text_width(ui, LFS_CANCEL_LABEL, egui::TextStyle::Button)
                        + ui.spacing().button_padding.x * 2.0
                        + TOOLBAR_BUTTON_STROKE_ALLOWANCE;
                width += spacing + cancel_w;
            }
            return width;
        }
        match self.primary {
            ToolbarStatusPrimary::Summary { text, conflicts } => {
                let summary_w = measure_widget_text_width(
                    ui,
                    muted_status_text(text, palette),
                    egui::TextStyle::Body,
                );
                if let Some(conflicts) = conflicts {
                    let conflicts_w = measure_widget_text_width(
                        ui,
                        conflict_status_text(conflicts, palette),
                        egui::TextStyle::Body,
                    );
                    conflicts_w + spacing + summary_w
                } else {
                    summary_w
                }
            }
            ToolbarStatusPrimary::FetchingLfs
            | ToolbarStatusPrimary::Loading
            | ToolbarStatusPrimary::Diffing => unreachable!(),
        }
    }

    fn total_width(&self, ui: &Ui, palette: &Palette) -> f32 {
        let primary_w = self.primary_width(ui, palette);
        if let Some(msg) = self.message {
            let spacing = ui.spacing().item_spacing.x;
            let msg_w = measure_widget_text_width(
                ui,
                transient_status_text(msg, palette),
                egui::TextStyle::Body,
            );
            primary_w + spacing + TOOLBAR_SEPARATOR_WIDTH + spacing + msg_w
        } else {
            primary_w
        }
    }

    fn show_primary_rtl(&self, ui: &mut Ui, palette: &Palette, cancel_load: &mut bool) {
        if let Some(label) = self.primary.spinner_label() {
            if matches!(self.primary, ToolbarStatusPrimary::FetchingLfs) {
                show_lfs_cancel_button(ui, cancel_load);
            }
            ui.label(muted_status_text(label, palette));
            ui.spinner();
            return;
        }
        if let ToolbarStatusPrimary::Summary { text, conflicts } = self.primary {
            ui.label(muted_status_text(text, palette));
            if let Some(conflicts) = conflicts {
                ui.label(conflict_status_text(conflicts, palette));
            }
        }
    }

    fn show_primary_wrapped(&self, ui: &mut Ui, palette: &Palette, cancel_load: &mut bool) {
        ui.horizontal_wrapped(|ui| {
            if let Some(label) = self.primary.spinner_label() {
                ui.spinner();
                ui.add(egui::Label::new(muted_status_text(label, palette)).wrap());
                if matches!(self.primary, ToolbarStatusPrimary::FetchingLfs) {
                    show_lfs_cancel_button(ui, cancel_load);
                }
                return;
            }
            if let ToolbarStatusPrimary::Summary { text, conflicts } = self.primary {
                if let Some(conflicts) = conflicts {
                    ui.add(egui::Label::new(conflict_status_text(conflicts, palette)).wrap());
                }
                ui.add(egui::Label::new(muted_status_text(text, palette)).wrap());
            }
        });
    }

    fn show_rtl(&self, ui: &mut Ui, palette: &Palette, cancel_load: &mut bool) {
        self.show_primary_rtl(ui, palette, cancel_load);
        if let Some(msg) = self.message {
            ui.separator();
            ui.label(transient_status_text(msg, palette));
        }
    }

    /// Renders the status strip right-aligned on the current toolbar row when the
    /// remaining width is wide enough to avoid overlapping earlier controls.
    /// Returns `true` if rendered inline, or `false` when the caller must render
    /// it on a dedicated row below via [`Self::show_wrapped_row`].
    pub(super) fn try_show_inline(
        &self,
        ui: &mut Ui,
        palette: &Palette,
        cancel_load: &mut bool,
    ) -> bool {
        let remaining_w = ui.available_rect_before_wrap().width().max(0.0);
        if self.total_width(ui, palette) > remaining_w {
            return false;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            self.show_rtl(ui, palette, cancel_load);
        });
        true
    }

    /// Renders the status strip on its own row below wrapped toolbar controls.
    /// Right-aligns on a single row when it fits, or splits/wraps cleanly within
    /// narrow viewports so text never overflows past either edge.
    pub(super) fn show_wrapped_row(
        &self,
        ui: &mut Ui,
        palette: &Palette,
        cancel_load: &mut bool,
    ) {
        let row_w = ui.available_width();
        if self.total_width(ui, palette) <= row_w {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    self.show_rtl(ui, palette, cancel_load);
                });
            });
            return;
        }
        if self.primary_width(ui, palette) <= row_w {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    self.show_primary_rtl(ui, palette, cancel_load);
                });
            });
        } else {
            self.show_primary_wrapped(ui, palette, cancel_load);
        }
        if let Some(msg) = self.message {
            ui.add(egui::Label::new(transient_status_text(msg, palette)).wrap());
        }
    }
}
