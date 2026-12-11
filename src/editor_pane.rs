use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::text::{CCursor, LayoutJob, TextFormat};
use eframe::egui::{
    self, vec2, Align2, Color32, CursorIcon, Event, EventFilter, FontId, Galley, Id, Key,
    Modifiers, PointerButton, Pos2, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
};

use crate::syntax::{SyntaxCache, SyntaxRow};
use crate::text_buf::{char_to_byte_idx, floor_char_boundary, EditGroup, Pos, TextBuffer};
use crate::theme::Palette;

const TAB_WIDTH: usize = 4;
const TEXT_LEFT_PAD: f32 = 6.0;
const TEXT_RIGHT_PAD: f32 = 40.0;
const ROW_PAD_Y: f32 = 2.0;
const MAX_GALLEY_CACHE: usize = 256;
const INITIAL_WIDTH_SAMPLE_LINES: usize = 4096;

pub fn editor_row_height(ui: &Ui, font_id: &FontId) -> f32 {
    ui.fonts(|f| (f.row_height(font_id) + ROW_PAD_Y).ceil().max(12.0))
}

#[derive(Clone, Debug, Default)]
pub struct RowDecoration {
    pub bg: Option<Color32>,
    pub top_marker: Option<Color32>,
    pub inline_spans: Vec<(Range<usize>, Color32)>,
}

pub struct PaneRenderOutput {
    pub edited: bool,
    pub focused: bool,
    pub viewport_rect: Rect,
    pub used_scroll_y: f32,
    pub row_height: f32,
    pub max_scroll_y: f32,
    pub max_scroll_x: f32,
    pub save_requested: bool,
    pub save_all_requested: bool,
    pub find_requested: bool,
    pub nav_chunk: i32,
}

struct TabMap {
    raw_char_to_vis: Vec<usize>,
    vis_char_to_raw: Vec<usize>,
}

impl TabMap {
    fn raw_to_vis(&self, col: usize) -> usize {
        self.raw_char_to_vis
            .get(col)
            .copied()
            .unwrap_or_else(|| self.vis_char_to_raw.len().saturating_sub(1))
    }

    fn vis_to_raw(&self, col: usize) -> usize {
        self.vis_char_to_raw
            .get(col)
            .copied()
            .unwrap_or_else(|| self.raw_char_to_vis.len().saturating_sub(1))
    }
}

struct CachedGalley {
    deco_hash: u64,
    galley: Arc<Galley>,
    tab_map: Option<TabMap>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheEpoch {
    revision: u64,
    syntax_epoch: u64,
    dark_mode: bool,
    font_bits: u32,
}

pub struct EditorPane {
    pub buf: TextBuffer,
    pub syntax: SyntaxCache,
    pub label: String,
    pub path: Option<PathBuf>,
    pub save_path: Option<PathBuf>,
    pub read_only: bool,
    pub notice: Option<String>,
    pub loading: bool,
    pub cursor: Pos,
    pub anchor: Option<Pos>,
    desired_col: Option<usize>,
    pub scroll_x: f32,
    pub scroll_y: f32,
    scroll_dirty_x: bool,
    scroll_dirty_y: bool,
    last_inner_size: egui::Vec2,
    estimated_max_cols: usize,
    max_line_px: f32,
    cache_epoch: CacheEpoch,
    galley_cache: HashMap<usize, CachedGalley>,
    pending_scroll_to_cursor: bool,
    pub search_match: Option<(Pos, Pos)>,
}

impl EditorPane {
    pub fn new(
        label: String,
        path: Option<PathBuf>,
        save_path: Option<PathBuf>,
        read_only: bool,
        dark_mode: bool,
    ) -> Self {
        let syntax = SyntaxCache::new(path.as_deref(), None, dark_mode);
        Self {
            buf: TextBuffer::new(),
            syntax,
            label,
            path,
            save_path,
            read_only,
            notice: None,
            loading: false,
            cursor: Pos::default(),
            anchor: None,
            desired_col: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            scroll_dirty_x: false,
            scroll_dirty_y: false,
            last_inner_size: vec2(400.0, 400.0),
            estimated_max_cols: 80,
            max_line_px: 0.0,
            cache_epoch: CacheEpoch {
                revision: 0,
                syntax_epoch: 0,
                dark_mode,
                font_bits: 0,
            },
            galley_cache: HashMap::new(),
            pending_scroll_to_cursor: false,
            search_match: None,
        }
    }

    pub fn set_buffer(&mut self, buf: TextBuffer, syntax_hint: Option<&PathBuf>) {
        let first_line = (buf.editor_line_count() > 0).then(|| buf.line_text(0).into_owned());
        self.estimated_max_cols = buf.estimate_max_line_cols(INITIAL_WIDTH_SAMPLE_LINES).max(40);
        self.max_line_px = 0.0;
        self.buf = buf;
        let hint = syntax_hint.or(self.path.as_ref()).map(PathBuf::as_path);
        self.syntax.set_target(hint, first_line.as_deref());
        self.syntax.invalidate_from(0);
        self.cursor = Pos::default();
        self.anchor = None;
        self.desired_col = None;
        self.search_match = None;
        self.galley_cache.clear();
    }

    pub fn can_save(&self) -> bool {
        !self.read_only && self.save_path.is_some()
    }

    pub fn save(&mut self) -> Result<(), String> {
        if self.read_only {
            return Err("Pane is read-only".into());
        }
        let Some(target) = self.save_path.clone() else {
            return Err("No target save path".into());
        };
        self.buf
            .save_to_path(&target)
            .map_err(|err| format!("Failed to save {}: {err}", target.display()))
    }

    pub fn selection(&self) -> Option<(Pos, Pos)> {
        let anchor = self.anchor?;
        match anchor.cmp(&self.cursor) {
            Ordering::Equal => None,
            Ordering::Less => Some((anchor, self.cursor)),
            Ordering::Greater => Some((self.cursor, anchor)),
        }
    }

    pub fn undo(&mut self) -> bool {
        if self.read_only {
            return false;
        }
        let step = self.buf.undo();
        self.apply_history_step(step)
    }

    pub fn redo(&mut self) -> bool {
        if self.read_only {
            return false;
        }
        let step = self.buf.redo();
        self.apply_history_step(step)
    }

