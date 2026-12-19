use std::ops::Range;

use crate::text_buf::{rope_slice_stripped, TextBuffer};

use super::DEFAULT_EDITOR_TAB_WIDTH;

const WRAP_BLOCK_SIZE: usize = 64;

/// Caches per-line visual row counts and a Fenwick tree of block sums when hard
/// line wrapping is enabled so single-line edits run in O(log(lines / 64)) and
/// coordinate queries run in O(log(lines / 64) + 64). When wrapping is disabled,
/// all coordinate mappings run in O(1) with no allocation.
pub(super) struct WrapLayout {
    revision: u64,
    pub(super) wrap_width: Option<usize>,
    pub(super) tab_width: usize,
    line_rows: Vec<u32>,
    block_tree: Vec<usize>,
    total_vis_rows: usize,
}

impl Default for WrapLayout {
    fn default() -> Self {
        Self {
            revision: 0,
            wrap_width: None,
            tab_width: DEFAULT_EDITOR_TAB_WIDTH,
            line_rows: Vec::new(),
            block_tree: Vec::new(),
            total_vis_rows: 0,
        }
    }
}

impl WrapLayout {
    pub(super) fn sync(&mut self, buf: &TextBuffer, wrap_width: Option<usize>, tab_width: usize) {
        let tab_width = tab_width.max(1);
        let line_count = buf.editor_line_count();
        if self.wrap_width == wrap_width
            && self.tab_width == tab_width
            && (wrap_width.is_none()
                || (self.revision == buf.revision() && self.line_rows.len() == line_count))
        {
            return;
        }
        let Some(width) = wrap_width else {
            self.revision = buf.revision();
            self.wrap_width = None;
            self.tab_width = tab_width;
            self.line_rows.clear();
            self.block_tree.clear();
            self.total_vis_rows = 0;
            return;
        };

        let can_incremental = self.wrap_width == wrap_width
            && self.tab_width == tab_width
            && !self.line_rows.is_empty()
            && buf.revision() == self.revision.wrapping_add(1);
        if can_incremental {
            if let Some((edit_rev, span)) = buf.last_edit_span() {
                if edit_rev == buf.revision()
                    && span.start_line <= span.old_end_line
                    && span.start_line <= span.new_end_line
                    && span.old_end_line <= self.line_rows.len()
                {
                    let expected_len = self.line_rows.len()
                        - (span.old_end_line - span.start_line)
                        + (span.new_end_line - span.start_line);
                    if expected_len == line_count {
                        self.revision = buf.revision();
                        if span.old_end_line == span.new_end_line {
                            for line in span.start_line..span.new_end_line {
                                let new_r = line_visual_rows(buf, line, width, tab_width);
                                let old_r = self.line_rows[line];
                                if new_r != old_r {
                                    self.line_rows[line] = new_r;
                                    let delta = new_r as isize - old_r as isize;
                                    self.total_vis_rows =
                                        (self.total_vis_rows as isize + delta) as usize;
                                    fenwick_add(&mut self.block_tree, line / WRAP_BLOCK_SIZE, delta);
                                }
                            }
                        } else {
                            let replacement = (span.start_line..span.new_end_line)
                                .map(|line| line_visual_rows(buf, line, width, tab_width));
                            self.line_rows
                                .splice(span.start_line..span.old_end_line, replacement);
                            let (tree, total) = fenwick_build(&self.line_rows);
                            self.block_tree = tree;
                            self.total_vis_rows = total;
                        }
                        return;
                    }
                }
            }
        }

        self.revision = buf.revision();
        self.wrap_width = wrap_width;
        self.tab_width = tab_width;
        self.line_rows.clear();
        self.line_rows.reserve(line_count);
        for line in 0..line_count {
            self.line_rows
                .push(line_visual_rows(buf, line, width, tab_width));
        }
        let (tree, total) = fenwick_build(&self.line_rows);
        self.block_tree = tree;
        self.total_vis_rows = total;
    }

    pub(super) fn clear(&mut self) {
        self.revision = u64::MAX;
        self.line_rows.clear();
        self.block_tree.clear();
        self.total_vis_rows = 0;
    }

    pub(super) fn sync_current(&mut self, buf: &TextBuffer) {
        self.sync(buf, self.wrap_width, self.tab_width);
    }

    pub(super) fn visible_segments_for_line(
        &self,
        row: usize,
        visible_vis: &Range<usize>,
        line_count: usize,
    ) -> Range<usize> {
        if self.wrap_width.is_none() {
            return 0..1;
        }
        let row_start = self.line_to_visual_start(row, line_count);
        let seg_count = self
            .line_rows
            .get(row)
            .copied()
            .unwrap_or(1)
            .max(1) as usize;
        let s0 = visible_vis.start.saturating_sub(row_start).min(seg_count);
        let s1 = visible_vis.end.saturating_sub(row_start).min(seg_count);
        s0..s1.max(s0)
    }

