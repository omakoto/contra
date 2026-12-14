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

use crate::syntax::{CompiledFiletypeMappings, SyntaxCache, SyntaxRow, SyntaxSelection};
use crate::text_buf::{
    char_to_byte_idx, floor_char_boundary, rope_slice_stripped, DiskStamp, EditGroup, Pos,
    TextBuffer,
};
use crate::theme::{Palette, ThemeId};

const DEFAULT_EDITOR_TAB_WIDTH: usize = 8;
const TEXT_LEFT_PAD: f32 = 6.0;
const TEXT_RIGHT_PAD: f32 = 40.0;
const WRAP_RIGHT_PAD: f32 = 16.0;
const ROW_PAD_Y: f32 = 2.0;
const MAX_GALLEY_CACHE: usize = 256;
const MAX_LINE_SEGMENTS_CACHE: usize = 256;
const INITIAL_WIDTH_SAMPLE_LINES: usize = 4096;
const WRAP_BLOCK_SIZE: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditorViewOptions {
    pub wrap_lines: bool,
    pub wrap_width: usize,
    pub show_line_numbers: bool,
    pub tab_width: usize,
    pub insert_spaces_for_tabs: bool,
    pub highlight_current_line: bool,
    pub syntax_highlight: bool,
    pub show_whitespace: bool,
}

impl Default for EditorViewOptions {
    fn default() -> Self {
        Self {
            wrap_lines: false,
            wrap_width: 100,
            show_line_numbers: true,
            tab_width: DEFAULT_EDITOR_TAB_WIDTH,
            insert_spaces_for_tabs: true,
            highlight_current_line: true,
            syntax_highlight: true,
            show_whitespace: false,
        }
    }
}

impl EditorViewOptions {
    pub fn active_wrap_width(self) -> Option<usize> {
        self.wrap_lines.then_some(self.wrap_width.max(1))
    }

    pub fn effective_tab_width(self) -> usize {
        self.tab_width.max(1)
    }
}

pub fn gutter_width_for_lines(line_count: usize, char_w: f32, show_line_numbers: bool) -> f32 {
    if show_line_numbers {
        let digits = line_count.max(1).to_string().len().max(3);
        (digits as f32 * char_w + 16.0).ceil()
    } else {
        0.0
    }
}

/// Computes how many monospace columns fit in an editor pane without triggering
/// a horizontal scrollbar when wrapping to the visible window/pane width.
pub fn wrap_cols_for_pane_width(
    pane_width: f32,
    gutter_width: f32,
    char_w: f32,
    scrollbar_reserve: f32,
) -> usize {
    let text_area =
        pane_width - gutter_width - scrollbar_reserve - TEXT_LEFT_PAD - WRAP_RIGHT_PAD;
    (text_area / char_w.max(4.0)).floor().max(1.0) as usize
}