    fn apply_history_step(&mut self, step: Option<(Pos, Option<Pos>)>) -> bool {
        let Some((cursor, anchor)) = step else {
            return false;
        };
        self.cursor = self.buf.clamp_pos(cursor);
        self.anchor = anchor.map(|p| self.buf.clamp_pos(p));
        self.desired_col = None;
        self.search_match = None;
        self.pending_scroll_to_cursor = true;
        true
    }

    pub fn set_scroll_y(&mut self, value: f32) {
        self.scroll_y = value.max(0.0);
        self.scroll_dirty_y = true;
    }

    pub fn set_scroll_x(&mut self, value: f32) {
        self.scroll_x = value.max(0.0);
        self.scroll_dirty_x = true;
    }

    pub fn apply_hunk(&mut self, range: Range<usize>, replacement: &str) -> bool {
        if self.read_only {
            return false;
        }
        self.cursor = self
            .buf
            .replace_line_range(range, replacement, self.cursor, self.anchor);
        self.anchor = None;
        self.desired_col = None;
        self.search_match = None;
        true
    }

    pub fn find(&mut self, query: &str, case_sensitive: bool, backwards: bool) -> bool {
        let origin = match (self.selection(), backwards) {
            (Some((start, _)), true) => start,
            (Some((_, end)), false) => end,
            (None, _) => self.cursor,
        };
        if let Some((start, end)) = self.buf.find_next(query, origin, case_sensitive, backwards) {
            let start = self.buf.clamp_pos(start);
            let end = self.buf.clamp_pos(end);
            self.anchor = Some(start);
            self.cursor = end;
            self.search_match = Some((start, end));
            self.desired_col = None;
            self.pending_scroll_to_cursor = true;
            true
        } else {
            self.search_match = None;
            false
        }
    }

    pub fn scroll_line_into_view(&mut self, line: usize, row_height: f32, viewport_height: f32) {
        let target_y = line as f32 * row_height - viewport_height * 0.35;
        let max_y = (self.buf.editor_line_count() as f32 * row_height - viewport_height).max(0.0);
        self.set_scroll_y(target_y.clamp(0.0, max_y));
    }