    pub(super) fn total_visual_rows(&self, line_count: usize) -> usize {
        if self.wrap_width.is_some() && !self.line_rows.is_empty() {
            self.total_vis_rows
        } else {
            line_count
        }
    }

    pub(super) fn line_to_visual_start(&self, line: usize, line_count: usize) -> usize {
        if self.wrap_width.is_some() && !self.line_rows.is_empty() {
            let clamped = line.min(self.line_rows.len());
            if clamped == self.line_rows.len() {
                return self.total_vis_rows;
            }
            let block = clamped / WRAP_BLOCK_SIZE;
            let mut sum = fenwick_prefix(&self.block_tree, block);
            for &r in &self.line_rows[block * WRAP_BLOCK_SIZE..clamped] {
                sum += r as usize;
            }
            sum
        } else {
            line.min(line_count)
        }
    }

    pub(super) fn visual_row_to_line(&self, vis_row: usize, line_count: usize) -> (usize, usize) {
        if line_count == 0 {
            return (0, 0);
        }
        if self.wrap_width.is_some() && !self.line_rows.is_empty() {
            let max_lines = self.line_rows.len().min(line_count);
            let total = if max_lines == self.line_rows.len() {
                self.total_vis_rows
            } else {
                self.line_to_visual_start(max_lines, line_count)
            };
            let clamped = vis_row.min(total.saturating_sub(1));
            let (block, mut acc) = fenwick_find_block(&self.block_tree, clamped);
            let start = (block * WRAP_BLOCK_SIZE).min(max_lines - 1);
            let end = ((block + 1) * WRAP_BLOCK_SIZE).min(max_lines);
            for (line, &row_count) in (start..end).zip(&self.line_rows[start..end]) {
                let rows = row_count as usize;
                if acc + rows > clamped {
                    return (line, clamped - acc);
                }
                acc += rows;
            }
            let last = max_lines - 1;
            let last_rows = self.line_rows[last] as usize;
            (last, last_rows.saturating_sub(1))
        } else {
            (vis_row.min(line_count - 1), 0)
        }
    }

    pub(super) fn visual_row_to_fractional_line(&self, vis_row_f: f32, line_count: usize) -> f32 {
        if line_count == 0 {
            return 0.0;
        }
        if self.wrap_width.is_some() && !self.line_rows.is_empty() {
            let total = self.total_vis_rows as f32;
            let v = vis_row_f.clamp(0.0, total);
            if v >= total {
                return line_count as f32;
            }
            let (line, _) = self.visual_row_to_line(v.floor() as usize, line_count);
            let start = self.line_to_visual_start(line, line_count) as f32;
            let rows = self.line_rows[line].max(1) as f32;
            line as f32 + ((v - start) / rows).clamp(0.0, 1.0)
        } else {
            vis_row_f.clamp(0.0, line_count as f32)
        }
    }

    pub(super) fn fractional_line_to_visual_row(&self, line_f: f32, line_count: usize) -> f32 {
        if line_count == 0 {
            return 0.0;
        }
        if self.wrap_width.is_some() && !self.line_rows.is_empty() {
            if line_f <= 0.0 {
                return 0.0;
            }
            if line_f >= line_count as f32 {
                return self.total_vis_rows as f32;
            }
            let idx = (line_f.floor() as usize).min(self.line_rows.len() - 1);
            let frac = (line_f - idx as f32).clamp(0.0, 1.0);
            let start = self.line_to_visual_start(idx, line_count) as f32;
            let rows = self.line_rows[idx] as f32;
            start + frac * rows
        } else {
            line_f.clamp(0.0, line_count as f32)
        }
    }

    pub(super) fn visible_logical_lines(&self, vis_rows: Range<usize>, line_count: usize) -> Range<usize> {
        if vis_rows.is_empty() || line_count == 0 {
            return 0..0;
        }
        let start = self.visual_row_to_line(vis_rows.start, line_count).0;
        let end = (self
            .visual_row_to_line(vis_rows.end.saturating_sub(1), line_count)
            .0
            + 1)
            .min(line_count);
        start..end
    }
}

fn line_visual_rows(buf: &TextBuffer, line: usize, wrap_width: usize, tab_width: usize) -> u32 {
    let vis_len = line_visual_len(buf, line, tab_width);
    vis_len.max(1).div_ceil(wrap_width).min(u32::MAX as usize) as u32
}

