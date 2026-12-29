use std::sync::Arc;

use eframe::egui::{
    self, text::LayoutJob, vec2, Color32, FontId, Galley, Stroke, TextFormat, Ui,
};

use crate::fonts::TreeFontMetrics;
use crate::git_log::GitLogRow;
use crate::theme::{Palette, ThemeId};

use super::{CommitEditActionState, RowTrigger};

const MAX_COPY_BRANCH_MENU_ITEMS: usize = 8;

pub(super) struct RowPaintState {
    pub(super) is_selected: bool,
    pub(super) is_base: bool,
    pub(super) edit_state: Option<CommitEditActionState>,
    pub(super) open_context_menu: bool,
}

pub(super) struct RowPaintOutcome {
    pub(super) trigger: Option<RowTrigger>,
    pub(super) menu_outcome: crate::context_menu::ContextMenuOutcome,
}

fn row_widget_id(ui: &Ui, row: &GitLogRow) -> egui::Id {
    match row {
        GitLogRow::AndroidRepo(p) => ui.id().with(("android_repo", p)),
        GitLogRow::AllSubmodules => ui.id().with("all_submodules"),
        GitLogRow::LocalChanges => ui.id().with("local_changes"),
        GitLogRow::ParentRepo(p) => ui.id().with(("parent", p)),
        GitLogRow::DirtySubmodule(s) => ui.id().with(("dirty_sub", &s.rel_path)),
        GitLogRow::SubmodulesMenu => ui.id().with("submodules_menu"),
        GitLogRow::Commit(c) => ui.id().with(("commit", c.full_hash.as_str(), c.occurrence)),
        GitLogRow::GraphConnector { line_index, .. } => {
            ui.id().with(("graph_connector", *line_index))
        }
        GitLogRow::Separator { line_index } => ui.id().with(("separator", *line_index)),
    }
}

type PreviewGalleyKey = (u64, u64, ThemeId, u32, u32, u32, u32, u32);
pub(crate) type PreviewGalleyCache = Option<(PreviewGalleyKey, Arc<Galley>)>;

pub(crate) fn cached_preview_galley(
    ui: &Ui,
    cache: &mut PreviewGalleyCache,
    generation: u64,
    font_generation: u64,
    text: &str,
    font_id: &FontId,
    palette: &Palette,
) -> Arc<Galley> {
    let ppp_bits = ui.ctx().pixels_per_point().to_bits();
    let (row_h_bits, glyph_w_bits) = ui.fonts_mut(|f| {
        (
            f.row_height(font_id).to_bits(),
            f.glyph_width(font_id, 'M').to_bits(),
        )
    });
    let key = (
        generation,
        font_generation,
        palette.id,
        palette.text_color_gamma.to_bits(),
        font_id.size.to_bits(),
        ppp_bits,
        row_h_bits,
        glyph_w_bits,
    );
    if let Some((cached_key, galley)) = cache {
        if *cached_key == key {
            return Arc::clone(galley);
        }
    }
    let job = ansi_to_layout_job(text, font_id, palette);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    *cache = Some((key, Arc::clone(&galley)));
    galley
}


fn ansi_color_for_code(code: u8, palette: &Palette) -> Option<Color32> {
    match code {
        30 | 90 => Some(palette.muted),
        31 | 91 => Some(palette.status_deleted),
        32 | 92 => Some(palette.status_added),
        33 | 93 => Some(palette.status_error),
        34 | 94 => Some(palette.status_modified),
        35 | 95 => {
            let magenta = if palette.dark {
                Color32::from_rgb(198, 138, 232)
            } else {
                Color32::from_rgb(142, 68, 173)
            };
            Some(palette.adjust_text_color(magenta))
        }
        36 | 96 => {
            let cyan = if palette.dark {
                Color32::from_rgb(102, 204, 214)
            } else {
                Color32::from_rgb(0, 128, 148)
            };
            Some(palette.adjust_text_color(cyan))
        }
        37 | 97 => Some(palette.editor_text),
        _ => None,
    }
}

fn ansi_256_color(idx: u8, palette: &Palette) -> Color32 {
    const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    match idx {
        0..=7 => ansi_color_for_code(30 + idx, palette).unwrap_or(palette.editor_text),
        8..=15 => ansi_color_for_code(90 + (idx - 8), palette).unwrap_or(palette.editor_text),
        16..=231 => {
            let n = (idx - 16) as usize;
            let r = CUBE_LEVELS[n / 36];
            let g = CUBE_LEVELS[(n % 36) / 6];
            let b = CUBE_LEVELS[n % 6];
            palette.adjust_text_color(Color32::from_rgb(r, g, b))
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            palette.adjust_text_color(Color32::from_rgb(v, v, v))
        }
    }
}