    pub fn move_cursor_to_line(&mut self, line: usize) {
        self.cursor = self.buf.clamp_pos(Pos { line, col: 0 });
        self.anchor = None;
        self.desired_col = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        id: Id,
        font_id: &FontId,
        palette: &Palette,
        rect: Rect,
        request_focus: bool,
        mut decorate: impl FnMut(usize) -> RowDecoration,
    ) -> PaneRenderOutput {
        self.syntax.set_dark_mode(palette.dark);

        let row_height = editor_row_height(ui, font_id);
        let char_w = ui.fonts(|f| f.glyph_width(font_id, 'M').max(4.0));
        let line_count = self.buf.editor_line_count();
        let digits = line_count.max(1).to_string().len().max(3);
        let gutter_width = (digits as f32 * char_w + 16.0).ceil();

        let gutter_rect = Rect::from_min_max(rect.min, Pos2::new(rect.min.x + gutter_width, rect.max.y));
        let scroll_outer = Rect::from_min_max(Pos2::new(gutter_rect.max.x, rect.min.y), rect.max);
        let est_w = scroll_outer.width().min(self.last_inner_size.x.max(row_height)).max(char_w * 4.0);
        let est_h = scroll_outer.height().min(self.last_inner_size.y.max(row_height)).max(row_height);

        let min_content_w = self.estimated_max_cols as f32 * char_w + TEXT_LEFT_PAD + TEXT_RIGHT_PAD;
        self.max_line_px = self.max_line_px.max(min_content_w).max(scroll_outer.width());
        let total_height = (line_count as f32 * row_height).max(scroll_outer.height());

        if self.pending_scroll_to_cursor {
            self.ensure_cursor_visible(row_height, est_h, est_w, char_w);
            self.pending_scroll_to_cursor = false;
        }

        let mut out = PaneRenderOutput {
            edited: false,
            focused: ui.memory(|m| m.has_focus(id)),
            viewport_rect: scroll_outer,
            used_scroll_y: self.scroll_y,
            row_height,
            max_scroll_y: (total_height - est_h).max(0.0),
            max_scroll_x: (self.max_line_px - est_w).max(0.0),
            save_requested: false,
            save_all_requested: false,
            find_requested: false,
            nav_chunk: 0,
        };

        let mut child_ui = ui.new_child(egui::UiBuilder::new().max_rect(scroll_outer));
        let mut scroll_area = ScrollArea::both()
            .id_salt(id.with("scroll"))
            .auto_shrink([false, false]);
        if self.scroll_dirty_y {
            scroll_area = scroll_area.vertical_scroll_offset(self.scroll_y);
            self.scroll_dirty_y = false;
        }
        if self.scroll_dirty_x {
            scroll_area = scroll_area.horizontal_scroll_offset(self.scroll_x);
            self.scroll_dirty_x = false;
        }
        let scroll_out = scroll_area.show_viewport(&mut child_ui, |ui, viewport| {
            let was_focused = ui.memory(|m| m.has_focus(id));
            // Register the interaction strictly under `id` so egui retains keyboard focus across passes.
            let (_, content_rect) = ui.allocate_space(vec2(self.max_line_px, total_height));
            let response = ui
                .interact(content_rect, id, Sense::click_and_drag())
                .on_hover_cursor(CursorIcon::Text);
            let clip_rect = ui.clip_rect();
            let cur_scroll_x = viewport.min.x.max(0.0);
            let cur_scroll_y = viewport.min.y.max(0.0);

            let first_row = (cur_scroll_y / row_height).floor().max(0.0) as usize;
            let visible_rows = ((viewport.height() / row_height).ceil() as usize) + 2;
            let end_row = (first_row + visible_rows).min(line_count);
            let mut decorations: Vec<RowDecoration> = (first_row..end_row).map(&mut decorate).collect();
            self.refresh_visible_galleys(ui, font_id, palette, first_row..end_row, &decorations);

            let primary_just_pressed = ui.input(|i| i.pointer.button_pressed(PointerButton::Primary));
            let primary_down_started = response.is_pointer_button_down_on() && primary_just_pressed;
            let primary_clicked_same_frame =
                response.clicked_by(PointerButton::Primary) && primary_just_pressed;
            let primary_place_caret = primary_down_started || primary_clicked_same_frame;
            let pointer_activated = primary_place_caret
                || response.clicked_by(PointerButton::Primary)
                || response.drag_started_by(PointerButton::Primary);
            if ui.is_enabled() && !was_focused && (request_focus || pointer_activated) {
                response.request_focus();
            }
            out.focused = response.has_focus();
            let gained_focus_now = (!was_focused && out.focused) || response.gained_focus();
            if gained_focus_now {
                // Schedule a follow-up pass because egui only applies set_focus_lock_filter once had_focus_last_frame is true.
                ui.ctx().request_repaint();
            }

            if ui.is_enabled() {
                self.handle_pointer(
                    ui,
                    &response,
                    primary_place_caret,
                    clip_rect,
                    cur_scroll_x,
                    cur_scroll_y,
                    row_height,
                    font_id,
                );
            }
            // Skip keyboard events on the frame focus arrives via Tab or UI activation so that key is not inserted into the buffer.
            if out.focused && ui.is_enabled() && (!gained_focus_now || pointer_activated) {
                ui.memory_mut(|m| {
                    m.set_focus_lock_filter(
                        id,
                        EventFilter {
                            tab: !self.read_only,
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            escape: false,
                        },
                    );
                });
                let view_h = viewport.height().max(row_height);
                self.handle_keyboard(ui, row_height, view_h, cur_scroll_y, &mut out);
            }

            if out.edited {
                self.search_match = None;
                // Drop pre-edit inline diff byte offsets immediately so multi-byte UTF-8 lines cannot slice mid-character before re-diffing finishes.
                for deco in &mut decorations {
                    deco.inline_spans.clear();
                }
                let new_end = (first_row + visible_rows).min(self.buf.editor_line_count());
                decorations.resize_with(new_end.saturating_sub(first_row), RowDecoration::default);
                self.refresh_visible_galleys(ui, font_id, palette, first_row..new_end, &decorations);
            }

            if self.pending_scroll_to_cursor || self.scroll_dirty_x || self.scroll_dirty_y {
                ui.ctx().request_repaint();
            }

            let painter = ui.painter_at(clip_rect);
            painter.rect_filled(clip_rect, 0.0, palette.editor_bg);
            self.paint_visible_rows(
                &painter,
                clip_rect,
                cur_scroll_x,
                cur_scroll_y,
                row_height,
                first_row,
                &decorations,
                palette,
                out.focused,
            );
            (clip_rect, cur_scroll_y)
        });

        let (inner_clip, used_scroll_y) = scroll_out.inner;
        let inner_size = scroll_out.inner_rect.size();
        self.last_inner_size = inner_size;
        if !self.scroll_dirty_x {
            self.scroll_x = scroll_out.state.offset.x.max(0.0);
        }
        if !self.scroll_dirty_y {
            self.scroll_y = scroll_out.state.offset.y.max(0.0);
        }
        out.viewport_rect = inner_clip;
        out.used_scroll_y = used_scroll_y;
        out.max_scroll_y = (total_height - inner_size.y).max(0.0);
        out.max_scroll_x = (self.max_line_px - inner_size.x).max(0.0);

        let gutter_clip = Rect::from_min_max(gutter_rect.min, Pos2::new(gutter_rect.max.x, inner_clip.max.y));
        self.paint_gutter(ui, gutter_clip, used_scroll_y, row_height, font_id, palette, out.focused);

        let bottom_marker_line = self.buf.diff_line_count();
        if bottom_marker_line >= self.buf.editor_line_count() {
            if let Some(color) = decorate(bottom_marker_line).top_marker {
                let y = inner_clip.top() + bottom_marker_line as f32 * row_height - used_scroll_y;
                if y >= inner_clip.top() && y <= inner_clip.max.y {
                    ui.painter_at(inner_clip).line_segment(
                        [Pos2::new(inner_clip.left(), y), Pos2::new(inner_clip.right(), y)],
                        Stroke::new(2.0, color),
                    );
                }
            }
        }

        if self.galley_cache.len() > MAX_GALLEY_CACHE {
            let keep_start = (self.scroll_y / row_height).floor().max(0.0) as usize;
            let keep_end = keep_start + 160;
            self.galley_cache.retain(|&row, _| row >= keep_start.saturating_sub(40) && row <= keep_end);
        }

        out
    }

    fn refresh_visible_galleys(
        &mut self,
        ui: &Ui,
        font_id: &FontId,
        palette: &Palette,
        visible: Range<usize>,
        decorations: &[RowDecoration],
    ) {
        if let Some(dirty_line) = self.buf.take_dirty_syntax_from() {
            self.syntax.invalidate_from(dirty_line);
        }
        let base_epoch = CacheEpoch {
            revision: self.buf.revision(),
            syntax_epoch: self.syntax.epoch(),
            dark_mode: palette.dark,
            font_bits: font_id.size.to_bits(),
        };
        let all_cached = base_epoch == self.cache_epoch
            && self.syntax.is_caught_up_to(visible.start)
            && decorations.iter().enumerate().all(|(offset, deco)| {
                let row = visible.start + offset;
                let hash = hash_row_decoration(&deco.inline_spans, self.search_span_for_row(row).as_ref());
                self.galley_cache
                    .get(&row)
                    .is_some_and(|entry| entry.deco_hash == hash)
            });
        if all_cached {
            return;
        }
        let (syntax_rows, needs_more) =
            self.syntax
                .highlight_visible(&self.buf, visible.clone(), palette.editor_text);
        if needs_more {
            ui.ctx().request_repaint();
        }
        let updated_epoch = CacheEpoch {
            syntax_epoch: self.syntax.epoch(),
            ..base_epoch
        };
        if updated_epoch != self.cache_epoch {
            self.galley_cache.clear();
            self.cache_epoch = updated_epoch;
        }
        self.populate_visible_galleys(ui, font_id, palette, visible.start, &syntax_rows, decorations);
    }