fn fenwick_build(line_rows: &[u32]) -> (Vec<usize>, usize) {
    let num_blocks = line_rows.len().div_ceil(WRAP_BLOCK_SIZE);
    let mut tree = vec![0usize; num_blocks + 1];
    let mut total = 0usize;
    for (b, chunk) in line_rows.chunks(WRAP_BLOCK_SIZE).enumerate() {
        let sum: usize = chunk.iter().map(|&r| r as usize).sum();
        tree[b + 1] = sum;
        total += sum;
    }
    for i in 1..=num_blocks {
        let parent = i + (i & i.wrapping_neg());
        if parent <= num_blocks {
            tree[parent] += tree[i];
        }
    }
    (tree, total)
}

fn fenwick_add(tree: &mut [usize], block: usize, delta: isize) {
    let mut i = block + 1;
    while i < tree.len() {
        tree[i] = (tree[i] as isize + delta) as usize;
        i += i & i.wrapping_neg();
    }
}

fn fenwick_prefix(tree: &[usize], block_count: usize) -> usize {
    let mut sum = 0usize;
    let mut i = block_count.min(tree.len().saturating_sub(1));
    while i > 0 {
        sum += tree[i];
        i &= i - 1;
    }
    sum
}

/// Returns `(block_idx, prefix_sum_before_block)` for the largest block whose
/// starting visual row is `<= target`.
fn fenwick_find_block(tree: &[usize], target: usize) -> (usize, usize) {
    let n = tree.len().saturating_sub(1);
    if n == 0 {
        return (0, 0);
    }
    let mut idx = 0usize;
    let mut acc = 0usize;
    let mut step = n.next_power_of_two();
    while step > 0 {
        let next = idx + step;
        if next < n && acc + tree[next] <= target {
            acc += tree[next];
            idx = next;
        }
        step >>= 1;
    }
    (idx, acc)
}

pub(super) fn tab_advance(vis_col: usize, tab_width: usize) -> usize {
    let w = tab_width.max(1);
    w - (vis_col % w)
}

pub(super) fn rope_line_has_tab(slice: ropey::RopeSlice<'_>) -> bool {
    slice.chunks().any(|chunk| chunk.as_bytes().contains(&b'\t'))
}

pub(super) fn line_visual_len(buf: &TextBuffer, line: usize, tab_width: usize) -> usize {
    let rope = buf.rope();
    if line >= rope.len_lines() {
        return 0;
    }
    let slice = rope.line(line);
    if !rope_line_has_tab(slice) {
        return buf.line_len_chars(line);
    }
    let body = rope_slice_stripped(slice);
    let mut vis_col = 0usize;
    for ch in body.chars() {
        if ch == '\t' {
            vis_col += tab_advance(vis_col, tab_width);
        } else {
            vis_col += 1;
        }
    }
    vis_col
}

pub(super) fn line_raw_to_vis_col(
    buf: &TextBuffer,
    line: usize,
    raw_col: usize,
    tab_width: usize,
) -> (usize, usize) {
    let rope = buf.rope();
    if line >= rope.len_lines() {
        return (0, 0);
    }
    let slice = rope.line(line);
    if !rope_line_has_tab(slice) {
        let len = buf.line_len_chars(line);
        return (raw_col.min(len), len);
    }
    let body = rope_slice_stripped(slice);
    let mut vis_col = 0usize;
    let mut target_vis = None;
    for (idx, ch) in body.chars().enumerate() {
        if idx == raw_col {
            target_vis = Some(vis_col);
        }
        if ch == '\t' {
            vis_col += tab_advance(vis_col, tab_width);
        } else {
            vis_col += 1;
        }
    }
    (target_vis.unwrap_or(vis_col), vis_col)
}

pub(super) fn line_vis_to_raw_col(buf: &TextBuffer, line: usize, target_vis: usize, tab_width: usize) -> usize {
    let rope = buf.rope();
    if line >= rope.len_lines() {
        return 0;
    }
    let slice = rope.line(line);
    if !rope_line_has_tab(slice) {
        return target_vis.min(buf.line_len_chars(line));
    }
    let body = rope_slice_stripped(slice);
    let mut vis_col = 0usize;
    let mut raw_col = 0usize;
    for ch in body.chars() {
        let next_vis = if ch == '\t' {
            vis_col + tab_advance(vis_col, tab_width)
        } else {
            vis_col + 1
        };
        if target_vis < next_vis {
            return raw_col;
        }
        vis_col = next_vis;
        raw_col += 1;
    }
    raw_col
}

pub(super) fn vis_col_to_segment(vis_col: usize, vis_len: usize, wrap_width: Option<usize>) -> (usize, usize) {
    match wrap_width {
        None => (0, vis_col),
        Some(width) => {
            let num_segs = vis_len.max(1).div_ceil(width);
            let seg = (vis_col / width).min(num_segs - 1);
            (seg, vis_col - seg * width)
        }
    }
}