/// Caches per-line visual row counts and a Fenwick tree of block sums when hard
/// line wrapping is enabled so single-line edits run in O(log(lines / 64)) and
/// coordinate queries run in O(log(lines / 64) + 64). When wrapping is disabled,
/// all coordinate mappings run in O(1) with no allocation.
struct WrapLayout {
    revision: u64,
    wrap_width: Option<usize>,
    tab_width: usize,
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
    fn sync(&mut self, buf: &TextBuffer, wrap_width: Option<usize>, tab_width: usize) {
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

    fn clear(&mut self) {
        self.revision = u64::MAX;
        self.line_rows.clear();
        self.block_tree.clear();
        self.total_vis_rows = 0;
    }

    fn sync_current(&mut self, buf: &TextBuffer) {
        self.sync(buf, self.wrap_width, self.tab_width);
    }

    fn visible_segments_for_line(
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

    fn total_visual_rows(&self, line_count: usize) -> usize {
        if self.wrap_width.is_some() && !self.line_rows.is_empty() {
            self.total_vis_rows
        } else {
            line_count
        }
    }

    fn line_to_visual_start(&self, line: usize, line_count: usize) -> usize {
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

    fn visual_row_to_line(&self, vis_row: usize, line_count: usize) -> (usize, usize) {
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

    fn visual_row_to_fractional_line(&self, vis_row_f: f32, line_count: usize) -> f32 {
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

    fn fractional_line_to_visual_row(&self, line_f: f32, line_count: usize) -> f32 {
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

    fn visible_logical_lines(&self, vis_rows: Range<usize>, line_count: usize) -> Range<usize> {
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

fn tab_advance(vis_col: usize, tab_width: usize) -> usize {
    let w = tab_width.max(1);
    w - (vis_col % w)
}

fn line_visual_len(buf: &TextBuffer, line: usize, tab_width: usize) -> usize {
    let rope = buf.rope();
    if line >= rope.len_lines() {
        return 0;
    }
    let slice = rope.line(line);
    let body = rope_slice_stripped(slice);
    if !body.as_bytes().contains(&b'\t') {
        return body.chars().count();
    }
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

fn line_raw_to_vis_col(
    buf: &TextBuffer,
    line: usize,
    raw_col: usize,
    tab_width: usize,
) -> (usize, usize) {
    let rope = buf.rope();
    if line >= rope.len_lines() {
        return (0, 0);
    }
    let body = rope_slice_stripped(rope.line(line));
    if !body.as_bytes().contains(&b'\t') {
        let len = body.chars().count();
        return (raw_col.min(len), len);
    }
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

fn line_vis_to_raw_col(buf: &TextBuffer, line: usize, target_vis: usize, tab_width: usize) -> usize {
    let rope = buf.rope();
    if line >= rope.len_lines() {
        return 0;
    }
    let body = rope_slice_stripped(rope.line(line));
    if !body.as_bytes().contains(&b'\t') {
        return target_vis.min(body.chars().count());
    }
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

fn vis_col_to_segment(vis_col: usize, vis_len: usize, wrap_width: Option<usize>) -> (usize, usize) {
    match wrap_width {
        None => (0, vis_col),
        Some(width) => {
            let num_segs = vis_len.max(1).div_ceil(width);
            let seg = (vis_col / width).min(num_segs - 1);
            (seg, vis_col - seg * width)
        }
    }
}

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

struct CachedLine {
    deco_hash: u64,
    tab_map: Option<TabMap>,
    vis_len: usize,
    segments: HashMap<usize, Arc<Galley>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheEpoch {
    revision: u64,
    syntax_epoch: u64,
    theme_id: ThemeId,
    font_generation: u64,
    font_bits: u32,
    ppp_bits: u32,
    wrap_width: Option<usize>,
    tab_width: usize,
    syntax_highlight: bool,
    show_whitespace: bool,
}

pub struct EditorPane {
    pub buf: TextBuffer,
    pub syntax: SyntaxCache,
    syntax_hint: Option<PathBuf>,
    pub label: String,
    pub path: Option<PathBuf>,
    pub save_path: Option<PathBuf>,
    pub read_only: bool,
    pub notice: Option<String>,
    pub loading: bool,
    pub disk_stamp: DiskStamp,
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
    wrap_layout: WrapLayout,
    cache_epoch: CacheEpoch,
    galley_cache: HashMap<usize, CachedLine>,
    pending_scroll_to_cursor: bool,
    pub search_match: Option<(Pos, Pos)>,
}

impl EditorPane {
    pub fn new(
        label: String,
        path: Option<PathBuf>,
        save_path: Option<PathBuf>,
        read_only: bool,
        mappings: &CompiledFiletypeMappings,
        theme_id: ThemeId,
    ) -> Self {
        let syntax = SyntaxCache::new(path.as_deref(), None, mappings, theme_id);
        let syntax_hint = path.clone();
        Self {
            buf: TextBuffer::new(),
            syntax,
            syntax_hint,
            label,
            path,
            save_path,
            read_only,
            notice: None,
            loading: false,
            disk_stamp: DiskStamp::Untracked,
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
            wrap_layout: WrapLayout::default(),
            cache_epoch: CacheEpoch {
                revision: 0,
                syntax_epoch: 0,
                theme_id,
                font_generation: 0,
                font_bits: 0,
                ppp_bits: 0,
                wrap_width: None,
                tab_width: DEFAULT_EDITOR_TAB_WIDTH,
                syntax_highlight: true,
                show_whitespace: false,
            },
            galley_cache: HashMap::new(),
            pending_scroll_to_cursor: false,
            search_match: None,
        }
    }

    pub fn set_buffer(
        &mut self,
        buf: TextBuffer,
        syntax_hint: Option<&PathBuf>,
        mappings: &CompiledFiletypeMappings,
    ) {
        let first_line = (buf.editor_line_count() > 0).then(|| buf.line_text(0).into_owned());
        self.estimated_max_cols = buf.estimate_max_line_cols(INITIAL_WIDTH_SAMPLE_LINES).max(40);
        self.max_line_px = 0.0;
        self.buf = buf;
        self.syntax_hint = syntax_hint.cloned().or_else(|| self.path.clone());
        self.syntax
            .set_target(self.syntax_hint.as_deref(), first_line.as_deref(), mappings);
        self.syntax.invalidate_from(0);
        self.cursor = Pos::default();
        self.anchor = None;
        self.desired_col = None;
        self.search_match = None;
        self.wrap_layout.clear();
        self.wrap_layout.sync_current(&self.buf);
        self.galley_cache.clear();
    }

    pub fn refresh_syntax_target(&mut self, mappings: &CompiledFiletypeMappings) {
        let first_line = (self.buf.editor_line_count() > 0).then(|| self.buf.line_text(0).into_owned());
        let prev_epoch = self.syntax.epoch();
        let hint = self.syntax_hint.as_deref().or(self.path.as_deref());
        self.syntax.set_target(hint, first_line.as_deref(), mappings);
        if self.syntax.epoch() != prev_epoch {
            self.galley_cache.clear();
        }
    }

    pub fn set_syntax_selection(&mut self, selection: SyntaxSelection) {
        let prev_epoch = self.syntax.epoch();
        self.syntax.set_selection(selection);
        if self.syntax.epoch() != prev_epoch {
            self.galley_cache.clear();
        }
    }

    pub fn sync_wrap_layout(&mut self, view_opts: EditorViewOptions) {
        self.wrap_layout.sync(
            &self.buf,
            view_opts.active_wrap_width(),
            view_opts.effective_tab_width(),
        );
    }

    pub fn total_visual_rows(&self) -> usize {
        self.wrap_layout.total_visual_rows(self.buf.editor_line_count())
    }

    pub fn line_to_visual_start(&self, line: usize) -> usize {
        self.wrap_layout
            .line_to_visual_start(line, self.buf.editor_line_count())
    }

    pub fn visual_row_to_fractional_line(&self, vis_row_f: f32) -> f32 {
        self.wrap_layout
            .visual_row_to_fractional_line(vis_row_f, self.buf.editor_line_count())
    }

    pub fn fractional_line_to_visual_row(&self, line_f: f32) -> f32 {
        self.wrap_layout
            .fractional_line_to_visual_row(line_f, self.buf.editor_line_count())
    }

    pub fn visible_logical_lines(&self, scroll_y: f32, viewport_h: f32, row_h: f32) -> Range<usize> {
        let total = self.total_visual_rows();
        let start = (scroll_y / row_h).floor().max(0.0) as usize;
        let count = ((viewport_h / row_h).ceil() as usize) + 2;
        let vis_range = start.saturating_sub(1)..(start + count).min(total);
        self.wrap_layout
            .visible_logical_lines(vis_range, self.buf.editor_line_count())
    }

    pub fn is_editable(&self) -> bool {
        !self.read_only && !self.loading
    }

    pub fn can_save(&self) -> bool {
        !self.read_only && self.save_path.is_some()
    }

    pub fn has_external_disk_change(&self) -> bool {
        if !self.can_save() || self.loading {
            return false;
        }
        let Some(target) = &self.save_path else {
            return false;
        };
        self.disk_stamp.differs_from_path(target)
    }

    pub fn save(&mut self) -> Result<(), String> {
        if self.loading {
            return Err("Pane is still loading".into());
        }
        if self.read_only {
            return Err("Pane is read-only".into());
        }
        let Some(target) = self.save_path.clone() else {
            return Err("No target save path".into());
        };
        self.buf
            .save_to_path(&target)
            .map_err(|err| format!("Failed to save {}: {err}", target.display()))?;
        self.disk_stamp = DiskStamp::from_path(&target);
        Ok(())
    }

    /// Saves the pane buffer to `target`. For writable panes this rebinds the
    /// pane's path, label, and syntax highlighter; for read-only panes it writes
    /// a copy without mutating the pane's read-only state.
    pub fn save_as(
        &mut self,
        target: PathBuf,
        mappings: &CompiledFiletypeMappings,
    ) -> Result<bool, String> {
        if self.read_only {
            self.buf
                .write_copy_to_path(&target)
                .map_err(|err| format!("Failed to save {}: {err}", target.display()))?;
            return Ok(false);
        }
        self.buf
            .save_to_path(&target)
            .map_err(|err| format!("Failed to save {}: {err}", target.display()))?;
        self.disk_stamp = DiskStamp::from_path(&target);
        self.label = crate::path_display_name(&target);
        self.path = Some(target.clone());
        self.save_path = Some(target.clone());
        self.syntax_hint = Some(target.clone());
        let first_line = (self.buf.editor_line_count() > 0).then(|| self.buf.line_text(0).into_owned());
        self.syntax
            .set_target(Some(target.as_path()), first_line.as_deref(), mappings);
        self.syntax.invalidate_from(0);
        self.galley_cache.clear();
        Ok(true)
    }

    /// Replaces the active selection when it matches `query`, returning `true`
    /// if the buffer was modified.
    pub fn replace_selection_if_matches(
        &mut self,
        query: &str,
        replacement: &str,
        case_sensitive: bool,
    ) -> bool {
        if !self.is_editable() {
            return false;
        }
        let Some((start, end)) = self.selection() else {
            return false;
        };
        let selected = self.buf.slice_range(start, end);
        if !crate::text_buf::text_matches_query(&selected, query, case_sensitive) {
            return false;
        }
        let start_char = self.buf.pos_to_char(start);
        let end_char = self.buf.pos_to_char(end);
        let normalized = self.buf.normalize_text_eols(replacement);
        let prev_rev = self.buf.revision();
        let after = self.buf.replace_chars(
            start_char..end_char,
            &normalized,
            self.cursor,
            self.anchor,
            EditGroup::Discrete,
        );
        if self.buf.revision() == prev_rev {
            return false;
        }
        self.wrap_layout.sync_current(&self.buf);
        self.cursor = after;
        self.anchor = None;
        self.desired_col = None;
        self.search_match = None;
        self.pending_scroll_to_cursor = true;
        true
    }

    /// Replaces all occurrences of `query` in this pane in one undoable edit,
    /// returning the number of replacements made.
    pub fn replace_all_matches(
        &mut self,
        query: &str,
        replacement: &str,
        case_sensitive: bool,
    ) -> usize {
        if !self.is_editable() {
            return 0;
        }
        let prev_rev = self.buf.revision();
        let (count, after) = self.buf.replace_all(
            query,
            replacement,
            case_sensitive,
            self.cursor,
            self.anchor,
        );
        if count > 0 && self.buf.revision() != prev_rev {
            self.wrap_layout.sync_current(&self.buf);
            self.cursor = after;
            self.anchor = None;
            self.desired_col = None;
            self.search_match = None;
            self.pending_scroll_to_cursor = true;
            count
        } else {
            0
        }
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
        if !self.is_editable() {
            return false;
        }
        let step = self.buf.undo();
        self.apply_history_step(step)
    }

    pub fn redo(&mut self) -> bool {
        if !self.is_editable() {
            return false;
        }
        let step = self.buf.redo();
        self.apply_history_step(step)
    }

    fn apply_history_step(&mut self, step: Option<(Pos, Option<Pos>)>) -> bool {
        let Some((cursor, anchor)) = step else {
            return false;
        };
        self.wrap_layout.sync_current(&self.buf);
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
        if !self.is_editable() {
            return false;
        }
        let prev_rev = self.buf.revision();
        let next_cursor = self
            .buf
            .replace_line_range(range, replacement, self.cursor, self.anchor);
        if self.buf.revision() == prev_rev {
            return false;
        }
        self.cursor = next_cursor;
        self.wrap_layout.sync_current(&self.buf);
        self.anchor = None;
        self.desired_col = None;
        self.search_match = None;
        self.pending_scroll_to_cursor = true;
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
        let vis_start = self.line_to_visual_start(line) as f32;
        let target_y = vis_start * row_height - viewport_height * 0.35;
        let max_y = (self.total_visual_rows() as f32 * row_height - viewport_height).max(0.0);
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
        font_generation: u64,
        view_opts: EditorViewOptions,
        palette: &Palette,
        rect: Rect,
        request_focus: bool,
        keyboard_enabled: bool,
        mut decorate: impl FnMut(usize) -> RowDecoration,
    ) -> PaneRenderOutput {
        self.syntax.set_theme(palette.id);
        let wrap_width = view_opts.active_wrap_width();
        let tab_width = view_opts.effective_tab_width();
        self.wrap_layout.sync(&self.buf, wrap_width, tab_width);
        let font_bits = font_id.size.to_bits();
        let ppp_bits = ui.ctx().pixels_per_point().to_bits();
        if self.cache_epoch.font_generation != font_generation
            || self.cache_epoch.font_bits != font_bits
            || self.cache_epoch.ppp_bits != ppp_bits
            || self.cache_epoch.wrap_width != wrap_width
            || self.cache_epoch.tab_width != tab_width
            || self.cache_epoch.show_whitespace != view_opts.show_whitespace
        {
            self.max_line_px = 0.0;
            if self.cache_epoch.wrap_width != wrap_width || self.cache_epoch.tab_width != tab_width
            {
                self.desired_col = None;
            }
        }

        let row_height = editor_row_height(ui, font_id);
        let char_w = ui.fonts(|f| f.glyph_width(font_id, 'M').max(4.0));
        let line_count = self.buf.editor_line_count();
        let total_vis_rows = self.total_visual_rows();
        let gutter_width =
            gutter_width_for_lines(line_count, char_w, view_opts.show_line_numbers);

        let gutter_rect = Rect::from_min_max(rect.min, Pos2::new(rect.min.x + gutter_width, rect.max.y));
        let scroll_outer = Rect::from_min_max(Pos2::new(gutter_rect.max.x, rect.min.y), rect.max);
        let est_w = scroll_outer.width().min(self.last_inner_size.x.max(row_height)).max(char_w * 4.0);
        let est_h = scroll_outer.height().min(self.last_inner_size.y.max(row_height)).max(row_height);

        let right_pad = if wrap_width.is_some() {
            WRAP_RIGHT_PAD
        } else {
            TEXT_RIGHT_PAD
        };
        let min_content_w = match wrap_width {
            Some(w) => w as f32 * char_w + TEXT_LEFT_PAD + right_pad,
            None => self.estimated_max_cols as f32 * char_w + TEXT_LEFT_PAD + right_pad,
        };
        self.max_line_px = self.max_line_px.max(min_content_w);
        let scrollbar_reserve = if ui.spacing().scroll.floating {
            0.0
        } else {
            ui.spacing().scroll.allocated_width()
        };
        let content_w = self
            .max_line_px
            .max((scroll_outer.width() - scrollbar_reserve).max(0.0));
        let total_height = (total_vis_rows as f32 * row_height).max(scroll_outer.height());

        if self.pending_scroll_to_cursor {
            self.ensure_cursor_visible(row_height, est_h, est_w, char_w, wrap_width);
            self.pending_scroll_to_cursor = false;
        }

        let mut out = PaneRenderOutput {
            edited: false,
            focused: ui.memory(|m| m.has_focus(id)),
            viewport_rect: scroll_outer,
            used_scroll_y: self.scroll_y,
            row_height,
            max_scroll_y: (total_height - est_h).max(0.0),
            max_scroll_x: (content_w - est_w).max(0.0),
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
            let (_, content_rect) = ui.allocate_space(vec2(content_w, total_height));
            let response = ui
                .interact(content_rect, id, Sense::click_and_drag())
                .on_hover_cursor(CursorIcon::Text);
            let clip_rect = ui.clip_rect();
            let cur_scroll_x = viewport.min.x.max(0.0);
            let cur_scroll_y = viewport.min.y.max(0.0);

            let first_vis = (cur_scroll_y / row_height).floor().max(0.0) as usize;
            let visible_vis_count = ((viewport.height() / row_height).ceil() as usize) + 2;
            let mut end_vis = (first_vis + visible_vis_count).min(total_vis_rows);
            let mut logical_range = self
                .wrap_layout
                .visible_logical_lines(first_vis..end_vis, line_count);
            let mut decorations: Vec<RowDecoration> =
                logical_range.clone().map(&mut decorate).collect();
            self.refresh_visible_galleys(
                ui,
                font_id,
                font_generation,
                view_opts,
                palette,
                first_vis..end_vis,
                logical_range.clone(),
                &decorations,
            );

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
                    wrap_width,
                );
            }
            // Skip keyboard events while a popup is open or on the frame focus arrives via Tab
            // or UI activation so popup keys and activation keys are not inserted into the buffer.
            let popup_open = ui.ctx().memory(|m| m.any_popup_open());
            if out.focused
                && ui.is_enabled()
                && keyboard_enabled
                && !popup_open
                && (!gained_focus_now || pointer_activated)
            {
                ui.memory_mut(|m| {
                    m.set_focus_lock_filter(
                        id,
                        EventFilter {
                            tab: self.is_editable(),
                            horizontal_arrows: true,
                            vertical_arrows: true,
                            escape: false,
                        },
                    );
                });
                let view_h = viewport.height().max(row_height);
                self.handle_keyboard(ui, row_height, view_h, cur_scroll_y, view_opts, &mut out);
            }

            if out.edited {
                self.search_match = None;
                self.wrap_layout.sync(&self.buf, wrap_width, tab_width);
                let new_line_count = self.buf.editor_line_count();
                let new_total_vis = self.total_visual_rows();
                end_vis = (first_vis + visible_vis_count).min(new_total_vis);
                let prev_start = logical_range.start;
                logical_range = self
                    .wrap_layout
                    .visible_logical_lines(first_vis..end_vis, new_line_count);
                // Drop pre-edit inline diff byte offsets immediately so multi-byte UTF-8 lines cannot slice mid-character before re-diffing finishes.
                if logical_range.start == prev_start {
                    for deco in &mut decorations {
                        deco.inline_spans.clear();
                    }
                    decorations.resize_with(logical_range.len(), RowDecoration::default);
                } else {
                    decorations = vec![RowDecoration::default(); logical_range.len()];
                }
                self.refresh_visible_galleys(
                    ui,
                    font_id,
                    font_generation,
                    view_opts,
                    palette,
                    first_vis..end_vis,
                    logical_range.clone(),
                    &decorations,
                );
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
                first_vis..end_vis,
                logical_range.start,
                &decorations,
                view_opts,
                palette,
                out.focused,
            );
            (clip_rect, cur_scroll_y, logical_range)
        });

        let (inner_clip, used_scroll_y, visible_lines) = scroll_out.inner;
        let inner_size = scroll_out.inner_rect.size();
        self.last_inner_size = inner_size;
        if !self.scroll_dirty_x {
            self.scroll_x = scroll_out.state.offset.x.max(0.0);
        }
        if !self.scroll_dirty_y {
            self.scroll_y = scroll_out.state.offset.y.max(0.0);
        }
        let final_total_height =
            (self.total_visual_rows() as f32 * row_height).max(scroll_outer.height());
        out.viewport_rect = inner_clip;
        out.used_scroll_y = used_scroll_y;
        out.max_scroll_y = (final_total_height - inner_size.y).max(0.0);
        out.max_scroll_x = (content_w - inner_size.x).max(0.0);

        if view_opts.show_line_numbers {
            let gutter_clip =
                Rect::from_min_max(gutter_rect.min, Pos2::new(gutter_rect.max.x, inner_clip.max.y));
            self.paint_gutter(ui, gutter_clip, used_scroll_y, row_height, font_id, palette, out.focused);
        }

        let bottom_marker_line = self.buf.diff_line_count();
        if bottom_marker_line >= self.buf.editor_line_count() {
            if let Some(color) = decorate(bottom_marker_line).top_marker {
                let bottom_vis = self.line_to_visual_start(bottom_marker_line) as f32;
                let y = inner_clip.top() + bottom_vis * row_height - used_scroll_y;
                if y >= inner_clip.top() && y <= inner_clip.max.y {
                    ui.painter_at(inner_clip).line_segment(
                        [Pos2::new(inner_clip.left(), y), Pos2::new(inner_clip.right(), y)],
                        Stroke::new(2.0_f32, color),
                    );
                }
            }
        }

        if self.galley_cache.len() > MAX_GALLEY_CACHE {
            let keep_start = visible_lines.start.saturating_sub(40);
            let keep_end = visible_lines.end + 160;
            self.galley_cache.retain(|&row, _| row >= keep_start && row <= keep_end);
        }
        if wrap_width.is_some() {
            let first_vis = (self.scroll_y / row_height).floor().max(0.0) as usize;
            let vis_count = ((inner_size.y / row_height).ceil() as usize) + 2;
            let vis_end = first_vis + vis_count;
            let line_count = self.buf.editor_line_count();
            for (&row, entry) in &mut self.galley_cache {
                if entry.segments.len() > MAX_LINE_SEGMENTS_CACHE {
                    let row_start = self.wrap_layout.line_to_visual_start(row, line_count);
                    let keep_s0 = first_vis.saturating_sub(row_start).saturating_sub(40);
                    let keep_s1 = vis_end.saturating_sub(row_start) + 80;
                    entry.segments.retain(|&seg, _| seg >= keep_s0 && seg <= keep_s1);
                }
            }
        }

        out
    }

    #[allow(clippy::too_many_arguments)]
    fn refresh_visible_galleys(
        &mut self,
        ui: &Ui,
        font_id: &FontId,
        font_generation: u64,
        view_opts: EditorViewOptions,
        palette: &Palette,
        visible_vis: Range<usize>,
        visible_lines: Range<usize>,
        decorations: &[RowDecoration],
    ) {
        if let Some(dirty_line) = self.buf.take_dirty_syntax_from() {
            self.syntax.invalidate_from(dirty_line);
        }
        let wrap_width = view_opts.active_wrap_width();
        let tab_width = view_opts.effective_tab_width();
        let base_epoch = CacheEpoch {
            revision: self.buf.revision(),
            syntax_epoch: self.syntax.epoch(),
            theme_id: palette.id,
            font_generation,
            font_bits: font_id.size.to_bits(),
            ppp_bits: ui.ctx().pixels_per_point().to_bits(),
            wrap_width,
            tab_width,
            syntax_highlight: view_opts.syntax_highlight,
            show_whitespace: view_opts.show_whitespace,
        };
        let line_count = self.buf.editor_line_count();
        let syntax_caught_up =
            !view_opts.syntax_highlight || self.syntax.is_caught_up_to(visible_lines.start);
        let all_cached = base_epoch == self.cache_epoch
            && syntax_caught_up
            && decorations.iter().enumerate().all(|(offset, deco)| {
                let row = visible_lines.start + offset;
                let hash = hash_row_decoration(&deco.inline_spans, self.search_span_for_row(row).as_ref());
                let segs = self
                    .wrap_layout
                    .visible_segments_for_line(row, &visible_vis, line_count);
                self.galley_cache.get(&row).is_some_and(|entry| {
                    entry.deco_hash == hash && segs.clone().all(|s| entry.segments.contains_key(&s))
                })
            });
        if all_cached {
            return;
        }
        let (syntax_rows, needs_more) = if view_opts.syntax_highlight {
            self.syntax
                .highlight_visible(&self.buf, visible_lines.clone(), palette.editor_text)
        } else {
            (Vec::new(), false)
        };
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
        self.populate_visible_galleys(
            ui,
            font_id,
            view_opts,
            palette,
            visible_vis,
            visible_lines.start,
            &syntax_rows,
            decorations,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn populate_visible_galleys(
        &mut self,
        ui: &Ui,
        font_id: &FontId,
        view_opts: EditorViewOptions,
        palette: &Palette,
        visible_vis: Range<usize>,
        first_row: usize,
        syntax_rows: &[SyntaxRow],
        decorations: &[RowDecoration],
    ) {
        let wrap_width = view_opts.active_wrap_width();
        let tab_width = view_opts.effective_tab_width();
        let line_count = self.buf.editor_line_count();
        for (offset, deco) in decorations.iter().enumerate() {
            let row = first_row + offset;
            let search_span = self.search_span_for_row(row);
            let deco_hash = hash_row_decoration(&deco.inline_spans, search_span.as_ref());
            let seg_range = self
                .wrap_layout
                .visible_segments_for_line(row, &visible_vis, line_count);
            let existing_valid = self
                .galley_cache
                .get(&row)
                .is_some_and(|entry| entry.deco_hash == deco_hash);
            let build_range = if existing_valid {
                let cached = &self.galley_cache[&row].segments;
                let mut min_missing = usize::MAX;
                let mut max_missing = 0usize;
                for s in seg_range {
                    if !cached.contains_key(&s) {
                        min_missing = min_missing.min(s);
                        max_missing = max_missing.max(s + 1);
                    }
                }
                if min_missing >= max_missing {
                    continue;
                }
                min_missing..max_missing
            } else {
                seg_range
            };
            let raw = self.buf.line_text(row);
            let syntax_spans = syntax_rows.get(offset).map(Vec::as_slice).unwrap_or(&[]);
            let (jobs, tab_map, vis_len) = build_line_layout_jobs(
                &raw,
                syntax_spans,
                &deco.inline_spans,
                search_span.as_ref(),
                font_id,
                palette,
                wrap_width,
                tab_width,
                view_opts.show_whitespace,
                build_range,
            );
            let mut segments = if existing_valid {
                self.galley_cache
                    .remove(&row)
                    .map(|e| e.segments)
                    .unwrap_or_default()
            } else {
                HashMap::with_capacity(jobs.len())
            };
            for (seg_idx, job) in jobs {
                if segments.contains_key(&seg_idx) {
                    continue;
                }
                let galley = ui.fonts(|f| f.layout_job(job));
                let right_pad = if wrap_width.is_some() {
                    WRAP_RIGHT_PAD
                } else {
                    TEXT_RIGHT_PAD
                };
                let needed_w = galley.size().x + TEXT_LEFT_PAD + right_pad;
                if needed_w > self.max_line_px {
                    self.max_line_px = needed_w;
                    ui.ctx().request_repaint();
                }
                segments.insert(seg_idx, galley);
            }
            self.galley_cache.insert(
                row,
                CachedLine {
                    deco_hash,
                    tab_map,
                    vis_len,
                    segments,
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
        visible_vis: Range<usize>,
        first_logical_row: usize,
        decorations: &[RowDecoration],
        view_opts: EditorViewOptions,
        palette: &Palette,
        focused: bool,
    ) {
        let wrap_width = view_opts.active_wrap_width();
        let selection = self.selection();
        let line_count = self.buf.editor_line_count();
        for vis_row in visible_vis {
            let (row, seg_idx) = self.wrap_layout.visual_row_to_line(vis_row, line_count);
            if row >= line_count {
                break;
            }
            let Some(deco) = decorations.get(row.saturating_sub(first_logical_row)) else {
                continue;
            };
            let y = clip_rect.top() + (vis_row as f64 * row_height as f64 - scroll_y as f64) as f32;
            let row_rect = Rect::from_min_size(Pos2::new(clip_rect.left(), y), vec2(clip_rect.width(), row_height));

            if let Some(bg) = deco.bg {
                painter.rect_filled(row_rect, 0.0, bg);
            }
            if view_opts.highlight_current_line && focused && self.cursor.line == row {
                painter.rect_filled(row_rect, 0.0, palette.active_line_tint);
            }
            if seg_idx == 0 {
                if let Some(marker) = deco.top_marker {
                    painter.line_segment(
                        [Pos2::new(row_rect.left(), y), Pos2::new(row_rect.right(), y)],
                        Stroke::new(2.0_f32, marker),
                    );
                }
            }

            let text_pos = Pos2::new(clip_rect.left() + TEXT_LEFT_PAD - scroll_x, y + ROW_PAD_Y * 0.5);
            if let Some(entry) = self.galley_cache.get(&row) {
                let Some(galley) = entry.segments.get(&seg_idx) else {
                    continue;
                };
                let seg_start_vis = wrap_width.map_or(0, |w| seg_idx * w);
                let seg_end_vis = wrap_width.map_or(entry.vis_len, |w| ((seg_idx + 1) * w).min(entry.vis_len));
                let is_last_seg = wrap_width.is_none_or(|w| seg_idx + 1 >= entry.vis_len.max(1).div_ceil(w));

                if let Some((sel_start, sel_end)) = selection {
                    if row >= sel_start.line && row <= sel_end.line {
                        let start_col = if row == sel_start.line { sel_start.col } else { 0 };
                        let end_col = if row == sel_end.line {
                            sel_end.col
                        } else {
                            self.buf.line_len_chars(row)
                        };
                        let start_vis = entry.raw_to_vis(start_col);
                        let end_vis = entry.raw_to_vis(end_col);
                        let seg_sel_start = start_vis.max(seg_start_vis).min(seg_end_vis);
                        let seg_sel_end = end_vis.max(seg_start_vis).min(seg_end_vis);
                        let has_seg_selection = seg_sel_end > seg_sel_start
                            || (row < sel_end.line && is_last_seg && start_vis <= seg_end_vis);
                        if has_seg_selection {
                            let x0 = text_pos.x + seg_col_to_x(galley, seg_sel_start - seg_start_vis);
                            let mut x1 = text_pos.x + seg_col_to_x(galley, seg_sel_end - seg_start_vis);
                            if row < sel_end.line && is_last_seg {
                                x1 = (x1 + 8.0).max(x0 + 8.0);
                            }
                            if x1 > x0 {
                                let sel_rect =
                                    Rect::from_min_max(Pos2::new(x0, y), Pos2::new(x1, y + row_height));
                                painter.rect_filled(sel_rect, 0.0, palette.selection_bg);
                            }
                        }
                    }
                }
                painter.galley(text_pos, Arc::clone(galley), palette.editor_text);

                if focused && self.cursor.line == row {
                    let cursor_vis = entry.raw_to_vis(self.cursor.col);
                    let (cur_seg, col_in_seg) = vis_col_to_segment(cursor_vis, entry.vis_len, wrap_width);
                    if cur_seg == seg_idx {
                        let cx = text_pos.x + seg_col_to_x(galley, col_in_seg);
                        painter.rect_filled(
                            Rect::from_min_size(Pos2::new(cx, y + 1.0), vec2(1.5, row_height - 2.0)),
                            0.0,
                            palette.cursor,
                        );
                    }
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
        let total_vis = self.total_visual_rows();
        let first_vis = (scroll_y / row_height).floor().max(0.0) as usize;
        let visible_rows = ((gutter_rect.height() / row_height).ceil() as usize) + 2;
        let end_vis = (first_vis + visible_rows).min(total_vis);
        for vis_row in first_vis..end_vis {
            let (row, seg_idx) = self.wrap_layout.visual_row_to_line(vis_row, line_count);
            if seg_idx != 0 {
                continue;
            }
            let y = gutter_rect.top() + (vis_row as f64 * row_height as f64 - scroll_y as f64) as f32;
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
            Stroke::new(1.0_f32, palette.gutter_border),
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
        wrap_width: Option<usize>,
    ) {
        let Some(pointer_pos) = response.interact_pointer_pos() else {
            return;
        };
        let pos = self.screen_to_pos(
            ui,
            pointer_pos,
            clip_rect,
            scroll_x,
            scroll_y,
            row_height,
            font_id,
            wrap_width,
        );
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
                    .map(|p| {
                        self.screen_to_pos(
                            ui, p, clip_rect, scroll_x, scroll_y, row_height, font_id, wrap_width,
                        )
                    })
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
        wrap_width: Option<usize>,
    ) -> Pos {
        let line_count = self.buf.editor_line_count();
        let total_vis = self.total_visual_rows();
        let vis_row = ((screen_pos.y - clip_rect.top() + scroll_y) / row_height)
            .floor()
            .max(0.0) as usize;
        let vis_row = vis_row.min(total_vis.saturating_sub(1));
        let (line, seg_idx) = self.wrap_layout.visual_row_to_line(vis_row, line_count);
        let local_x = (screen_pos.x - clip_rect.left() - TEXT_LEFT_PAD + scroll_x).max(0.0);
        let seg_start_vis = wrap_width.map_or(0, |w| seg_idx * w);
        let col = if let Some(entry) = self.galley_cache.get(&line) {
            if let Some(galley) = entry.segments.get(&seg_idx) {
                let col_in_seg = galley
                    .cursor_from_pos(vec2(local_x, row_height * 0.5))
                    .ccursor
                    .index;
                let vis = seg_start_vis + col_in_seg;
                entry.tab_map.as_ref().map_or(vis, |m| m.vis_to_raw(vis))
            } else {
                let char_w = ui.fonts(|f| f.glyph_width(font_id, 'M')).max(4.0);
                let est = (local_x / char_w).round() as usize;
                let vis = seg_start_vis + wrap_width.map_or(est, |w| est.min(w));
                entry.tab_map.as_ref().map_or(vis, |m| m.vis_to_raw(vis))
            }
        } else {
            let char_w = ui.fonts(|f| f.glyph_width(font_id, 'M')).max(4.0);
            let est = (local_x / char_w).round() as usize;
            let vis = seg_start_vis + wrap_width.map_or(est, |w| est.min(w));
            line_vis_to_raw_col(&self.buf, line, vis, self.wrap_layout.tab_width)
        };
        self.buf.clamp_pos(Pos { line, col })
    }

    fn handle_keyboard(
        &mut self,
        ui: &Ui,
        row_height: f32,
        viewport_height: f32,
        cur_scroll_y: f32,
        view_opts: EditorViewOptions,
        out: &mut PaneRenderOutput,
    ) {
        let events = ui.input(|i| i.events.clone());
        let mut page_base_scroll = cur_scroll_y;
        for event in events {
            match event {
                Event::Text(text) if self.is_editable() => {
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
                Event::Paste(text) if self.is_editable() => {
                    let normalized = self.buf.normalize_text_eols(&text);
                    self.insert_text(&normalized, EditGroup::Discrete);
                    out.edited = true;
                }
                Event::Copy => {
                    if let Some((a, b)) = self.selection() {
                        ui.ctx().copy_text(self.buf.slice_range(a, b));
                    }
                }
                Event::Cut if self.is_editable() => {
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
                    view_opts,
                    out,
                ),
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_key_press(
        &mut self,
        key: Key,
        mods: Modifiers,
        row_height: f32,
        viewport_height: f32,
        page_base_scroll: &mut f32,
        view_opts: EditorViewOptions,
        out: &mut PaneRenderOutput,
    ) {
        let cmd = mods.command;
        if mods.alt {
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
            Key::Enter if self.is_editable() => {
                let eol = self.buf.line_ending().as_str();
                self.insert_text(eol, EditGroup::Discrete);
                out.edited = true;
            }
            Key::Tab if self.is_editable() => {
                if view_opts.insert_spaces_for_tabs {
                    let tab_width = view_opts.effective_tab_width();
                    let anchor_pos = self.selection().map_or(self.cursor, |(start, _)| start);
                    let (vis_col, _) =
                        line_raw_to_vis_col(&self.buf, anchor_pos.line, anchor_pos.col, tab_width);
                    let spaces = tab_advance(vis_col, tab_width);
                    self.insert_text(&" ".repeat(spaces), EditGroup::Discrete);
                } else {
                    self.insert_text("\t", EditGroup::Discrete);
                }
                out.edited = true;
            }
            Key::Backspace if self.is_editable() => {
                out.edited |= self.backspace(cmd);
            }
            Key::Delete if self.is_editable() => {
                out.edited |= self.delete_forward(cmd);
            }
            _ => {}
        }
    }

    fn handle_command_key(&mut self, key: Key, _mods: Modifiers, _out: &mut PaneRenderOutput) -> bool {
        match key {
            Key::A => {
                self.anchor = Some(Pos::default());
                self.cursor = self.buf.end_pos();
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
        self.wrap_layout.sync_current(&self.buf);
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
            self.wrap_layout.sync_current(&self.buf);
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
        self.wrap_layout.sync_current(&self.buf);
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
        self.wrap_layout.sync_current(&self.buf);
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

    fn cursor_visual_location(&self, wrap_width: Option<usize>) -> (usize, usize, usize) {
        let (vis_col, vis_len) = line_raw_to_vis_col(
            &self.buf,
            self.cursor.line,
            self.cursor.col,
            self.wrap_layout.tab_width,
        );
        let (seg_idx, col_in_seg) = vis_col_to_segment(vis_col, vis_len, wrap_width);
        let vis_row = self.line_to_visual_start(self.cursor.line) + seg_idx;
        (vis_row, seg_idx, col_in_seg)
    }

    fn pos_for_visual_row(&self, target_vis_row: usize, want_col_in_seg: usize) -> Pos {
        let line_count = self.buf.editor_line_count();
        let (line, seg_idx) = self.wrap_layout.visual_row_to_line(target_vis_row, line_count);
        let tab_width = self.wrap_layout.tab_width;
        match self.wrap_layout.wrap_width {
            None => Pos {
                line,
                col: want_col_in_seg.min(self.buf.line_len_chars(line)),
            },
            Some(width) => {
                let vis_len = line_visual_len(&self.buf, line, tab_width);
                let num_segs = vis_len.max(1).div_ceil(width);
                let seg_start = seg_idx * width;
                let max_vis = if seg_idx + 1 < num_segs {
                    seg_start + width - 1
                } else {
                    vis_len
                };
                let target_vis = (seg_start + want_col_in_seg).min(max_vis);
                let mut col = line_vis_to_raw_col(&self.buf, line, target_vis, tab_width);
                // If a tab straddles a wrap boundary, advance past it so vertical
                // navigation into a continuation segment stays on that segment.
                if seg_idx > 0 {
                    let (actual_vis, _) = line_raw_to_vis_col(&self.buf, line, col, tab_width);
                    if actual_vis < seg_start {
                        col = (col + 1).min(self.buf.line_len_chars(line));
                    }
                }
                Pos { line, col }
            }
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
        let page_rows = (viewport_height / row_height).floor().max(1.0) as usize;
        let total_vis = self.total_visual_rows();
        let max_vis = total_vis.saturating_sub(1);
        let max_y = (total_vis as f32 * row_height - viewport_height).max(0.0);
        let delta_px = direction as f32 * page_rows as f32 * row_height;
        let prev_scroll = *base_scroll_y;
        let new_scroll = (prev_scroll + delta_px).clamp(0.0, max_y);
        *base_scroll_y = new_scroll;

        let wrap_width = self.wrap_layout.wrap_width;
        let (cur_vis_row, _, cur_col_in_seg) = self.cursor_visual_location(wrap_width);
        let cur_first = (prev_scroll / row_height).floor().max(0.0) as usize;
        let want_col = self
            .desired_col
            .unwrap_or(if wrap_width.is_some() { cur_col_in_seg } else { self.cursor.col });
        let cursor_in_view = cur_vis_row >= cur_first && cur_vis_row <= cur_first + page_rows;
        let target_vis_row = if cursor_in_view {
            (cur_vis_row as isize + direction * page_rows as isize).clamp(0, max_vis as isize) as usize
        } else {
            ((new_scroll / row_height).floor().max(0.0) as usize).min(max_vis)
        };
        let target = self.pos_for_visual_row(target_vis_row, want_col);
        self.move_cursor(target, extend_selection, false);
        self.desired_col = Some(want_col);
        self.set_scroll_y(new_scroll);
        self.pending_scroll_to_cursor = false;
    }

    fn move_vertical(&mut self, delta: isize, extend_selection: bool) {
        let wrap_width = self.wrap_layout.wrap_width;
        let (cur_vis_row, _, cur_col_in_seg) = self.cursor_visual_location(wrap_width);
        let want_col = self
            .desired_col
            .unwrap_or(if wrap_width.is_some() { cur_col_in_seg } else { self.cursor.col });
        let max_vis = self.total_visual_rows().saturating_sub(1) as isize;
        let next_vis_row = (cur_vis_row as isize + delta).clamp(0, max_vis) as usize;
        let target = self.pos_for_visual_row(next_vis_row, want_col);
        self.move_cursor(target, extend_selection, false);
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
        wrap_width: Option<usize>,
    ) {
        let (vis_row, seg_idx, col_in_seg) = self.cursor_visual_location(wrap_width);
        let top = vis_row as f32 * row_height;
        let bottom = top + row_height;
        if top < self.scroll_y {
            self.set_scroll_y(top);
        } else if bottom > self.scroll_y + viewport_height {
            self.set_scroll_y(bottom - viewport_height);
        }
        let cursor_x = self
            .galley_cache
            .get(&self.cursor.line)
            .and_then(|entry| entry.segments.get(&seg_idx))
            .map_or(col_in_seg as f32 * char_w, |galley| seg_col_to_x(galley, col_in_seg));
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

impl CachedLine {
    fn raw_to_vis(&self, raw_col: usize) -> usize {
        self.tab_map
            .as_ref()
            .map_or(raw_col, |map| map.raw_to_vis(raw_col))
    }
}

fn seg_col_to_x(galley: &Galley, col_in_seg: usize) -> f32 {
    let cursor = galley.from_ccursor(CCursor::new(col_in_seg));
    galley.pos_from_cursor(&cursor).min.x
}

fn expand_tabs(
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

#[allow(clippy::too_many_arguments)]
fn build_line_layout_jobs(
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
        (vis, Some(map), Some(bmap), ws)
    } else {
        (raw.to_owned(), None, None, Vec::new())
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

fn slice_char_segments(text: &str, width: usize, seg_range: Range<usize>) -> Vec<(usize, Range<usize>)> {
    let mut out = Vec::with_capacity(seg_range.len());
    let first_char = seg_range.start * width;
    let last_char = seg_range.end * width;
    let mut cur_seg = seg_range.start;
    let mut cur_start_byte: Option<usize> = (first_char == 0).then_some(0);
    for (char_idx, (byte_idx, _)) in text.char_indices().enumerate() {
        if char_idx == first_char && cur_start_byte.is_none() {
            cur_start_byte = Some(byte_idx);
        } else if char_idx > first_char && (char_idx - first_char) % width == 0 {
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

    fn run_pane_frame_with_opts(
        ctx: &egui::Context,
        pane: &mut EditorPane,
        id: Id,
        raw_input: RawInput,
        request_focus: bool,
        view_opts: EditorViewOptions,
    ) -> PaneRenderOutput {
        let mut out = None;
        let _ = ctx.run(raw_input, |ctx| {
            let palette = Palette::dark();
            let font_id = FontId::monospace(13.0);
            CentralPanel::default().show(ctx, |ui| {
                let rect = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0));
                out = Some(pane.show(
                    ui,
                    id,
                    &font_id,
                    0,
                    view_opts,
                    &palette,
                    rect,
                    request_focus,
                    true,
                    |_| RowDecoration::default(),
                ));
            });
        });
        out.unwrap()
    }

    fn run_pane_frame(
        ctx: &egui::Context,
        pane: &mut EditorPane,
        id: Id,
        raw_input: RawInput,
        request_focus: bool,
    ) -> PaneRenderOutput {
        run_pane_frame_with_opts(
            ctx,
            pane,
            id,
            raw_input,
            request_focus,
            EditorViewOptions::default(),
        )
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
        let mappings = CompiledFiletypeMappings::default();
        let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
        pane.set_buffer(TextBuffer::new(), None, &mappings);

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
        let mappings = CompiledFiletypeMappings::default();
        let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
        let content: String = (0..200).map(|i| format!("line {i}\n")).collect();
        pane.set_buffer(TextBuffer::from_str_content(&content), None, &mappings);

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
        let mappings = CompiledFiletypeMappings::default();
        let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
        pane.set_buffer(
            TextBuffer::from_str_content("first line\nsecond line\nthird line\n"),
            None,
            &mappings,
        );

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
        let mut pane2 = EditorPane::new("test2".into(), None, None, false, &mappings, ThemeId::Dark);
        pane2.set_buffer(TextBuffer::from_str_content("keep"), None, &mappings);
        let activate = RawInput {
            events: vec![key_event(Key::Enter), Event::Text(" ".into())],
            ..Default::default()
        };
        let out2 = run_pane_frame(&ctx2, &mut pane2, id2, activate, true);
        assert!(out2.focused);
        assert!(!out2.edited);
        assert_eq!(pane2.buf.rope().to_string(), "keep");
    }

    #[test]
    fn hard_wrap_computes_visual_rows_navigation_and_fractional_line_inverse() {
        let ctx = egui::Context::default();
        let id = Id::new("test_editor_wrap");
        let mappings = CompiledFiletypeMappings::default();
        let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
        // Line 0: 25 chars -> 3 visual rows at width 10; Line 1: 10 chars -> 1 visual row; Line 2: 5 chars -> 1 visual row.
        pane.set_buffer(
            TextBuffer::from_str_content("0123456789abcdefghij12345\nexact10chr\nshort"),
            None,
            &mappings,
        );
        let opts = EditorViewOptions {
            wrap_lines: true,
            wrap_width: 10,
            show_line_numbers: false,
            tab_width: 4,
            ..EditorViewOptions::default()
        };
        let out = run_pane_frame_with_opts(&ctx, &mut pane, id, RawInput::default(), true, opts);
        // Without line numbers, text viewport starts at the pane's left edge.
        assert_eq!(out.viewport_rect.left(), 0.0);
        assert_eq!(pane.total_visual_rows(), 5);
        assert_eq!(pane.line_to_visual_start(0), 0);
        assert_eq!(pane.line_to_visual_start(1), 3);
        assert_eq!(pane.line_to_visual_start(2), 4);
        assert_eq!(pane.line_to_visual_start(3), 5);

        // Fractional line <-> visual row round-trip across wrapped segments.
        for v in [0.0f32, 0.5, 1.5, 2.5, 3.5, 4.5] {
            let line_f = pane.visual_row_to_fractional_line(v);
            let round = pane.fractional_line_to_visual_row(line_f);
            assert!((round - v).abs() < 1e-4, "v={v} -> line_f={line_f} -> round={round}");
        }

        // ArrowDown steps through wrapped segments of line 0 before entering line 1.
        pane.cursor = Pos { line: 0, col: 3 };
        let down = RawInput {
            events: vec![key_event(Key::ArrowDown)],
            ..Default::default()
        };
        run_pane_frame_with_opts(&ctx, &mut pane, id, down, false, opts);
        assert_eq!(pane.cursor, Pos { line: 0, col: 13 });

        let down2 = RawInput {
            events: vec![key_event(Key::ArrowDown)],
            ..Default::default()
        };
        run_pane_frame_with_opts(&ctx, &mut pane, id, down2, false, opts);
        assert_eq!(pane.cursor, Pos { line: 0, col: 23 });

        let down3 = RawInput {
            events: vec![key_event(Key::ArrowDown)],
            ..Default::default()
        };
        run_pane_frame_with_opts(&ctx, &mut pane, id, down3, false, opts);
        assert_eq!(pane.cursor, Pos { line: 1, col: 3 });

        // ArrowUp from EOL of exact-10-char line moves to the last segment of line 0.
        pane.cursor = Pos { line: 1, col: 10 };
        pane.desired_col = None;
        let up = RawInput {
            events: vec![key_event(Key::ArrowUp)],
            ..Default::default()
        };
        run_pane_frame_with_opts(&ctx, &mut pane, id, up, false, opts);
        assert_eq!(pane.cursor, Pos { line: 0, col: 25 });
    }

    #[test]
    fn hard_wrap_handles_multibyte_utf8_tabs_and_same_frame_edit_then_nav() {
        // Multi-byte UTF-8 segment slicing preserves char boundaries.
        let utf8 = "αβγδεζηθικλμ";
        let segs = slice_char_segments(utf8, 5, 0..3);
        let pieces: Vec<&str> = segs.into_iter().map(|(_, r)| &utf8[r]).collect();
        assert_eq!(pieces, vec!["αβγδε", "ζηθικ", "λμ"]);

        // Wrap-straddling tab: 8 ASCII chars + '\t' (vis cols 8..12) + "xy" (vis cols 12..14) at width 10.
        let ctx = egui::Context::default();
        let id = Id::new("test_editor_wrap_tab");
        let mappings = CompiledFiletypeMappings::default();
        let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
        pane.set_buffer(TextBuffer::from_str_content("12345678\txy\nnext"), None, &mappings);
        let opts = EditorViewOptions {
            wrap_lines: true,
            wrap_width: 10,
            show_line_numbers: true,
            tab_width: 4,
            ..EditorViewOptions::default()
        };
        run_pane_frame_with_opts(&ctx, &mut pane, id, RawInput::default(), true, opts);
        assert_eq!(pane.total_visual_rows(), 3);

        // ArrowDown from start of seg 0 lands on seg 1 past the straddling tab (raw col 9 = 'x').
        pane.cursor = Pos { line: 0, col: 0 };
        let down = RawInput {
            events: vec![key_event(Key::ArrowDown)],
            ..Default::default()
        };
        run_pane_frame_with_opts(&ctx, &mut pane, id, down, false, opts);
        assert_eq!(pane.cursor, Pos { line: 0, col: 9 });

        // ArrowUp from line 1 col 0 lands on seg 1 (not skipping back to seg 0).
        pane.cursor = Pos { line: 1, col: 0 };
        pane.desired_col = None;
        let up = RawInput {
            events: vec![key_event(Key::ArrowUp)],
            ..Default::default()
        };
        run_pane_frame_with_opts(&ctx, &mut pane, id, up, false, opts);
        assert_eq!(pane.cursor, Pos { line: 0, col: 9 });

        // Same-frame edit creating a new wrapped segment followed immediately by ArrowDown.
        let mut pane2 = EditorPane::new("test2".into(), None, None, false, &mappings, ThemeId::Dark);
        pane2.set_buffer(TextBuffer::from_str_content("short"), None, &mappings);
        let id2 = Id::new("test_editor_same_frame_wrap");
        run_pane_frame_with_opts(&ctx, &mut pane2, id2, RawInput::default(), true, opts);
        let edit_then_down = RawInput {
            events: vec![
                Event::Text("0123456789".into()),
                key_event(Key::Home),
                key_event(Key::ArrowDown),
            ],
            ..Default::default()
        };
        run_pane_frame_with_opts(&ctx, &mut pane2, id2, edit_then_down, false, opts);
        assert_eq!(pane2.total_visual_rows(), 2);
        assert_eq!(pane2.cursor, Pos { line: 0, col: 10 });
    }

    #[test]
    fn tab_width_insert_spaces_and_show_whitespace_work_together() {
        let ctx = egui::Context::default();
        let id = Id::new("test_editor_spaces");
        let mappings = CompiledFiletypeMappings::default();
        let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
        pane.set_buffer(TextBuffer::from_str_content("ab"), None, &mappings);
        pane.cursor = Pos { line: 0, col: 2 };
        let opts = EditorViewOptions {
            tab_width: 8,
            insert_spaces_for_tabs: true,
            show_whitespace: true,
            ..EditorViewOptions::default()
        };
        run_pane_frame_with_opts(&ctx, &mut pane, id, RawInput::default(), true, opts);
        // One follow-up frame activates egui's focus_lock_filter (tab: true) before sending Tab.
        run_pane_frame_with_opts(&ctx, &mut pane, id, RawInput::default(), false, opts);
        let tab_input = RawInput {
            events: vec![key_event(Key::Tab)],
            ..Default::default()
        };
        let out = run_pane_frame_with_opts(&ctx, &mut pane, id, tab_input, false, opts);
        assert!(out.edited);
        // From column 2 to tab stop 8 inserts 6 spaces.
        assert_eq!(pane.buf.rope().to_string(), "ab      ");
        assert_eq!(pane.cursor, Pos { line: 0, col: 8 });

        // Show-whitespace visual expansion renders spaces as '·' and tabs as '→' without changing raw text.
        let (vis, map, _, ws_spans) = expand_tabs("a\tb c", 4, true);
        assert_eq!(vis, "a→  b·c");
        assert_eq!(map.raw_to_vis(2), 4);
        assert_eq!(ws_spans.len(), 2);
    }

    #[test]
    fn incremental_wrap_layout_matches_full_rebuild_across_blocks_and_edits() {
        let mut initial = String::new();
        for i in 0..200 {
            let repeat = (i % 7) * 5 + 3;
            initial.push_str(&"x".repeat(repeat));
            if i % 9 == 0 {
                initial.push('\t');
                initial.push_str("tail");
            }
            initial.push('\n');
        }
        let mut buf = TextBuffer::from_str_content(&initial);
        let mut layout = WrapLayout::default();
        let wrap_w = Some(10);
        let tab_w = 4;
        layout.sync(&buf, wrap_w, tab_w);

        let verify = |buf: &TextBuffer, layout: &WrapLayout| {
            let mut reference = WrapLayout::default();
            reference.sync(buf, wrap_w, tab_w);
            let lc = buf.editor_line_count();
            assert_eq!(layout.total_visual_rows(lc), reference.total_visual_rows(lc));
            for line in 0..=lc {
                assert_eq!(
                    layout.line_to_visual_start(line, lc),
                    reference.line_to_visual_start(line, lc),
                    "line_to_visual_start mismatch at line {line}"
                );
            }
            for vis in 0..reference.total_visual_rows(lc) {
                assert_eq!(
                    layout.visual_row_to_line(vis, lc),
                    reference.visual_row_to_line(vis, lc),
                    "visual_row_to_line mismatch at vis {vis}"
                );
            }
        };

        verify(&buf, &layout);

        // Single-line edit crossing wrap width inside block 0 and block 2.
        let c0 = buf.pos_to_char(Pos { line: 3, col: 0 });
        buf.replace_chars(c0..c0, "0123456789abcdefghij", Pos::default(), None, EditGroup::Discrete);
        layout.sync(&buf, wrap_w, tab_w);
        verify(&buf, &layout);

        let c1 = buf.pos_to_char(Pos { line: 130, col: 2 });
        buf.replace_chars(c1..c1 + 3, "Z", Pos::default(), None, EditGroup::Discrete);
        layout.sync(&buf, wrap_w, tab_w);
        verify(&buf, &layout);

        // Multi-line insertion (Enter / paste) shifting block boundaries.
        let c2 = buf.pos_to_char(Pos { line: 63, col: 1 });
        buf.replace_chars(
            c2..c2,
            "\nshort\nthis is a much longer wrapped line\n",
            Pos::default(),
            None,
            EditGroup::Discrete,
        );
        layout.sync(&buf, wrap_w, tab_w);
        verify(&buf, &layout);

        // Multi-line deletion merging across block boundary.
        let d0 = buf.pos_to_char(Pos { line: 62, col: 2 });
        let d1 = buf.pos_to_char(Pos { line: 67, col: 1 });
        buf.replace_chars(d0..d1, "", Pos::default(), None, EditGroup::Discrete);
        layout.sync(&buf, wrap_w, tab_w);
        verify(&buf, &layout);

        // Undo and redo stay exact incrementally.
        while buf.undo().is_some() {
            layout.sync(&buf, wrap_w, tab_w);
            verify(&buf, &layout);
        }
        while buf.redo().is_some() {
            layout.sync(&buf, wrap_w, tab_w);
            verify(&buf, &layout);
        }
    }

    #[test]
    fn loading_pane_blocks_all_editing_and_cr_paste_preserves_cr() {
        let ctx = egui::Context::default();
        let id = Id::new("test_editor_loading_and_cr");
        let mappings = CompiledFiletypeMappings::default();
        let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
        pane.set_buffer(TextBuffer::from_str_content("a\rb"), None, &mappings);
        pane.loading = true;
        run_pane_frame(&ctx, &mut pane, id, RawInput::default(), true);
        run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false);
        let blocked = RawInput {
            events: vec![
                Event::Text("X".into()),
                Event::Paste("p\nq".into()),
                key_event(Key::Enter),
                key_event(Key::Backspace),
            ],
            ..Default::default()
        };
        let out = run_pane_frame(&ctx, &mut pane, id, blocked, false);
        assert!(!out.edited);
        assert_eq!(pane.buf.rope().to_string(), "a\rb");
        assert!(!pane.apply_hunk(0..1, "nope\r"));

        pane.loading = false;
        pane.cursor = Pos { line: 0, col: 1 };
        let paste = RawInput {
            events: vec![Event::Paste("x\r\ny\nz".into()), key_event(Key::Enter)],
            ..Default::default()
        };
        let out2 = run_pane_frame(&ctx, &mut pane, id, paste, false);
        assert!(out2.edited);
        assert_eq!(pane.buf.rope().to_string(), "ax\ry\rz\r\rb");
    }

    #[test]
    fn disabling_syntax_highlight_clears_syntax_colors_and_invalidates_galley_cache() {
        let ctx = egui::Context::default();
        let id = Id::new("test_editor_syntax_toggle");
        let path = Some(PathBuf::from("sample.rs"));
        let mappings = CompiledFiletypeMappings::default();
        let mut pane =
            EditorPane::new("sample.rs".into(), path.clone(), path, false, &mappings, ThemeId::Dark);
        pane.set_buffer(
            TextBuffer::from_str_content("fn main() { let x = 42; }\n"),
            None,
            &mappings,
        );
        let palette = Palette::dark();

        let render = |pane: &mut EditorPane, syntax_highlight: bool| {
            let opts = EditorViewOptions {
                syntax_highlight,
                ..EditorViewOptions::default()
            };
            let _ = ctx.run(RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let rect = ui.available_rect_before_wrap();
                    pane.show(
                        ui,
                        id,
                        &FontId::monospace(13.0),
                        0,
                        opts,
                        &palette,
                        rect,
                        false,
                        true,
                        |_| RowDecoration::default(),
                    );
                });
            });
        };

        render(&mut pane, true);
        let highlighted_colors: Vec<Color32> = pane
            .galley_cache
            .get(&0)
            .expect("line 0 galley should be cached")
            .segments[&0]
            .job
            .sections
            .iter()
            .map(|s| s.format.color)
            .collect();
        assert!(
            highlighted_colors.iter().any(|&c| c != palette.editor_text),
            "expected syntax colors when syntax highlighting is enabled: {highlighted_colors:?}"
        );

        render(&mut pane, false);
        let plain_colors: Vec<Color32> = pane
            .galley_cache
            .get(&0)
            .expect("line 0 galley should be recached")
            .segments[&0]
            .job
            .sections
            .iter()
            .map(|s| s.format.color)
            .collect();
        assert!(
            !plain_colors.is_empty() && plain_colors.iter().all(|&c| c == palette.editor_text),
            "expected plain editor text color when syntax highlighting is disabled: {plain_colors:?}"
        );

        // Editing while disabled and re-enabling must invalidate checkpoints and restore syntax colors.
        let end = pane.buf.pos_to_char(Pos { line: 0, col: 0 });
        pane.buf.replace_chars(
            end..end,
            "pub ",
            Pos { line: 0, col: 0 },
            None,
            EditGroup::InsertWord,
        );
        render(&mut pane, false);
        render(&mut pane, true);
        let restored_colors: Vec<Color32> = pane
            .galley_cache
            .get(&0)
            .expect("line 0 galley should be recached on re-enable")
            .segments[&0]
            .job
            .sections
            .iter()
            .map(|s| s.format.color)
            .collect();
        assert!(
            restored_colors.iter().any(|&c| c != palette.editor_text),
            "expected syntax colors after editing while disabled and re-enabling: {restored_colors:?}"
        );
    }
}