    fn populate_visible_galleys(
        &mut self,
        ui: &Ui,
        font_id: &FontId,
        palette: &Palette,
        first_row: usize,
        syntax_rows: &[SyntaxRow],
        decorations: &[RowDecoration],
    ) {
        for (offset, deco) in decorations.iter().enumerate() {
            let row = first_row + offset;
            let search_span = self.search_span_for_row(row);
            let deco_hash = hash_row_decoration(&deco.inline_spans, search_span.as_ref());
            let hit = self
                .galley_cache
                .get(&row)
                .is_some_and(|entry| entry.deco_hash == deco_hash);
            if hit {
                continue;
            }
            let raw = self.buf.line_text(row);
            let syntax_spans = syntax_rows.get(offset).map(Vec::as_slice).unwrap_or(&[]);
            let (job, tab_map) = build_line_layout_job(
                &raw,
                syntax_spans,
                &deco.inline_spans,
                search_span.as_ref(),
                font_id,
                palette,
            );
            let galley = ui.fonts(|f| f.layout_job(job));
            let needed_w = galley.size().x + TEXT_LEFT_PAD + TEXT_RIGHT_PAD;
            if needed_w > self.max_line_px {
                self.max_line_px = needed_w;
            }
            self.galley_cache.insert(
                row,
                CachedGalley {
                    deco_hash,
                    galley,
                    tab_map,
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_visible_rows(
        &self,
        painter: &egui::Painter,
        clip_rect: Rect,
        scroll_x: f32,
        scroll_y: f32,
        row_height: f32,
        first_row: usize,
        decorations: &[RowDecoration],
        palette: &Palette,
        focused: bool,
    ) {
        let selection = self.selection();
        let line_count = self.buf.editor_line_count();
        for (offset, deco) in decorations.iter().enumerate() {
            let row = first_row + offset;
            if row >= line_count {
                break;
            }
            let y = clip_rect.top() + (row as f64 * row_height as f64 - scroll_y as f64) as f32;
            let row_rect = Rect::from_min_size(Pos2::new(clip_rect.left(), y), vec2(clip_rect.width(), row_height));

            if let Some(bg) = deco.bg {
                painter.rect_filled(row_rect, 0.0, bg);
            }
            if focused && self.cursor.line == row {
                painter.rect_filled(row_rect, 0.0, palette.active_line_tint);
            }
            if let Some(marker) = deco.top_marker {
                painter.line_segment(
                    [Pos2::new(row_rect.left(), y), Pos2::new(row_rect.right(), y)],
                    Stroke::new(2.0, marker),
                );
            }

            let text_pos = Pos2::new(clip_rect.left() + TEXT_LEFT_PAD - scroll_x, y + ROW_PAD_Y * 0.5);
            if let Some(entry) = self.galley_cache.get(&row) {
                if let Some((sel_start, sel_end)) = selection {
                    if row >= sel_start.line && row <= sel_end.line {
                        let start_col = if row == sel_start.line { sel_start.col } else { 0 };
                        let end_col = if row == sel_end.line {
                            sel_end.col
                        } else {
                            self.buf.line_len_chars(row)
                        };
                        let x0 = text_pos.x + col_to_x(entry, start_col);
                        let mut x1 = text_pos.x + col_to_x(entry, end_col);
                        if row < sel_end.line {
                            x1 = (x1 + 8.0).max(x0 + 8.0);
                        }
                        if x1 > x0 {
                            let sel_rect = Rect::from_min_max(Pos2::new(x0, y), Pos2::new(x1, y + row_height));
                            painter.rect_filled(sel_rect, 0.0, palette.selection_bg);
                        }
                    }
                }
                painter.galley(text_pos, Arc::clone(&entry.galley), palette.editor_text);

                if focused && self.cursor.line == row {
                    let cx = text_pos.x + col_to_x(entry, self.cursor.col);
                    painter.rect_filled(
                        Rect::from_min_size(Pos2::new(cx, y + 1.0), vec2(1.5, row_height - 2.0)),
                        0.0,
                        palette.cursor,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_gutter(
        &self,
        ui: &Ui,
        gutter_rect: Rect,
        scroll_y: f32,
        row_height: f32,
        font_id: &FontId,
        palette: &Palette,
        focused: bool,
    ) {
        let painter = ui.painter_at(gutter_rect);
        painter.rect_filled(gutter_rect, 0.0, palette.gutter_bg);
        let line_count = self.buf.editor_line_count();
        let first_row = (scroll_y / row_height).floor().max(0.0) as usize;
        let visible_rows = ((gutter_rect.height() / row_height).ceil() as usize) + 2;
        let end_row = (first_row + visible_rows).min(line_count);
        for row in first_row..end_row {
            let y = gutter_rect.top() + (row as f64 * row_height as f64 - scroll_y as f64) as f32;
            let color = if focused && row == self.cursor.line {
                palette.editor_text
            } else {
                palette.gutter_text
            };
            painter.text(
                Pos2::new(gutter_rect.right() - 8.0, y + row_height * 0.5),
                Align2::RIGHT_CENTER,
                (row + 1).to_string(),
                font_id.clone(),
                color,
            );
        }
        painter.rect_stroke(
            Rect::from_min_max(
                Pos2::new(gutter_rect.right() - 1.0, gutter_rect.top()),
                gutter_rect.max,
            ),
            0.0,
            Stroke::new(1.0, palette.gutter_border),
            StrokeKind::Inside,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_pointer(
        &mut self,
        ui: &Ui,
        response: &egui::Response,
        primary_pressed: bool,
        clip_rect: Rect,
        scroll_x: f32,
        scroll_y: f32,
        row_height: f32,
        font_id: &FontId,
    ) {
        let Some(pointer_pos) = response.interact_pointer_pos() else {
            return;
        };
        let pos = self.screen_to_pos(ui, pointer_pos, clip_rect, scroll_x, scroll_y, row_height, font_id);
        let shift = ui.input(|i| i.modifiers.shift);
        // Check explicit primary-button states so Space/Enter do not trigger egui's synthetic click.
        if response.triple_clicked_by(PointerButton::Primary) {
            self.anchor = Some(Pos { line: pos.line, col: 0 });
            self.cursor = Pos {
                line: pos.line,
                col: self.buf.line_len_chars(pos.line),
            };
            self.desired_col = None;
        } else if response.double_clicked_by(PointerButton::Primary) {
            let (start, end) = self.buf.word_bounds_at(pos);
            self.anchor = Some(start);
            self.cursor = end;
            self.desired_col = None;
        } else if response.drag_started_by(PointerButton::Primary) {
            if shift {
                self.anchor.get_or_insert(self.cursor);
            } else {
                // Anchor at the original press origin rather than the post-threshold drag position.
                let origin = ui
                    .input(|i| i.pointer.press_origin())
                    .map(|p| self.screen_to_pos(ui, p, clip_rect, scroll_x, scroll_y, row_height, font_id))
                    .unwrap_or(self.cursor);
                self.anchor = Some(origin);
            }
            self.cursor = pos;
            self.desired_col = None;
        } else if response.dragged_by(PointerButton::Primary) {
            self.cursor = pos;
            self.desired_col = None;
        } else if primary_pressed {
            if shift {
                if self.anchor.is_none() {
                    self.anchor = Some(self.cursor);
                }
            } else {
                self.anchor = None;
            }
            self.cursor = pos;
            self.desired_col = None;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn screen_to_pos(
        &self,
        ui: &Ui,
        screen_pos: Pos2,
        clip_rect: Rect,
        scroll_x: f32,
        scroll_y: f32,
        row_height: f32,
        font_id: &FontId,
    ) -> Pos {
        let max_line = self.buf.editor_line_count().saturating_sub(1);
        let line = ((screen_pos.y - clip_rect.top() + scroll_y) / row_height)
            .floor()
            .max(0.0) as usize;
        let line = line.min(max_line);
        let local_x = (screen_pos.x - clip_rect.left() - TEXT_LEFT_PAD + scroll_x).max(0.0);
        let col = if let Some(entry) = self.galley_cache.get(&line) {
            let vis = entry
                .galley
                .cursor_from_pos(vec2(local_x, row_height * 0.5))
                .ccursor
                .index;
            entry.tab_map.as_ref().map_or(vis, |m| m.vis_to_raw(vis))
        } else {
            let char_w = ui.fonts(|f| f.glyph_width(font_id, 'M')).max(4.0);
            (local_x / char_w).round() as usize
        };
        self.buf.clamp_pos(Pos { line, col })
    }

    fn handle_keyboard(
        &mut self,
        ui: &Ui,
        row_height: f32,
        viewport_height: f32,
        cur_scroll_y: f32,
        out: &mut PaneRenderOutput,
    ) {
        let events = ui.input(|i| i.events.clone());
        let mut page_base_scroll = cur_scroll_y;
        for event in events {
            match event {
                Event::Text(text) if !self.read_only => {
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        let group = if clean.chars().count() == 1
                            && clean.chars().all(|c| c.is_alphanumeric() || c == '_')
                            && self.selection().is_none()
                        {
                            EditGroup::InsertWord
                        } else {
                            EditGroup::Discrete
                        };
                        self.insert_text(&clean, group);
                        out.edited = true;
                    }
                }
                Event::Paste(text) if !self.read_only => {
                    let unix = text.replace("\r\n", "\n").replace('\r', "\n");
                    let normalized = if self.buf.line_ending().as_str() == "\r\n" {
                        unix.replace('\n', "\r\n")
                    } else {
                        unix
                    };
                    self.insert_text(&normalized, EditGroup::Discrete);
                    out.edited = true;
                }
                Event::Copy => {
                    if let Some((a, b)) = self.selection() {
                        ui.ctx().copy_text(self.buf.slice_range(a, b));
                    }
                }
                Event::Cut if !self.read_only => {
                    if let Some((a, b)) = self.selection() {
                        ui.ctx().copy_text(self.buf.slice_range(a, b));
                        self.delete_selection();
                        out.edited = true;
                    }
                }
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => self.handle_key_press(
                    key,
                    modifiers,
                    row_height,
                    viewport_height,
                    &mut page_base_scroll,
                    out,
                ),
                _ => {}
            }
        }
    }

    fn handle_key_press(
        &mut self,
        key: Key,
        mods: Modifiers,
        row_height: f32,
        viewport_height: f32,
        page_base_scroll: &mut f32,
        out: &mut PaneRenderOutput,
    ) {
        let cmd = mods.command;
        if mods.alt {
            if !cmd {
                if key == Key::ArrowDown {
                    out.nav_chunk = 1;
                } else if key == Key::ArrowUp {
                    out.nav_chunk = -1;
                }
            }
            return;
        }
        if cmd {
            if self.handle_command_key(key, mods, out) {
                return;
            }
            if !matches!(
                key,
                Key::ArrowLeft
                    | Key::ArrowRight
                    | Key::Home
                    | Key::End
                    | Key::Backspace
                    | Key::Delete
            ) {
                return;
            }
        }

        match key {
            Key::ArrowLeft => {
                let target = if cmd {
                    self.buf.prev_word_pos(self.cursor)
                } else if !mods.shift {
                    if let Some((start, _)) = self.selection() {
                        start
                    } else {
                        self.step_left()
                    }
                } else {
                    self.step_left()
                };
                self.move_cursor(target, mods.shift, true);
            }
            Key::ArrowRight => {
                let target = if cmd {
                    self.buf.next_word_pos(self.cursor)
                } else if !mods.shift {
                    if let Some((_, end)) = self.selection() {
                        end
                    } else {
                        self.step_right()
                    }
                } else {
                    self.step_right()
                };
                self.move_cursor(target, mods.shift, true);
            }
            Key::ArrowUp => self.move_vertical(-1, mods.shift),
            Key::ArrowDown => self.move_vertical(1, mods.shift),
            Key::PageUp => {
                self.move_page(-1, row_height, viewport_height, page_base_scroll, mods.shift)
            }
            Key::PageDown => {
                self.move_page(1, row_height, viewport_height, page_base_scroll, mods.shift)
            }
            Key::Home => {
                let target = if cmd {
                    Pos::default()
                } else {
                    Pos {
                        line: self.cursor.line,
                        col: 0,
                    }
                };
                self.move_cursor(target, mods.shift, true);
            }
            Key::End => {
                let target = if cmd {
                    self.buf.end_pos()
                } else {
                    Pos {
                        line: self.cursor.line,
                        col: self.buf.line_len_chars(self.cursor.line),
                    }
                };
                self.move_cursor(target, mods.shift, true);
            }
            Key::Enter if !self.read_only => {
                let eol = self.buf.line_ending().as_str();
                self.insert_text(eol, EditGroup::Discrete);
                out.edited = true;
            }
            Key::Tab if !self.read_only => {
                self.insert_text("\t", EditGroup::Discrete);
                out.edited = true;
            }
            Key::Backspace if !self.read_only => {
                out.edited |= self.backspace(cmd);
            }
            Key::Delete if !self.read_only => {
                out.edited |= self.delete_forward(cmd);
            }
            _ => {}
        }
    }

    fn handle_command_key(&mut self, key: Key, mods: Modifiers, out: &mut PaneRenderOutput) -> bool {
        match key {
            Key::A => {
                self.anchor = Some(Pos::default());
                self.cursor = self.buf.end_pos();
            }
            Key::Z if !self.read_only => {
                out.edited |= if mods.shift { self.redo() } else { self.undo() };
            }
            Key::Y if !self.read_only => {
                out.edited |= self.redo();
            }
            Key::S => {
                if mods.shift {
                    out.save_all_requested = true;
                } else {
                    out.save_requested = true;
                }
            }
            Key::F => {
                out.find_requested = true;
            }
            _ => return false,
        }
        true
    }

    fn insert_text(&mut self, text: &str, group: EditGroup) {
        let (start, end) = match self.selection() {
            Some((a, b)) => (self.buf.pos_to_char(a), self.buf.pos_to_char(b)),
            None => {
                let c = self.buf.pos_to_char(self.cursor);
                (c, c)
            }
        };
        self.cursor = self
            .buf
            .replace_chars(start..end, text, self.cursor, self.anchor, group);
        self.anchor = None;
        self.desired_col = None;
        self.pending_scroll_to_cursor = true;
    }

    fn delete_selection(&mut self) {
        if let Some((a, b)) = self.selection() {
            let range = self.buf.pos_to_char(a)..self.buf.pos_to_char(b);
            self.cursor = self
                .buf
                .replace_chars(range, "", self.cursor, self.anchor, EditGroup::Discrete);
            self.anchor = None;
            self.desired_col = None;
            self.pending_scroll_to_cursor = true;
        }
    }

    fn backspace(&mut self, by_word: bool) -> bool {
        if self.selection().is_some() {
            self.delete_selection();
            return true;
        }
        let end = self.buf.pos_to_char(self.cursor);
        if end == 0 {
            return false;
        }
        let start = if by_word {
            self.buf.pos_to_char(self.buf.prev_word_pos(self.cursor))
        } else if end >= 2
            && self.buf.rope().char(end - 1) == '\n'
            && self.buf.rope().char(end - 2) == '\r'
        {
            end - 2
        } else {
            end - 1
        };
        let group = if by_word {
            EditGroup::Discrete
        } else {
            EditGroup::DeleteBack
        };
        self.cursor = self
            .buf
            .replace_chars(start..end, "", self.cursor, self.anchor, group);
        self.anchor = None;
        self.desired_col = None;
        self.pending_scroll_to_cursor = true;
        true
    }

    fn delete_forward(&mut self, by_word: bool) -> bool {
        if self.selection().is_some() {
            self.delete_selection();
            return true;
        }
        let start = self.buf.pos_to_char(self.cursor);
        let len = self.buf.rope().len_chars();
        if start >= len {
            return false;
        }
        let end = if by_word {
            self.buf.pos_to_char(self.buf.next_word_pos(self.cursor))
        } else if start + 1 < len
            && self.buf.rope().char(start) == '\r'
            && self.buf.rope().char(start + 1) == '\n'
        {
            start + 2
        } else {
            start + 1
        };
        let group = if by_word {
            EditGroup::Discrete
        } else {
            EditGroup::DeleteForward
        };
        self.cursor = self
            .buf
            .replace_chars(start..end, "", self.cursor, self.anchor, group);
        self.anchor = None;
        self.desired_col = None;
        self.pending_scroll_to_cursor = true;
        true
    }

    fn step_left(&self) -> Pos {
        if self.cursor.col > 0 {
            Pos {
                line: self.cursor.line,
                col: self.cursor.col - 1,
            }
        } else if self.cursor.line > 0 {
            let prev_line = self.cursor.line - 1;
            Pos {
                line: prev_line,
                col: self.buf.line_len_chars(prev_line),
            }
        } else {
            Pos::default()
        }
    }

    fn step_right(&self) -> Pos {
        let line_len = self.buf.line_len_chars(self.cursor.line);
        if self.cursor.col < line_len {
            Pos {
                line: self.cursor.line,
                col: self.cursor.col + 1,
            }
        } else if self.cursor.line + 1 < self.buf.editor_line_count() {
            Pos {
                line: self.cursor.line + 1,
                col: 0,
            }
        } else {
            self.cursor
        }
    }

    fn move_page(
        &mut self,
        direction: isize,
        row_height: f32,
        viewport_height: f32,
        base_scroll_y: &mut f32,
        extend_selection: bool,
    ) {
        let page_lines = (viewport_height / row_height).floor().max(1.0) as usize;
        let line_count = self.buf.editor_line_count();
        let max_line = line_count.saturating_sub(1);
        let max_y = (line_count as f32 * row_height - viewport_height).max(0.0);
        let delta_px = direction as f32 * page_lines as f32 * row_height;
        let prev_scroll = *base_scroll_y;
        let new_scroll = (prev_scroll + delta_px).clamp(0.0, max_y);
        *base_scroll_y = new_scroll;

        let cur_first = (prev_scroll / row_height).floor().max(0.0) as usize;
        let want_col = self.desired_col.unwrap_or(self.cursor.col);
        let cursor_in_view = self.cursor.line >= cur_first && self.cursor.line <= cur_first + page_lines;
        let target_line = if cursor_in_view {
            (self.cursor.line as isize + direction * page_lines as isize).clamp(0, max_line as isize)
                as usize
        } else {
            ((new_scroll / row_height).floor().max(0.0) as usize).min(max_line)
        };
        let target_col = want_col.min(self.buf.line_len_chars(target_line));
        self.move_cursor(
            Pos {
                line: target_line,
                col: target_col,
            },
            extend_selection,
            false,
        );
        self.desired_col = Some(want_col);
        self.set_scroll_y(new_scroll);
        self.pending_scroll_to_cursor = false;
    }

    fn move_vertical(&mut self, delta: isize, extend_selection: bool) {
        let want_col = self.desired_col.unwrap_or(self.cursor.col);
        let max_line = self.buf.editor_line_count().saturating_sub(1) as isize;
        let next_line = (self.cursor.line as isize + delta).clamp(0, max_line) as usize;
        let next_col = want_col.min(self.buf.line_len_chars(next_line));
        self.move_cursor(
            Pos {
                line: next_line,
                col: next_col,
            },
            extend_selection,
            false,
        );
        self.desired_col = Some(want_col);
    }

    fn move_cursor(&mut self, target: Pos, extend_selection: bool, reset_desired: bool) {
        if extend_selection {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = self.buf.clamp_pos(target);
        if reset_desired {
            self.desired_col = None;
        }
        self.pending_scroll_to_cursor = true;
    }

    fn ensure_cursor_visible(
        &mut self,
        row_height: f32,
        viewport_height: f32,
        viewport_width: f32,
        char_w: f32,
    ) {
        let top = self.cursor.line as f32 * row_height;
        let bottom = top + row_height;
        if top < self.scroll_y {
            self.set_scroll_y(top);
        } else if bottom > self.scroll_y + viewport_height {
            self.set_scroll_y(bottom - viewport_height);
        }
        let cursor_x = self
            .galley_cache
            .get(&self.cursor.line)
            .map_or(self.cursor.col as f32 * char_w, |entry| col_to_x(entry, self.cursor.col));
        let margin = char_w * 4.0;
        if cursor_x < self.scroll_x {
            self.set_scroll_x((cursor_x - margin).max(0.0));
        } else if cursor_x + TEXT_LEFT_PAD + margin > self.scroll_x + viewport_width {
            self.set_scroll_x(cursor_x + TEXT_LEFT_PAD + margin - viewport_width);
        }
    }

    fn search_span_for_row(&self, row: usize) -> Option<Range<usize>> {
        let (start, end) = self.search_match?;
        if row != start.line || row != end.line {
            return None;
        }
        let line = self.buf.line_text(row);
        let b0 = char_to_byte_idx(&line, start.col);
        let b1 = char_to_byte_idx(&line, end.col);
        (b0 < b1).then_some(b0..b1)
    }
}

fn col_to_x(entry: &CachedGalley, raw_col: usize) -> f32 {
    let vis_col = entry
        .tab_map
        .as_ref()
        .map_or(raw_col, |map| map.raw_to_vis(raw_col));
    let cursor = entry.galley.from_ccursor(CCursor::new(vis_col));
    entry.galley.pos_from_cursor(&cursor).min.x
}

fn expand_tabs(raw: &str) -> (String, TabMap, Vec<usize>) {
    let mut vis = String::with_capacity(raw.len() + 16);
    let mut raw_char_to_vis = Vec::new();
    let mut vis_char_to_raw = Vec::new();
    let mut raw_byte_to_vis = vec![0usize; raw.len() + 1];
    let mut vis_col = 0usize;
    let mut raw_col = 0usize;

    for (byte_idx, ch) in raw.char_indices() {
        raw_byte_to_vis[byte_idx] = vis.len();
        raw_char_to_vis.push(vis_col);
        if ch == '\t' {
            let spaces = TAB_WIDTH - (vis_col % TAB_WIDTH);
            for _ in 0..spaces {
                vis.push(' ');
                vis_char_to_raw.push(raw_col);
                vis_col += 1;
            }
        } else {
            vis.push(ch);
            vis_char_to_raw.push(raw_col);
            vis_col += 1;
        }
        for b in 1..ch.len_utf8() {
            raw_byte_to_vis[byte_idx + b] = vis.len();
        }
        raw_col += 1;
    }
    raw_byte_to_vis[raw.len()] = vis.len();
    raw_char_to_vis.push(vis_col);
    vis_char_to_raw.push(raw_col);

    (
        vis,
        TabMap {
            raw_char_to_vis,
            vis_char_to_raw,
        },
        raw_byte_to_vis,
    )
}

fn build_line_layout_job(
    raw: &str,
    syntax_spans: &[(Range<usize>, Color32)],
    inline_spans: &[(Range<usize>, Color32)],
    search_span: Option<&Range<usize>>,
    font_id: &FontId,
    palette: &Palette,
) -> (LayoutJob, Option<TabMap>) {
    let (text, tab_map, byte_map) = if raw.contains('\t') {
        let (vis, map, bmap) = expand_tabs(raw);
        (vis, Some(map), Some(bmap))
    } else {
        (raw.to_owned(), None, None)
    };
    let map_range = |r: &Range<usize>| -> Range<usize> {
        let s = floor_char_boundary(raw, r.start);
        let e = floor_char_boundary(raw, r.end).max(s);
        match &byte_map {
            Some(bm) => bm[s]..bm[e],
            None => s..e,
        }
    };

    let mapped_syntax: Vec<(Range<usize>, Color32)> = syntax_spans
        .iter()
        .map(|(r, c)| (map_range(r), *c))
        .filter(|(r, _)| !r.is_empty())
        .collect();
    let mapped_inline: Vec<(Range<usize>, Color32)> = inline_spans
        .iter()
        .map(|(r, c)| (map_range(r), *c))
        .filter(|(r, _)| !r.is_empty())
        .collect();
    let mapped_search = search_span.map(map_range).filter(|r| !r.is_empty());

    let mut cuts = Vec::with_capacity(2 + mapped_syntax.len() * 2 + mapped_inline.len() * 2 + 2);
    cuts.push(0);
    cuts.push(text.len());
    for (r, _) in &mapped_syntax {
        cuts.push(r.start);
        cuts.push(r.end);
    }
    for (r, _) in &mapped_inline {
        cuts.push(r.start);
        cuts.push(r.end);
    }
    if let Some(sr) = &mapped_search {
        cuts.push(sr.start);
        cuts.push(sr.end);
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut job = LayoutJob {
        text,
        ..Default::default()
    };
    job.wrap.max_width = f32::INFINITY;

    let mut syn_idx = 0usize;
    let mut inl_idx = 0usize;
    for pair in cuts.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        while syn_idx < mapped_syntax.len() && mapped_syntax[syn_idx].0.end <= start {
            syn_idx += 1;
        }
        while inl_idx < mapped_inline.len() && mapped_inline[inl_idx].0.end <= start {
            inl_idx += 1;
        }
        let fg = mapped_syntax
            .get(syn_idx)
            .filter(|(r, _)| r.start <= start && end <= r.end)
            .map_or(palette.editor_text, |(_, c)| *c);
        let bg = if mapped_search
            .as_ref()
            .is_some_and(|sr| sr.start <= start && end <= sr.end)
        {
            palette.search_match_bg
        } else {
            mapped_inline
                .get(inl_idx)
                .filter(|(r, _)| r.start <= start && end <= r.end)
                .map_or(Color32::TRANSPARENT, |(_, c)| *c)
        };
        job.sections.push(egui::text::LayoutSection {
            leading_space: 0.0,
            byte_range: start..end,
            format: TextFormat {
                font_id: font_id.clone(),
                color: fg,
                background: bg,
                ..Default::default()
            },
        });
    }
    (job, tab_map)
}

fn hash_row_decoration(inline: &[(Range<usize>, Color32)], search: Option<&Range<usize>>) -> u64 {
    let mut hasher = DefaultHasher::new();
    for (r, color) in inline {
        r.start.hash(&mut hasher);
        r.end.hash(&mut hasher);
        color.to_array().hash(&mut hasher);
    }
    if let Some(sr) = search {
        1u8.hash(&mut hasher);
        sr.start.hash(&mut hasher);
        sr.end.hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{CentralPanel, PointerButton, RawInput};

    fn run_pane_frame(
        ctx: &egui::Context,
        pane: &mut EditorPane,
        id: Id,
        raw_input: RawInput,
        request_focus: bool,
    ) -> PaneRenderOutput {
        let mut out = None;
        let _ = ctx.run(raw_input, |ctx| {
            let palette = Palette::dark();
            let font_id = FontId::monospace(13.0);
            CentralPanel::default().show(ctx, |ui| {
                let rect = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0));
                out = Some(pane.show(ui, id, &font_id, &palette, rect, request_focus, |_| {
                    RowDecoration::default()
                }));
            });
        });
        out.unwrap()
    }

    fn key_event(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn click_retains_focus_and_edits_without_space_or_enter_moving_caret() {
        let ctx = egui::Context::default();
        let id = Id::new("test_editor_pane");
        let mut pane = EditorPane::new("test".into(), None, None, false, true);
        pane.set_buffer(TextBuffer::new(), None);

        // Initial frame to establish layout geometry.
        run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false);

        // Primary mouse press inside the text viewport (past the gutter) grants focus.
        let click_pos = Pos2::new(120.0, 10.0);
        let press = RawInput {
            events: vec![
                Event::PointerMoved(click_pos),
                Event::PointerButton {
                    pos: click_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        assert!(run_pane_frame(&ctx, &mut pane, id, press, false).focused);

        let release = RawInput {
            events: vec![Event::PointerButton {
                pos: click_pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        assert!(run_pane_frame(&ctx, &mut pane, id, release, false).focused);

        // Focus persists across an idle frame instead of being dropped by egui's dead-man's-switch.
        assert!(run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false).focused);

        // Type text including Space and Enter while pointer hovers elsewhere.
        let typing = RawInput {
            events: vec![
                Event::PointerMoved(Pos2::new(45.0, 10.0)),
                Event::Text("hi".into()),
                key_event(Key::Space),
                Event::Text(" ".into()),
                key_event(Key::Enter),
                Event::Text("ok".into()),
            ],
            ..Default::default()
        };
        let out = run_pane_frame(&ctx, &mut pane, id, typing, false);
        assert!(out.edited);
        assert_eq!(pane.buf.rope().to_string(), "hi \nok");
        assert_eq!(pane.cursor, Pos { line: 1, col: 2 });
    }

    #[test]
    fn page_down_and_page_up_scroll_full_page() {
        let ctx = egui::Context::default();
        let id = Id::new("test_editor_paging");
        let mut pane = EditorPane::new("test".into(), None, None, false, true);
        let content: String = (0..200).map(|i| format!("line {i}\n")).collect();
        pane.set_buffer(TextBuffer::from_str_content(&content), None);

        run_pane_frame(&ctx, &mut pane, id, RawInput::default(), true);
        let down = RawInput {
            events: vec![key_event(Key::PageDown)],
            ..Default::default()
        };
        run_pane_frame(&ctx, &mut pane, id, down, false);
        assert!(pane.cursor.line >= 5);
        assert!(pane.scroll_y > 0.0);

        let after_down = run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false);
        assert!((after_down.used_scroll_y - pane.scroll_y).abs() < 1.0);

        let up = RawInput {
            events: vec![key_event(Key::PageUp)],
            ..Default::default()
        };
        run_pane_frame(&ctx, &mut pane, id, up, false);
        assert_eq!(pane.cursor.line, 0);
        assert_eq!(pane.scroll_y, 0.0);
    }

    #[test]
    fn same_frame_tap_moves_caret_and_programmatic_focus_ignores_activation_key() {
        let ctx = egui::Context::default();
        let id = Id::new("test_editor_tap");
        let mut pane = EditorPane::new("test".into(), None, None, false, true);
        pane.set_buffer(TextBuffer::from_str_content("first line\nsecond line\nthird line\n"), None);

        let first_out = run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false);
        let line_two_pos = Pos2::new(100.0, first_out.row_height * 2.5);
        let tap = RawInput {
            events: vec![
                Event::PointerMoved(line_two_pos),
                Event::PointerButton {
                    pos: line_two_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: line_two_pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let out = run_pane_frame(&ctx, &mut pane, id, tap, false);
        assert!(out.focused);
        assert_eq!(pane.cursor.line, 2);

        let ctx2 = egui::Context::default();
        let id2 = Id::new("test_editor_focus_key");
        let mut pane2 = EditorPane::new("test2".into(), None, None, false, true);
        pane2.set_buffer(TextBuffer::from_str_content("keep"), None);
        let activate = RawInput {
            events: vec![key_event(Key::Enter), Event::Text(" ".into())],
            ..Default::default()
        };
        let out2 = run_pane_frame(&ctx2, &mut pane2, id2, activate, true);
        assert!(out2.focused);
        assert!(!out2.edited);
        assert_eq!(pane2.buf.rope().to_string(), "keep");
    }
}