fn parse_sgr_token(tok: &str) -> Option<u16> {
    if tok.is_empty() {
        Some(0)
    } else {
        tok.parse::<u16>().ok()
    }
}

fn apply_sgr_params(params: &str, fg: &mut Color32, dim: &mut bool, palette: &Palette) {
    if params.is_empty() {
        *fg = palette.editor_text;
        *dim = false;
        return;
    }
    let mut iter = params.split(';');
    while let Some(tok) = iter.next() {
        let Some(code) = parse_sgr_token(tok) else {
            continue;
        };
        match code {
            0 => {
                *fg = palette.editor_text;
                *dim = false;
            }
            1 => *dim = false,
            2 => *dim = true,
            22 => *dim = false,
            39 => *fg = palette.editor_text,
            38 => match iter.next().and_then(parse_sgr_token) {
                Some(5) => {
                    if let Some(n) = iter.next().and_then(parse_sgr_token) {
                        *fg = ansi_256_color(n.min(255) as u8, palette);
                    }
                }
                Some(2) => {
                    if let (Some(r), Some(g), Some(b)) = (
                        iter.next().and_then(parse_sgr_token),
                        iter.next().and_then(parse_sgr_token),
                        iter.next().and_then(parse_sgr_token),
                    ) {
                        *fg = palette.adjust_text_color(Color32::from_rgb(
                            r.min(255) as u8,
                            g.min(255) as u8,
                            b.min(255) as u8,
                        ));
                    }
                }
                _ => {}
            },
            // Consume extended background (48) and underline (58) color args without mutating fg.
            48 | 58 => match iter.next().and_then(parse_sgr_token) {
                Some(5) => {
                    let _ = iter.next();
                }
                Some(2) => {
                    let _ = iter.next();
                    let _ = iter.next();
                    let _ = iter.next();
                }
                _ => {}
            },
            c if (30..=37).contains(&c) || (90..=97).contains(&c) => {
                if let Some(color) = ansi_color_for_code(c as u8, palette) {
                    *fg = color;
                }
            }
            _ => {}
        }
    }
}

/// Appends text containing ANSI SGR escape sequences into `job` using theme-aware colors.
fn append_ansi_spans(job: &mut LayoutJob, input: &str, font: &FontId, palette: &Palette) {
    let mut fg = palette.editor_text;
    let mut dim = false;
    let bytes = input.as_bytes();
    let mut pos = 0;
    let mut chunk_start = 0;

    while pos < bytes.len() {
        if bytes[pos] == 0x1b && pos + 1 < bytes.len() && bytes[pos + 1] == b'[' {
            if pos > chunk_start {
                let color = if dim { palette.muted } else { fg };
                append_span(job, &input[chunk_start..pos], font, color);
            }
            let seq_start = pos + 2;
            let mut end = seq_start;
            // Advance only across ECMA-48 CSI parameter and intermediate bytes so a
            // truncated sequence immediately before another escape (e.g. `\x1b[m`)
            // stops cleanly instead of swallowing the following `[`.
            while end < bytes.len() && (0x20..=0x3f).contains(&bytes[end]) {
                end += 1;
            }
            if end < bytes.len() && (0x40..=0x7e).contains(&bytes[end]) {
                if bytes[end] == b'm' {
                    apply_sgr_params(&input[seq_start..end], &mut fg, &mut dim, palette);
                }
                pos = end + 1;
            } else {
                pos = end;
            }
            chunk_start = pos;
        } else {
            pos += 1;
        }
    }
    if chunk_start < bytes.len() {
        let color = if dim { palette.muted } else { fg };
        append_span(job, &input[chunk_start..], font, color);
    }
}

/// Converts text containing ANSI SGR escape sequences into a theme-aware `LayoutJob`.
pub(super) fn ansi_to_layout_job(input: &str, font: &FontId, palette: &Palette) -> LayoutJob {
    let mut job = LayoutJob::default();
    append_ansi_spans(&mut job, input, font, palette);
    job
}

fn append_span(job: &mut LayoutJob, text: &str, font: &FontId, color: Color32) {
    job.append(
        text,
        0.0,
        TextFormat {
            font_id: font.clone(),
            color,
            ..Default::default()
        },
    );
}

