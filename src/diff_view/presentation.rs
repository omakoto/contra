use std::collections::HashMap;

use crate::diff_engine::{map_line_across_chunks, ChunkKind, DiffChunk, InlineDiff};
use crate::editor_pane::{EditorPane, RowDecoration};
use crate::theme::Palette;

use super::link_map::chunk_visual;
use super::ChunkShortcut;

pub(super) const MAX_INLINE_CACHE: usize = 512;

pub(super) struct DiffPresentation {

    pub(super) pairs: Vec<Vec<DiffChunk>>,
    pub(super) conflict_count: usize,
    pub(super) inline_cache: HashMap<(usize, usize), Option<InlineDiff>>,
    pub(super) nav_items: Vec<(usize, usize)>,
    pub(super) active_nav: Option<usize>,
    pub(super) hovered_move: Option<(usize, usize)>,
    pub(super) show_inline: bool,
    pub(super) applied_generation: u64,
}

impl DiffPresentation {
    pub(super) fn nav_index_of(&self, pair_idx: usize, chunk_idx: usize) -> Option<usize> {
        self.nav_items
            .iter()
            .position(|&item| item == (pair_idx, chunk_idx))
    }

    pub(super) fn active_move(&self) -> Option<(usize, usize)> {
        let (pair_idx, chunk_idx) = self.active_nav.and_then(|n| self.nav_items.get(n).copied())?;
        let move_info = self.pairs.get(pair_idx)?.get(chunk_idx)?.moved?;
        Some((pair_idx, move_info.move_id))
    }

    pub(super) fn highlighted_move(&self) -> Option<(usize, usize)> {
        self.hovered_move.or_else(|| self.active_move())
    }

    pub(super) fn moved_pair_count(&self) -> usize {
        self.pairs
            .iter()
            .flat_map(|chunks| chunks.iter())
            .filter(|c| c.moved.is_some() && c.kind == ChunkKind::Delete)
            .count()
    }

