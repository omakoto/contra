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

pub(super) fn seg_col_to_x(galley: &Galley, col_in_seg: usize) -> f32 {
    galley.pos_from_cursor(CCursor::new(col_in_seg)).min.x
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

    let push_ws = |ws_spans: &mut Vec<Range<usize>>, start: usize, end: usize| {
        if let Some(last) = ws_spans.last_mut() {
            if last.end == start {
                last.end = end;
                return;
            }
        }
        ws_spans.push(start..end);
    };

    for (byte_idx, ch) in raw.char_indices() {
        raw_byte_to_vis[byte_idx] = vis.len();
        raw_char_to_vis.push(vis_col);
        if ch == '\t' {
            let spaces = tab_advance(vis_col, tab_width);
            for i in 0..spaces {
                if show_whitespace && i == 0 {
                    let b0 = vis.len();
                    vis.push('→');
                    push_ws(&mut ws_spans, b0, vis.len());
                } else {
                    vis.push(' ');
                }
                vis_char_to_raw.push(raw_col);
                vis_col += 1;
            }
        } else if show_whitespace && ch == ' ' {
            let b0 = vis.len();
            vis.push('·');
            push_ws(&mut ws_spans, b0, vis.len());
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
            let b1 = vis.len();
            if let Some(last) = ws_spans.last_mut() {
                if last.end == b0 {
                    last.end = b1;
                } else {
                    ws_spans.push(b0..b1);
                }
            } else {
                ws_spans.push(b0..b1);
            }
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

/// Builds layout jobs for `seg_range` of logical line `row`. For wrapped lines
/// without tabs, slices only the requested character window from the `Rope` so
/// scrolling a huge single line avoids cloning or expanding the entire line.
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
    seg_range: Range<usize>,
) -> (Vec<(usize, LayoutJob)>, Option<TabMap>, usize) {
    let rope = buf.rope();
    if row >= rope.len_lines() {
        return (Vec::new(), None, 0);
    }
    let line_slice = rope.line(row);
    if let Some(width) = wrap_width {
        if !rope_line_has_tab(line_slice) {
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
            let window_end_byte = base_byte + window_raw.len();

            let (window_text, byte_map, ws_spans) =
                if show_whitespace && window_raw.as_bytes().contains(&b' ') {
                    let (vis, bmap, ws) = expand_spaces_only(&window_raw);
                    (std::borrow::Cow::Owned(vis), Some(bmap), ws)
                } else {
                    (std::borrow::Cow::Borrowed(window_raw.as_str()), None, Vec::new())
                };

            let map_range = |r: &Range<usize>| -> Option<Range<usize>> {
                let s = r.start.max(base_byte);
                let e = r.end.min(window_end_byte);
                if s >= e {
                    return None;
                }
                let rel_s = floor_char_boundary(&window_raw, s - base_byte);
                let rel_e = floor_char_boundary(&window_raw, e - base_byte).max(rel_s);
                let mapped = match &byte_map {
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

            let seg_count = end_seg - start_seg;
            let seg_byte_ranges = if seg_count == 1 {
                vec![(0usize, 0..window_text.len())]
            } else {
                slice_char_segments(&window_text, width, 0..seg_count)
            };
            let jobs = seg_byte_ranges
                .into_iter()
                .map(|(rel_seg, byte_range)| {
                    let job = build_segment_layout_job(
                        &window_text[byte_range.clone()],
                        byte_range.start,
                        &mapped_syntax,
                        &mapped_inline,
                        mapped_search.as_ref(),
                        &ws_spans,
                        font_id,
                        palette,
                    );
                    (start_seg + rel_seg, job)
                })
                .collect();
            return (jobs, None, vis_len);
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
    let needs_expand = raw.contains('\t') || (show_whitespace && raw.contains(' '));
    let (text, tab_map, byte_map, ws_spans) = if needs_expand {
        let (vis, map, bmap, ws) = expand_tabs(raw, tab_width, show_whitespace);
        (std::borrow::Cow::Owned(vis), Some(map), Some(bmap), ws)
    } else {
        (std::borrow::Cow::Borrowed(raw), None, None, Vec::new())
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