pub(super) fn build_row_layout_job(
    row: &GitLogRow,
    is_base: bool,
    palette: &Palette,
    metrics: &TreeFontMetrics,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let emit_leading_base = |job: &mut LayoutJob| {
        if is_base {
            append_span(job, "[BASE] ", &metrics.mono, palette.status_error);
        }
    };
    match row {
        GitLogRow::AndroidRepo(repo_top) => {
            emit_leading_base(&mut job);
            append_span(&mut job, "[Open repo]", &metrics.primary, palette.status_modified);
            append_span(
                &mut job,
                &format!("  {}", repo_top.display()),
                &metrics.secondary,
                palette.muted,
            );
        }
        GitLogRow::AllSubmodules => {
            emit_leading_base(&mut job);
            append_span(&mut job, "[All submodules]", &metrics.primary, palette.status_modified);
            append_span(&mut job, " (dirty)", &metrics.primary, palette.status_deleted);
        }
        GitLogRow::LocalChanges => {
            emit_leading_base(&mut job);
            append_span(&mut job, "[Local changes]", &metrics.primary, palette.status_error);
        }
        GitLogRow::ParentRepo(parent) => {
            emit_leading_base(&mut job);
            append_span(&mut job, "[Parent]", &metrics.primary, palette.status_modified);
            append_span(
                &mut job,
                &format!("  {}", parent.display()),
                &metrics.secondary,
                palette.muted,
            );
        }
        GitLogRow::DirtySubmodule(sub) => {
            emit_leading_base(&mut job);
            append_span(&mut job, "[Submodule] ", &metrics.primary, palette.status_modified);
            append_span(
                &mut job,
                &sub.rel_path.display().to_string(),
                &metrics.primary,
                palette.editor_text,
            );
            append_span(&mut job, " (dirty)", &metrics.primary, palette.status_deleted);
        }
        GitLogRow::SubmodulesMenu => {
            emit_leading_base(&mut job);
            append_span(&mut job, "[Submodules]", &metrics.primary, palette.status_modified);
        }
        GitLogRow::Commit(commit) => {
            let emit_commit_head = |job: &mut LayoutJob| {
                emit_leading_base(job);
                append_span(job, &commit.short_hash, &metrics.mono, palette.status_error);
                append_span(job, " ", &metrics.mono, palette.editor_text);
                append_span(
                    job,
                    &format!("[{}]", commit.date),
                    &metrics.mono,
                    palette.status_modified,
                );
                append_span(job, " ", &metrics.mono, palette.editor_text);
                append_span(
                    job,
                    &format!("<{}>", commit.author_email),
                    &metrics.primary,
                    palette.muted,
                );
            };
            if let Some(graph) = &commit.graph_display {
                // Keep graph markers, `[BASE]`, hash, and timestamp in monospace so
                // columns stay aligned, while rendering email, refs, upstream-base,
                // and subject in the tree font. Only git's graph prefix and `%d` ref
                // decorations pass through ANSI parsing; untrusted fields stay literal.
                append_ansi_spans(&mut job, &graph.graph_prefix, &metrics.mono, palette);
                emit_commit_head(&mut job);
                if !graph.styled_decorations.is_empty() {
                    append_ansi_spans(&mut job, &graph.styled_decorations, &metrics.primary, palette);
                }
                if commit.is_upstream_base {
                    append_span(&mut job, " (", &metrics.primary, palette.status_added);
                    append_span(&mut job, "upstream-base", &metrics.primary, palette.status_error);
                    append_span(&mut job, ")", &metrics.primary, palette.status_added);
                }
                append_span(&mut job, " ", &metrics.primary, palette.editor_text);
                append_span(&mut job, &commit.subject, &metrics.primary, palette.editor_text);
            } else {
                emit_commit_head(&mut job);
                if !commit.branches.is_empty() || commit.is_upstream_base {
                    append_span(&mut job, " (", &metrics.primary, palette.status_added);
                    let mut first = true;
                    for branch in &commit.branches {
                        if !first {
                            append_span(&mut job, ", ", &metrics.primary, palette.status_added);
                        }
                        first = false;
                        let color = if branch.is_remote() {
                            palette.status_deleted
                        } else {
                            palette.status_added
                        };
                        append_span(&mut job, &branch.name, &metrics.primary, color);
                    }
                    if commit.is_upstream_base {
                        if !first {
                            append_span(&mut job, ", ", &metrics.primary, palette.status_added);
                        }
                        append_span(&mut job, "upstream-base", &metrics.primary, palette.status_error);
                    }
                    append_span(&mut job, ")", &metrics.primary, palette.status_added);
                }
                append_span(&mut job, " ", &metrics.primary, palette.editor_text);
                append_span(&mut job, &commit.subject, &metrics.primary, palette.editor_text);
            }
        }
        GitLogRow::GraphConnector { ansi_text, .. } => {
            append_ansi_spans(&mut job, ansi_text, &metrics.mono, palette);
        }
        GitLogRow::Separator { .. } => {}
    }
    job
}