    pub(super) fn decorate_row(&self, pane_idx: usize, row: usize, stale: bool, palette: &Palette) -> RowDecoration {
        let mut deco = RowDecoration::default();
        let active_pair_chunk = self.active_nav.and_then(|n| self.nav_items.get(n).copied());
        let highlighted_move = self.highlighted_move();

        let mut apply_pair = |pair_idx: usize, left_side: bool| {
            let Some(chunks) = self.pairs.get(pair_idx) else {
                return;
            };
            let idx = chunks.partition_point(|c| {
                let r = c.side(left_side);
                r.end < row || (r.end == row && !r.is_empty())
            });
            for (check, chunk) in chunks.iter().enumerate().skip(idx) {
                let range = chunk.side(left_side);
                if range.start > row {
                    break;
                }
                let visual = chunk_visual(chunk, left_side);
                let active = active_pair_chunk == Some((pair_idx, check))
                    || chunk
                        .moved
                        .is_some_and(|m| highlighted_move == Some((pair_idx, m.move_id)));
                if range.is_empty() && range.start == row {
                    // Moved chunks connect across the link map directly to their
                    // partner block, so omit the empty-anchor bar unless conflicted.
                    if chunk.moved.is_none() || chunk.conflict {
                        deco.top_marker = Some(palette.map_color(visual));
                    }
                } else if range.contains(&row) {
                    if deco.bg.is_none() || chunk.conflict || active {
                        deco.bg = Some(palette.line_bg(visual, active));
                    }
                    if self.show_inline && !stale {
                        if let Some(key) = inline_cache_key_for_chunk(chunks, pair_idx, check) {
                            if let Some(Some(inline)) = self.inline_cache.get(&key) {
                                let rel = row - range.start;
                                let spans = if left_side {
                                    inline.left_lines.get(rel)
                                } else {
                                    inline.right_lines.get(rel)
                                };
                                if let Some(spans) = spans {
                                    let color = palette.inline_bg(visual);
                                    for span in spans {
                                        deco.inline_spans.push((span.clone(), color));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };

        if pane_idx > 0 {
            apply_pair(pane_idx - 1, false);
        }
        if pane_idx < self.pairs.len() {
            apply_pair(pane_idx, true);
        }
        deco.inline_spans.sort_by_key(|(r, _)| r.start);
        deco
    }

    pub(super) fn rebuild_nav_items(&mut self, is_three_way: bool) {
        let mut items = Vec::new();
        for (pair_idx, chunks) in self.pairs.iter().enumerate() {
            for (chunk_idx, chunk) in chunks.iter().enumerate() {
                let anchor_line = if is_three_way && pair_idx == 0 {
                    chunk.right.start
                } else {
                    chunk.left.start
                };
                items.push((anchor_line, pair_idx, chunk_idx));
            }
        }
        items.sort_unstable();
        self.nav_items = items.into_iter().map(|(_, p, c)| (p, c)).collect();
        self.active_nav = self.active_nav.filter(|&idx| idx < self.nav_items.len());
    }
}

pub(super) fn inline_cache_key_for_chunk(
    chunks: &[DiffChunk],
    pair_idx: usize,
    chunk_idx: usize,
) -> Option<(usize, usize)> {
    let chunk = chunks.get(chunk_idx)?;
    if chunk.kind == ChunkKind::Replace {
        Some((pair_idx, chunk_idx))
    } else if let Some(m) = chunk.moved.filter(|m| m.edited) {
        let src_idx = if chunk.kind == ChunkKind::Delete {
            chunk_idx
        } else {
            m.partner_chunk
        };
        Some((pair_idx, src_idx))
    } else {
        None
    }
}

/// Selects the initial focused pane for a diff tab: the middle (merged) pane
/// for 3-way diffs, or the rightmost editable pane (falling back to the right
/// pane when all panes are read-only) for 2-way diffs.
pub(super) fn default_focused_pane(panes: &[EditorPane]) -> usize {
    if panes.len() == 3 {
        1
    } else {
        panes
            .iter()
            .rposition(|p| !p.read_only)
            .unwrap_or_else(|| panes.len().saturating_sub(1))
    }
}

/// Computes the vertical viewport anchor fraction (`0.0` at top, `0.35` in the
/// middle, `1.0` at bottom) so scroll-lock smoothly reaches top-of-file and
/// bottom-of-file insertions in sibling panes.
pub(super) fn scroll_anchor_bias(scroll_y: f32, max_scroll_y: f32, viewport_h: f32) -> f32 {
    const BASE_BIAS: f32 = 0.35;
    if max_scroll_y <= 0.0 || viewport_h <= 0.0 {
        return 0.0;
    }
    let y = scroll_y.clamp(0.0, max_scroll_y);
    let top_zone = (viewport_h * BASE_BIAS).max(1.0);
    let bot_zone = (viewport_h * (1.0 - BASE_BIAS)).max(1.0);
    if max_scroll_y <= top_zone + bot_zone {
        return (y / max_scroll_y).clamp(0.0, 1.0);
    }
    if y < top_zone {
        BASE_BIAS * (y / top_zone)
    } else if y > max_scroll_y - bot_zone {
        let t = ((y - (max_scroll_y - bot_zone)) / bot_zone).clamp(0.0, 1.0);
        BASE_BIAS + (1.0 - BASE_BIAS) * t
    } else {
        BASE_BIAS
    }
}

/// Maps a scroll anchor line across diff chunks, ensuring that reaching the
/// exact bottom of the shorter pane reveals any trailing zero-length EOF hunk
/// in the longer sibling pane.
pub(super) fn map_scroll_anchor(
    chunks: &[DiffChunk],
    line: f32,
    forward: bool,
    at_bottom: bool,
) -> f32 {
    let mapped = map_line_across_chunks(chunks, line, forward);
    if at_bottom {
        if let Some(last) = chunks.last() {
            let src = last.side(forward);
            let dst = last.side(!forward);
            if src.is_empty() && line >= src.start as f32 {
                return mapped.max(dst.end as f32);
            }
        }
    }
    mapped
}

/// Resolves `(src_pane, dst_pane)` matching Meld's `filediff.py` push/pull/copy rules.
pub(super) fn action_panes_for_chunk_shortcut(
    pane_count: usize,
    focused: usize,
    shortcut: ChunkShortcut,
) -> Option<(usize, usize)> {
    let (direction, reverse) = match shortcut {
        ChunkShortcut::PushLeft | ChunkShortcut::CopyLeftUp | ChunkShortcut::CopyLeftDown
            if pane_count == 2 =>
        {
            return Some((1, 0));
        }
        ChunkShortcut::PushRight | ChunkShortcut::CopyRightUp | ChunkShortcut::CopyRightDown
            if pane_count == 2 =>
        {
            return Some((0, 1));
        }
        ChunkShortcut::PushLeft | ChunkShortcut::CopyLeftUp | ChunkShortcut::CopyLeftDown => (-1, false),
        ChunkShortcut::PushRight | ChunkShortcut::CopyRightUp | ChunkShortcut::CopyRightDown => (1, false),
        ChunkShortcut::PullLeft => (-1, true),
        ChunkShortcut::PullRight => (1, true),
        ChunkShortcut::Delete => return None,
    };
    let neighbor = focused as isize + direction;
    if neighbor < 0 || neighbor as usize >= pane_count {
        return None;
    }
    let neighbor = neighbor as usize;
    Some(if reverse { (neighbor, focused) } else { (focused, neighbor) })
}

pub(super) fn chunk_at_line(
    chunks: &[DiffChunk],
    left_side: bool,
    line: usize,
    diff_line_count: usize,
    ends_with_eol: bool,
) -> Option<usize> {
    let idx = chunks.partition_point(|c| {
        let r = c.side(left_side);
        r.end < line || (r.end == line && !r.is_empty())
    });
    // Prefer a non-empty chunk containing `line` over a preceding empty anchor
    // at the same line (e.g. a moved Delete split from an adjacent Insert).
    let mut empty_match = None;
    for (check, chunk) in chunks.iter().enumerate().skip(idx) {
        let r = chunk.side(left_side);
        if r.contains(&line) {
            return Some(check);
        }
        if r.is_empty() && r.start == line {
            empty_match.get_or_insert(check);
            continue;
        }
        // Without a trailing newline the caret clamps to the last content row (`diff_line_count - 1`),
        // so match an empty insertion anchor positioned immediately after EOF (`diff_line_count..diff_line_count`).
        if empty_match.is_none()
            && !ends_with_eol
            && r.is_empty()
            && r.start == diff_line_count
            && line + 1 == diff_line_count
        {
            empty_match = Some(check);
        }
        break;
    }
    empty_match
}

/// Returns `(first_nav, last_nav)` index spans for each merged middle-pane conflict cluster.
/// Relies on `nav_items` being sorted by middle-pane chunk start line (via `rebuild_nav_items(true)`).
pub(super) fn conflict_nav_clusters(
    pane_count: usize,
    pairs: &[Vec<DiffChunk>],
    nav_items: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    if pane_count != 3 {
        return Vec::new();
    }
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut cluster_end: Option<usize> = None;
    for (nav_idx, &(pair_idx, chunk_idx)) in nav_items.iter().enumerate() {
        let chunk = &pairs[pair_idx][chunk_idx];
        if !chunk.conflict {
            continue;
        }
        let mid = chunk.side(pair_idx == 1);
        if let Some(end) = cluster_end.filter(|&end| mid.start <= end) {
            cluster_end = Some(end.max(mid.end));
            out.last_mut().unwrap().1 = nav_idx;
        } else {
            cluster_end = Some(mid.end);
            out.push((nav_idx, nav_idx));
        }
    }
    out
}

