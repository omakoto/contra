use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use eframe::egui::text::{CCursor, LayoutJob, TextFormat};
use eframe::egui::{self, Color32, FontId, Galley};

use crate::text_buf::{floor_char_boundary, TextBuffer};
use crate::theme::{Palette, ThemeId};

use super::wrap_layout::{rope_line_has_tab, tab_advance};

pub(super) const MAX_UNWRAPPED_LAYOUT_BYTES: usize = 128 * 1024;
pub(super) const MAX_UNWRAPPED_LAYOUT_COLS: usize = 128 * 1024;
pub(super) const TRUNCATED_LINE_SUFFIX: &str =
    " ... [line truncated; enable Wrap Lines to view]";

pub(super) struct TabMap {
    raw_char_to_vis: Vec<usize>,
    vis_char_to_raw: Vec<usize>,
}

impl TabMap {
    pub(super) fn raw_to_vis(&self, col: usize) -> usize {
        self.raw_char_to_vis
            .get(col)
            .copied()
            .unwrap_or_else(|| self.vis_char_to_raw.len().saturating_sub(1))
    }

    pub(super) fn vis_to_raw(&self, col: usize) -> usize {
        self.vis_char_to_raw
            .get(col)
            .copied()
            .unwrap_or_else(|| self.raw_char_to_vis.len().saturating_sub(1))
    }
}

