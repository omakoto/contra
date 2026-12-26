use std::ops::Range;

use eframe::egui::epaint::{CubicBezierShape, Mesh, Vertex, WHITE_UV};
use eframe::egui::{self, vec2, Color32, CursorIcon, Id, Pos2, Rect, Sense, Stroke, StrokeKind, Ui};

use crate::diff_engine::{ChunkKind, DiffChunk};
use crate::editor_pane::EditorPane;
use crate::theme::{ChunkVisual, Palette};

use super::HunkAction;

pub(super) const LINK_MAP_WIDTH: f32 = 72.0;
pub(super) const MINI_BTN_SIZE: f32 = 15.0;
pub(super) const MINI_BTN_PAD: f32 = 2.0;
pub(super) const MINI_BTN_STRIDE: f32 = MINI_BTN_SIZE + MINI_BTN_PAD;
pub(super) const DIFFMAP_WIDTH: f32 = 12.0;
const BEZIER_SEGMENTS: usize = 14;

#[derive(Default)]
pub(super) struct CachedDiffMap {
    pub(super) generation: u64,
    pub(super) pane_revision: u64,
    pub(super) wrap_width: Option<usize>,
    pub(super) tab_width: usize,
    pub(super) total_vis_rows: usize,
    pub(super) buckets_len: usize,
    pub(super) runs: Vec<(usize, usize, ChunkVisual)>,
}

/// Tracks the lowest occupied y-coordinate in each of the two link-map button
/// columns on one side so consecutive short or moved hunks never overlap.
#[derive(Clone, Copy, Debug)]
pub(super) struct SideButtonCursor {

    pub(super) primary_next_y: f32,
    pub(super) secondary_next_y: f32,
}

impl SideButtonCursor {
    pub(super) fn new() -> Self {
        Self {
            primary_next_y: f32::NEG_INFINITY,
            secondary_next_y: f32::NEG_INFINITY,
        }
    }

    pub(super) fn place_primary(&mut self, desired_y: f32) -> f32 {
        let y = desired_y.max(self.primary_next_y);
        self.primary_next_y = y + MINI_BTN_STRIDE;
        y
    }