pub(super) fn paint_log_row(
    ui: &mut Ui,
    idx: usize,
    row: &GitLogRow,
    state: RowPaintState,
    palette: &Palette,
    metrics: &TreeFontMetrics,
) -> RowPaintOutcome {
    let RowPaintState {
        is_selected,
        is_base,
        edit_state,
        open_context_menu,
    } = state;
    let job = build_row_layout_job(row, is_base, palette, metrics);
    let galley = ui.painter().layout_job(job);
    let desired_w = (galley.size().x + 16.0).max(ui.available_width());

    if !row.is_selectable() {
        let (_, rect) = ui.allocate_space(vec2(desired_w, metrics.row_height));
        if ui.is_rect_visible(rect) {
            let text_pos = egui::pos2(
                rect.min.x + 8.0,
                rect.center().y - galley.size().y * 0.5,
            );
            ui.painter().galley(text_pos, galley, palette.editor_text);
        }
        return RowPaintOutcome {
            trigger: None,
            menu_outcome: crate::context_menu::ContextMenuOutcome::Closed,
        };
    }

    let row_id = row_widget_id(ui, row);
    let (rect, resp) =
        crate::tree_list::allocate_row_with_id(ui, vec2(desired_w, metrics.row_height), row_id);

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if is_selected {
            painter.rect_filled(rect, 2.0, palette.selection_bg);
        } else if is_base {
            painter.rect_filled(rect, 2.0, palette.search_match_bg);
        } else if resp.hovered() {
            painter.rect_filled(rect, 2.0, palette.active_line_tint);
        }
        if is_base && is_selected {
            painter.rect_stroke(
                rect.shrink(0.5),
                2.0,
                Stroke::new(1.0_f32, palette.error_accent_color()),
                egui::StrokeKind::Inside,
            );
        }
        let text_pos = egui::pos2(
            rect.min.x + 8.0,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, galley, palette.editor_text);
    }

    let mut trig = if resp.double_clicked() {
        Some(RowTrigger::Activate(idx))
    } else if resp.clicked() || (edit_state.is_some() && resp.secondary_clicked()) {
        Some(RowTrigger::Select(idx))
    } else {
        None
    };

    let menu_outcome = if let Some(edit_state) = edit_state {
        let open_at = open_context_menu.then(|| crate::context_menu::row_menu_anchor(ui, rect, 24.0));
        crate::context_menu::show_context_menu(ui, &resp, open_at, |menu| {
            if menu.button("Open Diff (Enter)") {
                trig = Some(RowTrigger::Activate(idx));
            }
            if menu.button("Toggle Base Commit (Space)") {
                trig = Some(RowTrigger::ToggleBase(idx));
            }
            menu.separator();
            add_copy_branch_menu_items(menu, idx, row, &mut trig);
            if menu.button("Copy Commit Hash") {
                trig = Some(RowTrigger::CopyCommitHash(idx));
            }
            if menu.button("Copy Short Hash") {
                trig = Some(RowTrigger::CopyShortHash(idx));
            }
            menu.separator();
            if menu.add_button(
                edit_state.can_inject,
                egui::Button::new("Inject Local Changes... (Ctrl+I)"),
                None,
                edit_state.inject_disabled_tip,
            ) {
                trig = Some(RowTrigger::Inject(idx));
            }
            if menu.add_button(
                edit_state.can_amend,
                egui::Button::new("Amend Commit Message... (Ctrl+M)"),
                None,
                edit_state.amend_disabled_tip,
            ) {
                trig = Some(RowTrigger::AmendMessage(idx));
            }
        })
    } else {
        crate::context_menu::ContextMenuOutcome::Closed
    };

    RowPaintOutcome {
        trigger: trig,
        menu_outcome,
    }
}

fn add_copy_branch_menu_items(
    menu: &mut crate::context_menu::ContextMenuUi<'_>,
    idx: usize,
    row: &GitLogRow,
    trig: &mut Option<RowTrigger>,
) {
    let copy_branches = match row {
        GitLogRow::Commit(commit) => commit.copyable_branch_names(),
        _ => Vec::new(),
    };
    match copy_branches.as_slice() {
        [] => {
            menu.add_button(
                false,
                egui::Button::new("Copy Branch Name"),
                None,
                Some("No branch points to this commit"),
            );
        }
        [branch] => {
            let tip = format!("Copy \"{branch}\"");
            if menu.add_button(true, egui::Button::new("Copy Branch Name"), Some(&tip), None) {
                *trig = Some(RowTrigger::CopyBranchName(idx, (*branch).to_owned()));
            }
        }
        branches => {
            for &branch in branches.iter().take(MAX_COPY_BRANCH_MENU_ITEMS) {
                if menu.button(format!("Copy Branch Name ({branch})")) {
                    *trig = Some(RowTrigger::CopyBranchName(idx, branch.to_owned()));
                }
            }
            let extra = branches.len().saturating_sub(MAX_COPY_BRANCH_MENU_ITEMS);
            if extra > 0 {
                menu.add_button(
                    false,
                    egui::Button::new(format!("… ({extra} more)")),
                    None,
                    None,
                );
            }
        }
    }
}