pub(super) struct CachedLine {
    pub(super) deco_hash: u64,
    pub(super) syntax_complete: bool,
    pub(super) tab_map: Option<TabMap>,
    pub(super) vis_len: usize,
    pub(super) segments: HashMap<usize, Arc<Galley>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CacheEpoch {
    pub(super) revision: u64,
    pub(super) syntax_epoch: u64,
    pub(super) theme_id: ThemeId,
    pub(super) text_color_gamma_bits: u32,
    pub(super) font_generation: u64,
    pub(super) font_bits: u32,
    pub(super) ppp_bits: u32,
    pub(super) wrap_width: Option<usize>,
    pub(super) tab_width: usize,
    pub(super) syntax_highlight: bool,
    pub(super) show_whitespace: bool,
}


impl CachedLine {
    pub(super) fn raw_to_vis(&self, raw_col: usize) -> usize {
        self.tab_map
            .as_ref()
            .map_or(raw_col, |map| map.raw_to_vis(raw_col))
    }
}

/// Counts visual columns along unwrapped logical line `row` up to `target_raw_col`,
/// stopping at [`MAX_UNWRAPPED_LAYOUT_BYTES`] or [`MAX_UNWRAPPED_LAYOUT_COLS`] so
/// huge multi-byte or tabbed lines never clone or scan past the shaped prefix.
/// Returns `(vis_col, truncated)`.
pub(super) fn unwrapped_raw_to_vis_bounded(
    buf: &TextBuffer,
    row: usize,
    target_raw_col: usize,
    tab_width: usize,
) -> (usize, bool) {
    unwrapped_raw_to_vis_bounded_inner(buf, row, target_raw_col, tab_width, None)
}

fn unwrapped_raw_to_vis_bounded_inner(
    buf: &TextBuffer,
    row: usize,
    target_raw_col: usize,
    tab_width: usize,
    known_has_tab: Option<bool>,
) -> (usize, bool) {
    let rope = buf.rope();
    if row >= rope.len_lines() {
        return (0, false);
    }
    let tw = tab_width.max(1);
    let line_slice = rope.line(row);
    let stripped_bytes = buf.stripped_line_len_bytes(row);
    let over_bytes = stripped_bytes > MAX_UNWRAPPED_LAYOUT_BYTES;
    if !over_bytes {
        let has_tab = known_has_tab
            .unwrap_or_else(|| line_slice.chunks().any(|c| c.as_bytes().contains(&b'\t')));
        if !has_tab {
            return (target_raw_col.min(buf.line_len_chars(row)), false);
        }
    }
    let mut bytes = 0usize;
    let mut raw_col = 0usize;
    let mut vis_col = 0usize;
    for chunk in line_slice.chunks() {
        for ch in chunk.chars() {
            if matches!(ch, '\r' | '\n') {
                return (vis_col, false);
            }
            let ch_len = ch.len_utf8();
            let adv = if ch == '\t' {
                tab_advance(vis_col, tw)
            } else {
                1
            };
            if bytes + ch_len > MAX_UNWRAPPED_LAYOUT_BYTES
                || vis_col + adv > MAX_UNWRAPPED_LAYOUT_COLS
            {
                return (vis_col, true);
            }
            if raw_col == target_raw_col {
                return (vis_col, false);
            }
            bytes += ch_len;
            raw_col += 1;
            vis_col += adv;
        }
    }
    (vis_col, false)
}

fn line_prefix_has_tab(line_slice: ropey::RopeSlice<'_>, max_bytes: usize) -> bool {
    let mut rem = max_bytes;
    for chunk in line_slice.chunks() {
        if rem == 0 {
            break;
        }
        let take = chunk.len().min(rem);
        if chunk.as_bytes()[..take].contains(&b'\t') {
            return true;
        }
        rem -= take;
    }
    false
}

/// Estimates the maximum shaped unwrapped column count across the first
/// `sample_lines`, applying the same dual byte/visual-column prefix cap (plus
/// truncation suffix) used when shaping so multi-byte lines do not inflate the
/// horizontal scroll range past the truncated banner.
pub(super) fn estimate_unwrapped_max_cols(
    buf: &TextBuffer,
    sample_lines: usize,
    tab_width: usize,
) -> usize {
    // Cap total bytes scanned on the UI thread across sampled lines so files with
    // thousands of 128 KiB+ lines do not stall the first unwrapped frame.
    const MAX_SAMPLE_SCAN_BYTES: usize = 4 * 1024 * 1024;
    let limit = buf.editor_line_count().min(sample_lines);
    let tw = tab_width.max(1);
    let suffix_cols = TRUNCATED_LINE_SUFFIX.chars().count();
    let cap = MAX_UNWRAPPED_LAYOUT_COLS + suffix_cols;
    let rope = buf.rope();
    let mut max_cols = 0usize;
    let mut scanned_bytes = 0usize;
    for row in 0..limit {
        if max_cols >= cap {
            break;
        }
        let stripped_bytes = buf.stripped_line_len_bytes(row);
        if stripped_bytes.saturating_mul(tw).min(cap) <= max_cols {
            continue;
        }
        if stripped_bytes > MAX_UNWRAPPED_LAYOUT_BYTES
            || stripped_bytes.saturating_mul(tw) > MAX_UNWRAPPED_LAYOUT_COLS
        {
            let line_slice = rope.line(row);
            let inspect_bytes = stripped_bytes.min(MAX_UNWRAPPED_LAYOUT_BYTES);
            let has_tab = if tw > 1 {
                if scanned_bytes.saturating_add(inspect_bytes) > MAX_SAMPLE_SCAN_BYTES {
                    break;
                }
                scanned_bytes += inspect_bytes;
                line_prefix_has_tab(line_slice, inspect_bytes)
            } else {
                false
            };
            let est = if !has_tab && stripped_bytes > MAX_UNWRAPPED_LAYOUT_BYTES {
                // `ropey::RopeSlice::byte_to_char` maps a mid-character byte offset
                // to the owning character index, which equals the count of complete
                // UTF-8 scalar values fitting within `MAX_UNWRAPPED_LAYOUT_BYTES`.
                line_slice.byte_to_char(MAX_UNWRAPPED_LAYOUT_BYTES) + suffix_cols
            } else if !has_tab {
                buf.line_len_chars(row)
            } else {
                // Charge the char-by-char expansion pass against the shared sample budget.
                scanned_bytes = scanned_bytes.saturating_add(inspect_bytes);
                let (vis_len, truncated) =
                    unwrapped_raw_to_vis_bounded_inner(buf, row, usize::MAX, tw, Some(true));
                vis_len + usize::from(truncated) * suffix_cols
            };
            max_cols = max_cols.max(est.min(cap));
        } else {
            max_cols = max_cols.max(buf.line_len_chars(row));
        }
    }
    max_cols
}

pub(super) fn seg_col_to_x(galley: &Galley, col_in_seg: usize) -> f32 {
    galley.pos_from_cursor(CCursor::new(col_in_seg)).min.x
}

/// Appends or coalesces a contiguous whitespace-marker byte span.
fn push_ws_span(ws_spans: &mut Vec<Range<usize>>, start: usize, end: usize) {
    if let Some(last) = ws_spans.last_mut() {
        if last.end == start {
            last.end = end;
            return;
        }
    }
    ws_spans.push(start..end);
}

pub(super) fn expand_tabs(
    raw: &str,
    tab_width: usize,
    show_whitespace: bool,
) -> (String, TabMap, Vec<usize>, Vec<Range<usize>>) {
    let mut vis = String::with_capacity(raw.len() + 16);
    let mut raw_char_to_vis = Vec::new();
    let mut vis_char_to_raw = Vec::new();
    let mut raw_byte_to_vis = vec![0usize; raw.len() + 1];
    let mut ws_spans: Vec<Range<usize>> = Vec::new();
    let mut vis_col = 0usize;
    let mut raw_col = 0usize;

    for (byte_idx, ch) in raw.char_indices() {
        raw_byte_to_vis[byte_idx] = vis.len();
        raw_char_to_vis.push(vis_col);
        if ch == '\t' {
            let spaces = tab_advance(vis_col, tab_width);
            for i in 0..spaces {
                if show_whitespace && i == 0 {
                    let b0 = vis.len();
                    vis.push('→');
                    push_ws_span(&mut ws_spans, b0, vis.len());
                } else {
                    vis.push(' ');
                }
                vis_char_to_raw.push(raw_col);
                vis_col += 1;
            }
        } else if show_whitespace && ch == ' ' {
            let b0 = vis.len();
            vis.push('·');
            push_ws_span(&mut ws_spans, b0, vis.len());
            vis_char_to_raw.push(raw_col);
            vis_col += 1;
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
        ws_spans,
    )
}

/// Replaces ASCII spaces with middle-dot markers in a tab-free text slice and
/// returns the expanded text, a raw-byte-to-expanded-byte offset map, and the
/// whitespace marker spans.
fn expand_spaces_only(raw: &str) -> (String, Vec<usize>, Vec<Range<usize>>) {
    let mut vis = String::with_capacity(raw.len() + 16);
    let mut byte_map = vec![0usize; raw.len() + 1];
    let mut ws_spans: Vec<Range<usize>> = Vec::new();
    for (byte_idx, ch) in raw.char_indices() {
        byte_map[byte_idx] = vis.len();
        if ch == ' ' {
            let b0 = vis.len();
            vis.push('·');
            push_ws_span(&mut ws_spans, b0, vis.len());
        } else {
            vis.push(ch);
        }
        for b in 1..ch.len_utf8() {
            byte_map[byte_idx + b] = vis.len();
        }
    }
    byte_map[raw.len()] = vis.len();
    (vis, byte_map, ws_spans)
}

/// Expands tabs (and ASCII spaces when `show_whitespace` is `true`) in a line
/// window beginning at visual column `start_vis_col` without allocating a full
/// line `TabMap`.
fn expand_tabs_window(
    raw: &str,
    start_vis_col: usize,
    tab_width: usize,
    show_whitespace: bool,
) -> (String, Vec<usize>, Vec<Range<usize>>) {
    let mut vis = String::with_capacity(raw.len() + 16);
    let mut raw_byte_to_vis = vec![0usize; raw.len() + 1];
    let mut ws_spans: Vec<Range<usize>> = Vec::new();
    let mut vis_col = start_vis_col;

    for (byte_idx, ch) in raw.char_indices() {
        let start_vis_byte = vis.len();
        raw_byte_to_vis[byte_idx] = start_vis_byte;
        if ch == '\t' {
            let spaces = tab_advance(vis_col, tab_width);
            for i in 0..spaces {
                if show_whitespace && i == 0 {
                    let b0 = vis.len();
                    vis.push('→');
                    push_ws_span(&mut ws_spans, b0, vis.len());
                } else {
                    vis.push(' ');
                }
                vis_col += 1;
            }
        } else if show_whitespace && ch == ' ' {
            let b0 = vis.len();
            vis.push('·');
            push_ws_span(&mut ws_spans, b0, vis.len());
            vis_col += 1;
        } else {
            vis.push(ch);
            vis_col += 1;
        }
        for b in 1..ch.len_utf8() {
            raw_byte_to_vis[byte_idx + b] = start_vis_byte;
        }
    }
    raw_byte_to_vis[raw.len()] = vis.len();
    (vis, raw_byte_to_vis, ws_spans)
}

/// Slices `window_vis` (whose first character sits at `window_start_vis`) into
/// `(seg_idx, byte_range)` pairs covering `seg_range` at `width`.
fn slice_window_segments(
    window_vis: &str,
    window_start_vis: usize,
    vis_len: usize,
    width: usize,
    seg_range: Range<usize>,
) -> Vec<(usize, Range<usize>)> {
    let mut out = Vec::with_capacity(seg_range.len());
    if seg_range.is_empty() {
        return out;
    }
    if vis_len == 0 {
        out.push((seg_range.start, 0..0));
        return out;
    }
    let first_rel = seg_range.start * width - window_start_vis;
    let last_rel = (seg_range.end * width).min(vis_len) - window_start_vis;
    let mut cur_seg = seg_range.start;
    let mut cur_start_byte: Option<usize> = (first_rel == 0).then_some(0);
    let mut next_cut = ((cur_seg + 1) * width).min(vis_len) - window_start_vis;
    for (char_idx, (byte_idx, _)) in window_vis.char_indices().enumerate() {
        if cur_start_byte.is_none() {
            if char_idx == first_rel {
                cur_start_byte = Some(byte_idx);
            }
            continue;
        }
        if char_idx == next_cut {
            if let Some(sb) = cur_start_byte {
                out.push((cur_seg, sb..byte_idx));
                cur_seg += 1;
            }
            if char_idx >= last_rel || cur_seg >= seg_range.end {
                cur_start_byte = None;
                break;
            }
            cur_start_byte = Some(byte_idx);
            next_cut = ((cur_seg + 1) * width).min(vis_len) - window_start_vis;
        }
    }
    if let Some(sb) = cur_start_byte {
        if cur_seg < seg_range.end {
            out.push((cur_seg, sb..window_vis.len()));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_window_segment_jobs(
    window_raw: &str,
    window_text: &str,
    base_byte: usize,
    byte_map: Option<&[usize]>,
    ws_spans: &[Range<usize>],
    syntax_spans: &[(Range<usize>, Color32)],
    inline_spans: &[(Range<usize>, Color32)],
    search_span: Option<&Range<usize>>,
    seg_byte_ranges: Vec<(usize, Range<usize>)>,
    font_id: &FontId,
    palette: &Palette,
) -> Vec<(usize, LayoutJob)> {
    let window_end_byte = base_byte + window_raw.len();
    let map_range = |r: &Range<usize>| -> Option<Range<usize>> {
        let s = r.start.max(base_byte);
        let e = r.end.min(window_end_byte);
        if s >= e {
            return None;
        }
        let rel_s = floor_char_boundary(window_raw, s - base_byte);
        let rel_e = floor_char_boundary(window_raw, e - base_byte).max(rel_s);
        let mapped = match byte_map {
            Some(bm) => bm[rel_s]..bm[rel_e],
            None => rel_s..rel_e,
        };
        (!mapped.is_empty()).then_some(mapped)
    };

    let mapped_syntax: Vec<(Range<usize>, Color32)> = syntax_spans
        .iter()
        .filter_map(|(r, c)| map_range(r).map(|mr| (mr, *c)))
        .collect();
    let mapped_inline: Vec<(Range<usize>, Color32)> = inline_spans
        .iter()
        .filter_map(|(r, c)| map_range(r).map(|mr| (mr, *c)))
        .collect();
    let mapped_search = search_span.and_then(map_range);

    seg_byte_ranges
        .into_iter()
        .map(|(seg_idx, byte_range)| {
            let job = build_segment_layout_job(
                &window_text[byte_range.clone()],
                byte_range.start,
                &mapped_syntax,
                &mapped_inline,
                mapped_search.as_ref(),
                ws_spans,
                font_id,
                palette,
            );
            (seg_idx, job)
        })
        .collect()
}

/// Builds layout jobs for `seg_range` of logical line `row`. For wrapped lines
/// without tabs, or wrapped tabbed lines backed by a cached `existing_tab_map`,
/// slices only the requested character window from the `Rope` so scrolling a
/// huge single line avoids cloning or re-expanding the entire line. Unwrapped
/// lines exceeding [`MAX_UNWRAPPED_LAYOUT_BYTES`] or [`MAX_UNWRAPPED_LAYOUT_COLS`]
/// are truncated before shaping.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_line_layout_jobs_for_row(
    buf: &TextBuffer,
    row: usize,
    syntax_spans: &[(Range<usize>, Color32)],
    inline_spans: &[(Range<usize>, Color32)],
    search_span: Option<&Range<usize>>,
    font_id: &FontId,
    palette: &Palette,
    wrap_width: Option<usize>,
    tab_width: usize,
    show_whitespace: bool,
    cached_has_tab: Option<bool>,
    existing_tab_map: Option<&TabMap>,
    seg_range: Range<usize>,
) -> (Vec<(usize, LayoutJob)>, Option<TabMap>, usize) {
    let rope = buf.rope();
    if row >= rope.len_lines() {
        return (Vec::new(), None, 0);
    }
    let line_slice = rope.line(row);
    if let Some(width) = wrap_width {
        if let Some(tab_map) = existing_tab_map {
            let vis_len = tab_map.vis_char_to_raw.len().saturating_sub(1);
            let num_segs = vis_len.max(1).div_ceil(width);
            let start_seg = seg_range.start.min(num_segs);
            let end_seg = seg_range.end.min(num_segs);
            if start_seg >= end_seg {
                return (Vec::new(), None, vis_len);
            }
            let first_vis = (start_seg * width).min(vis_len);
            let last_vis = (end_seg * width).min(vis_len);
            let line_chars = buf.line_len_chars(row);
            let first_raw = tab_map.vis_to_raw(first_vis).min(line_chars);
            let last_raw = if last_vis >= vis_len {
                line_chars
            } else {
                let r = tab_map.vis_to_raw(last_vis);
                if tab_map.raw_to_vis(r) < last_vis {
                    (r + 1).min(line_chars)
                } else {
                    r.min(line_chars)
                }
            };
            let window_start_vis = tab_map.raw_to_vis(first_raw);
            let base_byte = line_slice.char_to_byte(first_raw);
            let window_raw = line_slice.slice(first_raw..last_raw).to_string();

            let (window_text, byte_map, ws_spans) = if window_raw.as_bytes().contains(&b'\t') {
                let (vis, bmap, ws) =
                    expand_tabs_window(&window_raw, window_start_vis, tab_width, show_whitespace);
                (Cow::Owned(vis), Some(bmap), ws)
            } else if show_whitespace && window_raw.as_bytes().contains(&b' ') {
                let (vis, bmap, ws) = expand_spaces_only(&window_raw);
                (Cow::Owned(vis), Some(bmap), ws)
            } else {
                (Cow::Borrowed(window_raw.as_str()), None, Vec::new())
            };
            let seg_byte_ranges = slice_window_segments(
                &window_text,
                window_start_vis,
                vis_len,
                width,
                start_seg..end_seg,
            );
            let jobs = build_window_segment_jobs(
                &window_raw,
                &window_text,
                base_byte,
                byte_map.as_deref(),
                &ws_spans,
                syntax_spans,
                inline_spans,
                search_span,
                seg_byte_ranges,
                font_id,
                palette,
            );
            return (jobs, None, vis_len);
        }

        let has_tab = cached_has_tab.unwrap_or_else(|| rope_line_has_tab(line_slice));
        if !has_tab {
            let vis_len = buf.line_len_chars(row);
            let num_segs = vis_len.max(1).div_ceil(width);
            let start_seg = seg_range.start.min(num_segs);
            let end_seg = seg_range.end.min(num_segs);
            if start_seg >= end_seg {
                return (Vec::new(), None, vis_len);
            }
            let first_char = (start_seg * width).min(vis_len);
            let last_char = (end_seg * width).min(vis_len);
            let base_byte = line_slice.char_to_byte(first_char);
            let window_raw = line_slice.slice(first_char..last_char).to_string();

            let (window_text, byte_map, ws_spans) =
                if show_whitespace && window_raw.as_bytes().contains(&b' ') {
                    let (vis, bmap, ws) = expand_spaces_only(&window_raw);
                    (Cow::Owned(vis), Some(bmap), ws)
                } else {
                    (Cow::Borrowed(window_raw.as_str()), None, Vec::new())
                };

            let seg_count = end_seg - start_seg;
            let seg_byte_ranges = if seg_count == 1 {
                vec![(start_seg, 0..window_text.len())]
            } else {
                slice_char_segments(&window_text, width, 0..seg_count)
                    .into_iter()
                    .map(|(rel_seg, range)| (start_seg + rel_seg, range))
                    .collect()
            };
            let jobs = build_window_segment_jobs(
                &window_raw,
                &window_text,
                base_byte,
                byte_map.as_deref(),
                &ws_spans,
                syntax_spans,
                inline_spans,
                search_span,
                seg_byte_ranges,
                font_id,
                palette,
            );
            return (jobs, None, vis_len);
        }
    } else {
        let stripped_bytes = buf.stripped_line_len_bytes(row);
        if stripped_bytes > MAX_UNWRAPPED_LAYOUT_BYTES
            || (stripped_bytes.saturating_mul(tab_width.max(1)) > MAX_UNWRAPPED_LAYOUT_COLS
                && line_slice.chunks().any(|c| c.as_bytes().contains(&b'\t')))
        {
            // Cap unwrapped shaping by both raw UTF-8 bytes and tab-expanded visual
            // columns so long runs of wide tabs cannot inflate a single `LayoutJob`.
            let mut prefix =
                String::with_capacity(stripped_bytes.min(MAX_UNWRAPPED_LAYOUT_BYTES));
            let mut vis_col = 0usize;
            let mut truncated = false;
            'scan: for chunk in line_slice.chunks() {
                for ch in chunk.chars() {
                    if matches!(ch, '\r' | '\n') {
                        break 'scan;
                    }
                    let ch_len = ch.len_utf8();
                    let adv = if ch == '\t' {
                        tab_advance(vis_col, tab_width)
                    } else {
                        1
                    };
                    if prefix.len() + ch_len > MAX_UNWRAPPED_LAYOUT_BYTES
                        || vis_col + adv > MAX_UNWRAPPED_LAYOUT_COLS
                    {
                        truncated = true;
                        break 'scan;
                    }
                    prefix.push(ch);
                    vis_col += adv;
                }
            }
            // `build_line_layout_jobs` clamps every span to `prefix.len()` at UTF-8
            // boundaries and drops empty ranges, so spans pass straight through.
            let (mut jobs, tab_map, vis_len) = build_line_layout_jobs(
                &prefix,
                syntax_spans,
                inline_spans,
                search_span,
                font_id,
                palette,
                None,
                tab_width,
                show_whitespace,
                seg_range,
            );
            if truncated {
                if let Some((_, job)) = jobs.first_mut() {
                    let start = job.text.len();
                    job.text.push_str(TRUNCATED_LINE_SUFFIX);
                    job.sections.push(egui::text::LayoutSection {
                        leading_space: 0.0,
                        byte_range: start..job.text.len(),
                        format: TextFormat {
                            font_id: font_id.clone(),
                            color: palette.muted,
                            background: Color32::TRANSPARENT,
                            ..Default::default()
                        },
                    });
                }
            }
            return (jobs, tab_map, vis_len);
        }
    }

    let raw = buf.line_text(row);
    build_line_layout_jobs(
        &raw,
        syntax_spans,
        inline_spans,
        search_span,
        font_id,
        palette,
        wrap_width,
        tab_width,
        show_whitespace,
        seg_range,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_line_layout_jobs(
    raw: &str,
    syntax_spans: &[(Range<usize>, Color32)],
    inline_spans: &[(Range<usize>, Color32)],
    search_span: Option<&Range<usize>>,
    font_id: &FontId,
    palette: &Palette,
    wrap_width: Option<usize>,
    tab_width: usize,
    show_whitespace: bool,
    seg_range: Range<usize>,
) -> (Vec<(usize, LayoutJob)>, Option<TabMap>, usize) {
    let (text, tab_map, byte_map, ws_spans) = if raw.as_bytes().contains(&b'\t') {
        let (vis, map, bmap, ws) = expand_tabs(raw, tab_width, show_whitespace);
        (Cow::Owned(vis), Some(map), Some(bmap), ws)
    } else if show_whitespace && raw.as_bytes().contains(&b' ') {
        let (vis, bmap, ws) = expand_spaces_only(raw);
        (Cow::Owned(vis), None, Some(bmap), ws)
    } else {
        (Cow::Borrowed(raw), None, None, Vec::new())
    };
    let vis_len = tab_map
        .as_ref()
        .map_or_else(|| text.chars().count(), |m| m.vis_char_to_raw.len().saturating_sub(1));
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

    let seg_byte_ranges: Vec<(usize, Range<usize>)> = match wrap_width {
        None => vec![(0, 0..text.len())],
        Some(width) => {
            let num_segs = vis_len.max(1).div_ceil(width);
            let start_seg = seg_range.start.min(num_segs);
            let end_seg = seg_range.end.min(num_segs);
            if start_seg >= end_seg {
                Vec::new()
            } else if num_segs == 1 {
                vec![(0, 0..text.len())]
            } else {
                slice_char_segments(&text, width, start_seg..end_seg)
            }
        }
    };

    let jobs = seg_byte_ranges
        .into_iter()
        .map(|(seg_idx, byte_range)| {
            let job = build_segment_layout_job(
                &text[byte_range.clone()],
                byte_range.start,
                &mapped_syntax,
                &mapped_inline,
                mapped_search.as_ref(),
                &ws_spans,
                font_id,
                palette,
            );
            (seg_idx, job)
        })
        .collect();

    (jobs, tab_map, vis_len)
}

pub(super) fn slice_char_segments(text: &str, width: usize, seg_range: Range<usize>) -> Vec<(usize, Range<usize>)> {
    let mut out = Vec::with_capacity(seg_range.len());
    let first_char = seg_range.start * width;
    let last_char = seg_range.end * width;
    let mut cur_seg = seg_range.start;
    let mut cur_start_byte: Option<usize> = (first_char == 0).then_some(0);
    for (char_idx, (byte_idx, _)) in text.char_indices().enumerate() {
        if char_idx == first_char && cur_start_byte.is_none() {
            cur_start_byte = Some(byte_idx);
        } else if char_idx > first_char && (char_idx - first_char).is_multiple_of(width) {
            if let Some(sb) = cur_start_byte {
                out.push((cur_seg, sb..byte_idx));
                cur_seg += 1;
            }
            if char_idx >= last_char {
                cur_start_byte = None;
                break;
            }
            cur_start_byte = Some(byte_idx);
        }
    }
    if let Some(sb) = cur_start_byte {
        if cur_seg < seg_range.end {
            out.push((cur_seg, sb..text.len()));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_segment_layout_job(
    seg_text: &str,
    seg_offset: usize,
    mapped_syntax: &[(Range<usize>, Color32)],
    mapped_inline: &[(Range<usize>, Color32)],
    mapped_search: Option<&Range<usize>>,
    ws_spans: &[Range<usize>],
    font_id: &FontId,
    palette: &Palette,
) -> LayoutJob {
    let seg_end = seg_offset + seg_text.len();
    let clip = |r: &Range<usize>| -> Option<Range<usize>> {
        let s = r.start.max(seg_offset);
        let e = r.end.min(seg_end);
        (s < e).then(|| (s - seg_offset)..(e - seg_offset))
    };
    let syn: Vec<(Range<usize>, Color32)> = mapped_syntax
        .iter()
        .filter_map(|(r, c)| clip(r).map(|cr| (cr, *c)))
        .collect();
    let inl: Vec<(Range<usize>, Color32)> = mapped_inline
        .iter()
        .filter_map(|(r, c)| clip(r).map(|cr| (cr, *c)))
        .collect();
    let srch = mapped_search.and_then(clip);
    let ws: Vec<Range<usize>> = ws_spans.iter().filter_map(clip).collect();

    let mut cuts =
        Vec::with_capacity(2 + syn.len() * 2 + inl.len() * 2 + ws.len() * 2 + 2);
    cuts.push(0);
    cuts.push(seg_text.len());
    for (r, _) in &syn {
        cuts.push(r.start);
        cuts.push(r.end);
    }
    for (r, _) in &inl {
        cuts.push(r.start);
        cuts.push(r.end);
    }
    for r in &ws {
        cuts.push(r.start);
        cuts.push(r.end);
    }
    if let Some(sr) = &srch {
        cuts.push(sr.start);
        cuts.push(sr.end);
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut job = LayoutJob {
        text: seg_text.to_owned(),
        ..Default::default()
    };
    job.wrap.max_width = f32::INFINITY;

    let mut syn_idx = 0usize;
    let mut inl_idx = 0usize;
    let mut ws_idx = 0usize;
    for pair in cuts.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        while syn_idx < syn.len() && syn[syn_idx].0.end <= start {
            syn_idx += 1;
        }
        while inl_idx < inl.len() && inl[inl_idx].0.end <= start {
            inl_idx += 1;
        }
        while ws_idx < ws.len() && ws[ws_idx].end <= start {
            ws_idx += 1;
        }
        let is_ws = ws
            .get(ws_idx)
            .is_some_and(|r| r.start <= start && end <= r.end);
        let fg = if is_ws {
            palette.muted
        } else {
            syn.get(syn_idx)
                .filter(|(r, _)| r.start <= start && end <= r.end)
                .map_or(palette.editor_text, |(_, c)| *c)
        };
        let bg = if srch
            .as_ref()
            .is_some_and(|sr| sr.start <= start && end <= sr.end)
        {
            palette.search_match_bg
        } else {
            inl.get(inl_idx)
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
    job
}

/// Returns a copy of `orig` with `preedit` spliced at character column `col_in_seg`
/// so inline IME composition shifts trailing characters right without mutating the buffer.
pub(super) fn splice_preedit_into_layout_job(
    orig: &LayoutJob,
    col_in_seg: usize,
    preedit: &str,
    font_id: &FontId,
    text_color: Color32,
) -> LayoutJob {
    if preedit.is_empty() {
        return orig.clone();
    }
    let split_byte = orig
        .text
        .char_indices()
        .nth(col_in_seg)
        .map_or(orig.text.len(), |(byte_idx, _)| byte_idx);
    let preedit_len = preedit.len();

    let mut text = String::with_capacity(orig.text.len() + preedit_len);
    text.push_str(&orig.text[..split_byte]);
    text.push_str(preedit);
    text.push_str(&orig.text[split_byte..]);

    let mut sections = Vec::with_capacity(orig.sections.len() + 2);
    let mut preedit_inserted = false;
    let push_preedit = |sections: &mut Vec<egui::text::LayoutSection>| {
        sections.push(egui::text::LayoutSection {
            leading_space: 0.0,
            byte_range: split_byte..(split_byte + preedit_len),
            format: TextFormat {
                font_id: font_id.clone(),
                color: text_color,
                background: Color32::TRANSPARENT,
                ..Default::default()
            },
        });
    };

    for sec in &orig.sections {
        if sec.byte_range.end <= split_byte {
            sections.push(sec.clone());
        } else if sec.byte_range.start >= split_byte {
            if !preedit_inserted {
                push_preedit(&mut sections);
                preedit_inserted = true;
            }
            sections.push(egui::text::LayoutSection {
                leading_space: sec.leading_space,
                byte_range: (sec.byte_range.start + preedit_len)
                    ..(sec.byte_range.end + preedit_len),
                format: sec.format.clone(),
            });
        } else {
            sections.push(egui::text::LayoutSection {
                leading_space: sec.leading_space,
                byte_range: sec.byte_range.start..split_byte,
                format: sec.format.clone(),
            });
            if !preedit_inserted {
                push_preedit(&mut sections);
                preedit_inserted = true;
            }
            sections.push(egui::text::LayoutSection {
                leading_space: 0.0,
                byte_range: (split_byte + preedit_len)..(sec.byte_range.end + preedit_len),
                format: sec.format.clone(),
            });
        }
    }
    if !preedit_inserted {
        push_preedit(&mut sections);
    }

    LayoutJob {
        text,
        sections,
        wrap: orig.wrap.clone(),
        first_row_min_height: orig.first_row_min_height,
        // Keep the spliced segment strictly on a single visual row even if raw input contains newlines.
        break_on_newline: false,
        halign: orig.halign,
        justify: orig.justify,
        round_output_to_gui: orig.round_output_to_gui,
    }
}

pub(super) fn hash_row_decoration(inline: &[(Range<usize>, Color32)], search: Option<&Range<usize>>) -> u64 {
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