    pub(super) fn place_secondary(&mut self, desired_y: f32) -> f32 {
        let y = desired_y.max(self.secondary_next_y);
        self.secondary_next_y = y + MINI_BTN_STRIDE;
        y
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SideButtonLayout {

    pub(super) copy: Option<Rect>,
    pub(super) delete: Option<Rect>,
    pub(super) move_jump: Option<Rect>,
}

/// Computes non-overlapping mini-button rectangles for one side of a diff chunk
/// inside `map_rect`, advancing `cursor` so subsequent chunks stay clear.
#[allow(clippy::too_many_arguments)]
pub(super) fn layout_side_buttons(
    map_rect: Rect,
    is_left: bool,
    edge_y: (f32, f32),
    other_empty: bool,
    self_ro: bool,
    other_ro: bool,
    has_move_jump: bool,
    cursor: &mut SideButtonCursor,
) -> SideButtonLayout {
    let btn_size = vec2(MINI_BTN_SIZE, MINI_BTN_SIZE);
    let primary_x = if is_left {
        map_rect.left() + MINI_BTN_PAD
    } else {
        map_rect.right() - MINI_BTN_SIZE - MINI_BTN_PAD
    };
    let secondary_x = if is_left {
        primary_x + MINI_BTN_STRIDE
    } else {
        primary_x - MINI_BTN_STRIDE
    };
    let desired_top = edge_y.0 + 1.0;
    let hunk_h = edge_y.1 - edge_y.0;

    let copy = if !other_ro {
        let y = cursor.place_primary(desired_top);
        Some(Rect::from_min_size(Pos2::new(primary_x, y), btn_size))
    } else {
        None
    };

    let delete = if other_empty && !self_ro {
        let (dx, dy) = if let Some(copy_rect) = copy {
            if hunk_h >= 32.0 {
                (primary_x, cursor.place_primary(copy_rect.top() + MINI_BTN_STRIDE))
            } else {
                (secondary_x, cursor.place_secondary(copy_rect.top()))
            }
        } else {
            (primary_x, cursor.place_primary(desired_top))
        };
        Some(Rect::from_min_size(Pos2::new(dx, dy), btn_size))
    } else {
        None
    };

    let move_jump = if has_move_jump {
        let existing = usize::from(copy.is_some()) + usize::from(delete.is_some());
        let (jx, jy) = match existing {
            0 => (primary_x, cursor.place_primary(desired_top)),
            1 => {
                let first_top = copy.or(delete).map_or(desired_top, |r| r.top());
                if hunk_h >= 32.0 {
                    (primary_x, cursor.place_primary(first_top + MINI_BTN_STRIDE))
                } else {
                    (secondary_x, cursor.place_secondary(first_top))
                }
            }
            _ => {
                let first_top = copy.map_or(desired_top, |r| r.top());
                if hunk_h >= 50.0 {
                    (primary_x, cursor.place_primary(first_top + 2.0 * MINI_BTN_STRIDE))
                } else {
                    // Place move-jump in the inner column so an immediately
                    // following chunk's primary copy arrow keeps its outer lane.
                    (secondary_x, cursor.place_secondary(first_top + MINI_BTN_STRIDE))
                }
            }
        };
        Some(Rect::from_min_size(Pos2::new(jx, jy), btn_size))
    } else {
        None
    };

    SideButtonLayout {
        copy,
        delete,
        move_jump,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_side_hunk_buttons(
    ui: &mut Ui,
    tab_id: Id,
    map_rect: Rect,
    pair_idx: usize,
    chunk_idx: usize,
    is_left: bool,
    layout: &SideButtonLayout,
    palette: &Palette,
) -> Option<HunkAction> {
    if let Some(rect) = layout.copy {
        let (tag, icon, tip) = if is_left {
            ("push_r", MiniButtonIcon::ArrowRight, "Copy chunk to right")
        } else {
            ("push_l", MiniButtonIcon::ArrowLeft, "Copy chunk to left")
        };
        if mini_action_button(
            ui,
            map_rect,
            tab_id.with((tag, pair_idx, chunk_idx)),
            rect,
            icon,
            tip,
            palette,
        ) {
            return Some(HunkAction::Replace {
                pair: pair_idx,
                chunk: chunk_idx,
                left_to_right: is_left,
            });
        }
    }
    if let Some(rect) = layout.delete {
        let (tag, tip) = if is_left {
            ("del_l", "Delete left chunk")
        } else {
            ("del_r", "Delete right chunk")
        };
        if mini_action_button(
            ui,
            map_rect,
            tab_id.with((tag, pair_idx, chunk_idx)),
            rect,
            MiniButtonIcon::Close,
            tip,
            palette,
        ) {
            return Some(HunkAction::Delete {
                pair: pair_idx,
                chunk: chunk_idx,
                left_side: is_left,
            });
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MiniButtonIcon {
    ArrowRight,
    ArrowLeft,
    ArrowDown,
    ArrowUp,
    ArrowLeftRight,
    Close,
}

pub(super) fn move_jump_icon(chunk_idx: usize, partner_chunk: usize) -> MiniButtonIcon {
    // Compare chunk order in the aligned diff rather than raw line numbers so
    // net insertions/deletions earlier in one pane never invert the arrow.
    match partner_chunk.cmp(&chunk_idx) {
        std::cmp::Ordering::Greater => MiniButtonIcon::ArrowDown,
        std::cmp::Ordering::Less => MiniButtonIcon::ArrowUp,
        std::cmp::Ordering::Equal => MiniButtonIcon::ArrowLeftRight,
    }
}

/// Paints crisp vector icons for link-map mini buttons so arrow and close glyphs
/// never depend on font Unicode coverage.
fn paint_mini_button_icon(
    painter: &egui::Painter,
    rect: Rect,
    icon: MiniButtonIcon,
    color: Color32,
) {
    let c = rect.center();
    let stroke = Stroke::new(1.5_f32, color);
    let draw_arrow = |dir: egui::Vec2| {
        let perp = vec2(-dir.y, dir.x);
        painter.line_segment([c - dir * 3.5, c + dir * 3.0], stroke);
        painter.line(
            vec![
                c + dir * 0.5 - perp * 3.0,
                c + dir * 3.5,
                c + dir * 0.5 + perp * 3.0,
            ],
            stroke,
        );
    };
    match icon {
        MiniButtonIcon::ArrowRight => draw_arrow(vec2(1.0, 0.0)),
        MiniButtonIcon::ArrowLeft => draw_arrow(vec2(-1.0, 0.0)),
        MiniButtonIcon::ArrowDown => draw_arrow(vec2(0.0, 1.0)),
        MiniButtonIcon::ArrowUp => draw_arrow(vec2(0.0, -1.0)),
        MiniButtonIcon::ArrowLeftRight => {
            painter.line_segment([Pos2::new(c.x - 3.5, c.y), Pos2::new(c.x + 3.5, c.y)], stroke);
            painter.line(
                vec![
                    Pos2::new(c.x - 1.5, c.y - 2.5),
                    Pos2::new(c.x - 3.8, c.y),
                    Pos2::new(c.x - 1.5, c.y + 2.5),
                ],
                stroke,
            );
            painter.line(
                vec![
                    Pos2::new(c.x + 1.5, c.y - 2.5),
                    Pos2::new(c.x + 3.8, c.y),
                    Pos2::new(c.x + 1.5, c.y + 2.5),
                ],
                stroke,
            );
        }
        MiniButtonIcon::Close => {
            painter.line_segment(
                [Pos2::new(c.x - 2.8, c.y - 2.8), Pos2::new(c.x + 2.8, c.y + 2.8)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x + 2.8, c.y - 2.8), Pos2::new(c.x - 2.8, c.y + 2.8)],
                stroke,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_move_jump_button(
    ui: &mut Ui,
    tab_id: Id,
    map_rect: Rect,
    pair_idx: usize,
    chunk_idx: usize,
    partner_chunk: usize,
    is_left: bool,
    rect: Rect,
    partner_range: &Range<usize>,
    edited: bool,
    palette: &Palette,
) -> (bool, bool) {
    let icon = move_jump_icon(chunk_idx, partner_chunk);
    let line_desc = format_line_range_1based(partner_range);
    let edited_tag = if edited { " [edited]" } else { "" };
    let tooltip = if is_left {
        format!("Jump to moved destination (right {line_desc}){edited_tag}")
    } else {
        format!("Jump to moved source (left {line_desc}){edited_tag}")
    };

    let hit_rect = map_rect.intersect(rect);
    if hit_rect.width() < 4.0 || hit_rect.height() < 4.0 {
        return (false, false);
    }
    let tag = if is_left { "move_jump_l" } else { "move_jump_r" };
    let resp = ui
        .interact(hit_rect, tab_id.with((tag, pair_idx, chunk_idx)), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let accent = palette.map_color(ChunkVisual::Moved);
    let bg = if resp.hovered() {
        accent
    } else if palette.dark {
        crate::theme::translucent(40, 44, 52, 220)
    } else {
        crate::theme::translucent(250, 250, 252, 230)
    };
    let fg = if resp.hovered() { Color32::WHITE } else { accent };
    let painter = ui.painter_at(map_rect);
    painter.rect_filled(rect, 2.0, bg);
    painter.rect_stroke(rect, 2.0, Stroke::new(1.0_f32, accent), StrokeKind::Inside);
    paint_mini_button_icon(&painter, rect, icon, fg);
    (resp.clicked(), resp.hovered())
}

fn format_line_range_1based(range: &Range<usize>) -> String {
    if range.len() <= 1 {
        format!("line {}", range.start + 1)
    } else {
        format!("lines {}–{}", range.start + 1, range.end)
    }
}

pub(super) fn move_band_tooltip(chunk: &DiffChunk, partner: &DiffChunk, edited: bool) -> String {
    let verb = if edited { "Moved & edited" } else { "Moved" };
    if chunk.kind == ChunkKind::Delete {
        format!(
            "{verb} to right {} (click to select)",
            format_line_range_1based(&partner.right)
        )
    } else {
        format!(
            "{verb} from left {} (click to select)",
            format_line_range_1based(&partner.left)
        )
    }
}

/// Monotonically clamps off-screen move connector endpoints just past the top or
/// bottom viewport edge so curves exit smoothly without popping during scrolling.
pub(super) fn clamp_offscreen_move_span(span: (f32, f32), rect: Rect) -> (f32, f32) {
    const OFFSCREEN_PAD: f32 = 48.0;
    const MIN_OFFSCREEN_BAND: f32 = 6.0;
    let min_y = rect.top() - OFFSCREEN_PAD;
    let max_y = rect.bottom() + OFFSCREEN_PAD;
    let c0 = span.0.clamp(min_y - MIN_OFFSCREEN_BAND, max_y);
    let c1 = span.1.clamp(min_y, max_y + MIN_OFFSCREEN_BAND).max(c0 + 2.0);
    (c0, c1)
}

pub(super) fn for_each_visible_chunk(
    left_vis: Range<usize>,
    right_vis: Range<usize>,
    mut f: impl FnMut(usize),
) {
    // Always yield chunk indices in strictly ascending order so per-column
    // button cursors advance monotonically even when unlocked panes view
    // disjoint regions with `right_vis` above `left_vis`.
    if left_vis.end < right_vis.start {
        for idx in left_vis {
            f(idx);
        }
        for idx in right_vis {
            f(idx);
        }
    } else if right_vis.end < left_vis.start {
        for idx in right_vis {
            f(idx);
        }
        for idx in left_vis {
            f(idx);
        }
    } else {
        for idx in left_vis.start.min(right_vis.start)..left_vis.end.max(right_vis.end) {
            f(idx);
        }
    }
}

pub(super) fn rasterize_diffmap(
    pane: &EditorPane,
    chunks: &[DiffChunk],
    left_side: bool,
    total_vis_rows: f32,
    height: f32,
    buckets_len: usize,
) -> Vec<(usize, usize, ChunkVisual)> {
    let mut buckets: Vec<Option<ChunkVisual>> = vec![None; buckets_len];
    for chunk in chunks {
        let range = chunk.side(left_side);
        let visual = chunk_visual(chunk, left_side);
        let v0 = pane.line_to_visual_start(range.start);
        let v1 = pane.line_to_visual_start(range.end.max(range.start + 1));
        let y0 = ((v0 as f32 / total_vis_rows) * height).floor() as usize;
        let y1 = ((v1.max(v0 + 1) as f32 / total_vis_rows) * height).ceil() as usize;
        let end = y1.max(y0 + 2).min(buckets_len);
        for slot in &mut buckets[y0.min(buckets_len)..end] {
            if *slot != Some(ChunkVisual::Conflict) {
                *slot = Some(visual);
            }
        }
    }
    let mut runs = Vec::new();
    let mut row = 0usize;
    while row < buckets_len {
        let Some(kind) = buckets[row] else {
            row += 1;
            continue;
        };
        let mut end = row + 1;
        while end < buckets_len && buckets[end] == Some(kind) {
            end += 1;
        }
        runs.push((row, end, kind));
        row = end;
    }
    runs
}

pub(super) fn chunk_visual(chunk: &DiffChunk, left_side: bool) -> ChunkVisual {
    if chunk.conflict {
        return ChunkVisual::Conflict;
    }
    if chunk.moved.is_some() {
        return ChunkVisual::Moved;
    }
    match (chunk.kind, left_side) {
        (ChunkKind::Insert, false) | (ChunkKind::Delete, true) => ChunkVisual::Insert,
        (ChunkKind::Insert, true) | (ChunkKind::Delete, false) => ChunkVisual::Delete,
        (ChunkKind::Replace, _) => ChunkVisual::Replace,
    }
}

/// Maps a diff chunk to its link-map ribbon color. Both one-sided insertions and
/// deletions connect to the green highlight on whichever pane holds the lines,
/// so the middle link ribbon uses `ChunkVisual::Insert` in both directions.
pub(super) fn link_chunk_visual(chunk: &DiffChunk) -> ChunkVisual {
    if chunk.conflict {
        return ChunkVisual::Conflict;
    }
    if chunk.moved.is_some() {
        return ChunkVisual::Moved;
    }
    match chunk.kind {
        ChunkKind::Insert | ChunkKind::Delete => ChunkVisual::Insert,
        ChunkKind::Replace => ChunkVisual::Replace,
    }
}

pub(super) fn chunk_y_span(
    pane: &EditorPane,
    range: &Range<usize>,
    origin_y: f32,
    scroll_y: f32,
    row_h: f32,
) -> (f32, f32) {
    let v0 = pane.line_to_visual_start(range.start);
    let y0 = origin_y + (v0 as f64 * row_h as f64 - scroll_y as f64) as f32;
    let y1 = if range.is_empty() {
        y0 + 2.0
    } else {
        let v1 = pane.line_to_visual_start(range.end);
        origin_y + (v1 as f64 * row_h as f64 - scroll_y as f64) as f32
    };
    (y0, y1)
}

fn cubic_eval(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let mt = 1.0 - t;
    mt * mt * mt * p0 + 3.0 * mt * mt * t * p1 + 3.0 * mt * t * t * p2 + t * t * t * p3
}

/// Renders a filled vertical quad strip between two horizontal-tangent cubic
/// Bezier curves so both convex and concave S-curves tessellate cleanly.
pub(super) fn draw_bezier_ribbon(
    painter: &egui::Painter,
    x0: f32,
    x1: f32,
    left_y: (f32, f32),
    right_y: (f32, f32),
    fill: Color32,
    stroke: Stroke,
) {
    let xm = (x0 + x1) * 0.5;
    let mut mesh = Mesh::default();
    for step in 0..=BEZIER_SEGMENTS {
        let t = step as f32 / BEZIER_SEGMENTS as f32;
        let x = cubic_eval(x0, xm, xm, x1, t);
        let yt = cubic_eval(left_y.0, left_y.0, right_y.0, right_y.0, t);
        let yb = cubic_eval(left_y.1, left_y.1, right_y.1, right_y.1, t);
        mesh.vertices.push(Vertex {
            pos: Pos2::new(x, yt),
            uv: WHITE_UV,
            color: fill,
        });
        mesh.vertices.push(Vertex {
            pos: Pos2::new(x, yb),
            uv: WHITE_UV,
            color: fill,
        });
        if step > 0 {
            let base = (step as u32 - 1) * 2;
            mesh.indices.extend_from_slice(&[base, base + 1, base + 2, base + 1, base + 3, base + 2]);
        }
    }
    painter.add(egui::Shape::mesh(mesh));

    let top_curve = CubicBezierShape::from_points_stroke(
        [
            Pos2::new(x0, left_y.0),
            Pos2::new(xm, left_y.0),
            Pos2::new(xm, right_y.0),
            Pos2::new(x1, right_y.0),
        ],
        false,
        Color32::TRANSPARENT,
        stroke,
    );
    let bot_curve = CubicBezierShape::from_points_stroke(
        [
            Pos2::new(x0, left_y.1),
            Pos2::new(xm, left_y.1),
            Pos2::new(xm, right_y.1),
            Pos2::new(x1, right_y.1),
        ],
        false,
        Color32::TRANSPARENT,
        stroke,
    );
    painter.add(top_curve);
    painter.add(bot_curve);
}

fn mini_action_button(
    ui: &mut Ui,
    clip_rect: Rect,
    id: Id,
    rect: Rect,
    icon: MiniButtonIcon,
    tooltip: &str,
    palette: &Palette,
) -> bool {
    let hit_rect = clip_rect.intersect(rect);
    if hit_rect.width() < 4.0 || hit_rect.height() < 4.0 {
        return false;
    }
    let resp = ui
        .interact(hit_rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let bg = if resp.hovered() {
        palette.accent_color()
    } else if palette.dark {
        crate::theme::translucent(40, 44, 52, 220)
    } else {
        crate::theme::translucent(250, 250, 252, 230)
    };
    let fg = if resp.hovered() {
        Color32::WHITE
    } else {
        palette.editor_text
    };
    let painter = ui.painter_at(clip_rect);
    painter.rect_filled(rect, 2.0, bg);
    painter.rect_stroke(rect, 2.0, Stroke::new(1.0_f32, palette.gutter_border), StrokeKind::Inside);
    paint_mini_button_icon(&painter, rect, icon, fg);
    resp.clicked()
}

