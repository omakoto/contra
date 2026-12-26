use std::any::Any;
use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, Read};
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use imara_diff::intern::{InternedInput, TokenSource};
use imara_diff::{diff, Algorithm};
use ropey::iter::Lines;
use ropey::{Rope, RopeSlice};
use serde::{Deserialize, Deserializer, Serialize};

use crate::filters::{CompiledTextFilters, TextFilterRule};
use crate::move_detect::{detect_moves, move_effective_whitespace_mode};
use crate::text_buf::{
    diff_line_count_of_rope, line_eol_str, read_chunk_full, rope_slice_stripped,
    rope_slice_stripped_len_bytes, strip_eol,
};
use crate::tree_list::FileLineDelta;

const MAX_INLINE_CHUNK_LINES: usize = 64;
const MAX_INLINE_CHUNK_BYTES: usize = 16 * 1024;
const LINE_DELTA_BINARY_PROBE_BYTES: usize = 8 * 1024;
const LINE_DELTA_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_DIFF_DELTA_BYTES: u64 = 16 * 1024 * 1024;
const MAX_COUNT_DELTA_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhitespaceMode {
    #[default]
    None,
    Trailing,
    Leading,
    LeadingAndTrailing,
    Changes,
    All,
}

impl WhitespaceMode {
    pub const ALL: [Self; 6] = [
        Self::None,
        Self::Trailing,
        Self::Leading,
        Self::LeadingAndTrailing,
        Self::Changes,
        Self::All,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "Don't ignore whitespace",
            Self::Trailing => "Ignore trailing whitespace",
            Self::Leading => "Ignore leading whitespace",
            Self::LeadingAndTrailing => "Ignore leading & trailing whitespace",
            Self::Changes => "Ignore whitespace changes",
            Self::All => "Ignore all whitespace",
        }
    }

    pub const fn toolbar_label(self) -> &'static str {
        match self {
            Self::None => "WS: Exact",
            Self::Trailing => "WS: No trailing",
            Self::Leading => "WS: No leading",
            Self::LeadingAndTrailing => "WS: No ends",
            Self::Changes => "WS: Ignore changes",
            Self::All => "WS: Ignore all",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::None => "Compare all whitespace characters literally",
            Self::Trailing => "Ignore spaces and tabs at the end of lines",
            Self::Leading => "Ignore indentation at the start of lines",
            Self::LeadingAndTrailing => "Ignore leading indentation and trailing spaces/tabs",
            Self::Changes => {
                "Ignore leading/trailing whitespace and treat internal runs of whitespace as equivalent"
            }
            Self::All => "Ignore all whitespace differences anywhere on a line",
        }
    }
}

/// Deserializes `WhitespaceMode` from either its current snake_case string
/// representation or legacy boolean `ignore_whitespace` values (`false` -> `None`,
/// `true` -> `All`) so existing settings files continue to load cleanly.
pub fn deserialize_whitespace_mode<'de, D>(deserializer: D) -> Result<WhitespaceMode, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawWhitespace {
        Bool(bool),
        Mode(WhitespaceMode),
    }
    match RawWhitespace::deserialize(deserializer)? {
        RawWhitespace::Bool(false) => Ok(WhitespaceMode::None),
        RawWhitespace::Bool(true) => Ok(WhitespaceMode::All),
        RawWhitespace::Mode(mode) => Ok(mode),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffAlgorithmChoice {
    Histogram,
    Myers,
}

impl DiffAlgorithmChoice {
    fn to_imara(self) -> Algorithm {
        match self {
            Self::Histogram => Algorithm::Histogram,
            Self::Myers => Algorithm::Myers,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Histogram => "Histogram",
            Self::Myers => "Myers",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Histogram => {
                "Anchors on rare common lines first for cleaner, more readable code diffs"
            }
            Self::Myers => {
                "Classic shortest-edit-script algorithm (minimum total line insertions/deletions)"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveDetectionMode {
    #[default]
    Off,
    Exact,
    ExactIgnoreIndent,
    Fuzzy,
}

impl MoveDetectionMode {
    pub const ALL: [Self; 4] = [
        Self::Off,
        Self::Exact,
        Self::ExactIgnoreIndent,
        Self::Fuzzy,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Exact => "Exact",
            Self::ExactIgnoreIndent => "Exact (ignore indent)",
            Self::Fuzzy => "Fuzzy",
        }
    }

    pub const fn toolbar_label(self) -> &'static str {
        match self {
            Self::Off => "Move: Off",
            Self::Exact => "Move: Exact",
            Self::ExactIgnoreIndent => "Move: No indent",
            Self::Fuzzy => "Move: Fuzzy",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Off => "Do not detect moved blocks of lines",
            Self::Exact => "Detect blocks of identical lines moved to a different location",
            Self::ExactIgnoreIndent => {
                "Detect moved blocks of identical lines even when leading indentation changed"
            }
            Self::Fuzzy => {
                "Detect moved blocks including blocks edited after moving, with inline diffs"
            }
        }
    }

    pub const fn inline_whitespace_mode(self, base: WhitespaceMode) -> WhitespaceMode {
        let ignore_indent = matches!(self, Self::ExactIgnoreIndent | Self::Fuzzy);
        move_effective_whitespace_mode(base, ignore_indent)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffOptions {
    pub algorithm: DiffAlgorithmChoice,
    pub move_detection: MoveDetectionMode,
    pub whitespace_mode: WhitespaceMode,
    pub trim_blank_lines: bool,
    pub text_filters: Vec<TextFilterRule>,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            algorithm: DiffAlgorithmChoice::Histogram,
            move_detection: MoveDetectionMode::Off,
            whitespace_mode: WhitespaceMode::None,
            trim_blank_lines: false,
            text_filters: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkKind {
    Insert,
    Delete,
    Replace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkMoveInfo {
    /// Index of the counterpart chunk in the same pair's chunk list.
    pub partner_chunk: usize,
    /// Stable ID shared by both ends of a moved pair within a diff pair.
    pub move_id: usize,
    /// `true` when matched via fuzzy similarity with intra-block edits.
    pub edited: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffChunk {
    pub left: Range<usize>,
    pub right: Range<usize>,
    pub kind: ChunkKind,
    pub conflict: bool,
    pub moved: Option<ChunkMoveInfo>,
}

#[derive(Clone, Debug)]
pub struct DiffResult {
    pub generation: u64,
    pub revisions: Vec<u64>,
    pub options: DiffOptions,
    pub pairs: Vec<Vec<DiffChunk>>,
    pub three_way_conflict_count: usize,
    pub elapsed_ms: f32,
    pub text_filter_warning: bool,
}

#[derive(Clone, Debug, Default)]
pub struct InlineDiff {
    pub left_lines: Vec<Vec<Range<usize>>>,
    pub right_lines: Vec<Vec<Range<usize>>>,
}

struct ExactRopeLines<'a> {
    rope: &'a Rope,
    count: usize,
}

impl<'a> TokenSource for ExactRopeLines<'a> {
    type Token = RopeSlice<'a>;
    type Tokenizer = std::iter::Take<Lines<'a>>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.rope.lines().take(self.count)
    }

    fn estimate_tokens(&self) -> u32 {
        self.count.min(u32::MAX as usize) as u32
    }
}

struct NormalizedRopeLines<'a> {
    rope: &'a Rope,
    count: usize,
    mode: WhitespaceMode,
}

impl<'a> TokenSource for NormalizedRopeLines<'a> {
    type Token = String;
    type Tokenizer = NormalizedRopeLineIter<'a>;

    fn tokenize(&self) -> Self::Tokenizer {
        NormalizedRopeLineIter {
            lines: self.rope.lines().take(self.count),
            mode: self.mode,
        }
    }

    fn estimate_tokens(&self) -> u32 {
        self.count.min(u32::MAX as usize) as u32
    }
}

struct NormalizedRopeLineIter<'a> {
    lines: std::iter::Take<Lines<'a>>,
    mode: WhitespaceMode,
}

impl Iterator for NormalizedRopeLineIter<'_> {
    type Item = String;

    fn next(&mut self) -> Option<Self::Item> {
        self.lines
            .next()
            .map(|slice| normalize_rope_line(slice, self.mode))
    }
}

pub(crate) fn normalize_line_body(body: &str, mode: WhitespaceMode) -> String {
    match mode {
        WhitespaceMode::None => body.to_owned(),
        WhitespaceMode::Trailing => body.trim_end().to_owned(),
        WhitespaceMode::Leading => body.trim_start().to_owned(),
        WhitespaceMode::LeadingAndTrailing => body.trim().to_owned(),
        WhitespaceMode::Changes => {
            let mut out = String::with_capacity(body.len());
            let mut pending_space = false;
            for ch in body.chars() {
                if ch.is_whitespace() {
                    if !out.is_empty() {
                        pending_space = true;
                    }
                } else {
                    if pending_space {
                        out.push(' ');
                        pending_space = false;
                    }
                    out.push(ch);
                }
            }
            out
        }
        WhitespaceMode::All => body.chars().filter(|c| !c.is_whitespace()).collect(),
    }
}

fn normalize_rope_line(slice: RopeSlice<'_>, mode: WhitespaceMode) -> String {
    match mode {
        WhitespaceMode::None => slice.to_string(),
        WhitespaceMode::Leading => {
            // Strip only leading whitespace before the line body while preserving
            // trailing whitespace and the original line ending.
            let raw = Cow::from(slice);
            let body = strip_eol(&raw);
            let eol = &raw[body.len()..];
            let trimmed = body.trim_start();
            let mut out = String::with_capacity(trimmed.len() + eol.len());
            out.push_str(trimmed);
            out.push_str(eol);
            out
        }
        _ => normalize_line_body(&rope_slice_stripped(slice), mode),
    }
}

fn prepare_filtered_rope<'a>(rope: &'a Rope, filters: &CompiledTextFilters) -> (Cow<'a, Rope>, bool) {
    if filters.is_empty() {
        return (Cow::Borrowed(rope), false);
    }
    let text: Cow<'_, str> = rope
        .slice(..)
        .as_str()
        .map(Cow::Borrowed)
        .unwrap_or_else(|| Cow::Owned(rope.to_string()));
    let (filtered, had_error) = filters.apply_if_matched_checked(&text);
    let cow = match filtered {
        Some(filtered) => Cow::Owned(Rope::from_str(&filtered)),
        None => Cow::Borrowed(rope),
    };
    (cow, had_error)
}

#[cfg(test)]
pub fn compute_pair_diff(left: &Rope, right: &Rope, options: &DiffOptions) -> Vec<DiffChunk> {
    let filters = CompiledTextFilters::compile(&options.text_filters);
    let (fl, _) = prepare_filtered_rope(left, &filters);
    let (fr, _) = prepare_filtered_rope(right, &filters);
    let mut chunks = compute_pair_diff_prepared(
        fl.as_ref(),
        diff_line_count_of_rope(left),
        fr.as_ref(),
        diff_line_count_of_rope(right),
        options,
    );
    if options.trim_blank_lines {
        trim_blank_line_edges(fl.as_ref(), fr.as_ref(), &mut chunks);
    }
    detect_moves(
        fl.as_ref(),
        fr.as_ref(),
        chunks,
        options.move_detection,
        options.whitespace_mode,
    )
}

fn compute_pair_diff_prepared(
    left: &Rope,
    left_count: usize,
    right: &Rope,
    right_count: usize,
    options: &DiffOptions,
) -> Vec<DiffChunk> {
    let left_count = left_count.min(left.len_lines());
    let right_count = right_count.min(right.len_lines());
    let mut chunks = Vec::new();
    let algo = options.algorithm.to_imara();

    let mut push_hunk = |before: Range<u32>, after: Range<u32>| {
        let left_r = before.start as usize..before.end as usize;
        let right_r = after.start as usize..after.end as usize;
        let kind = match (left_r.is_empty(), right_r.is_empty()) {
            (true, false) => ChunkKind::Insert,
            (false, true) => ChunkKind::Delete,
            _ => ChunkKind::Replace,
        };
        chunks.push(DiffChunk {
            left: left_r,
            right: right_r,
            kind,
            conflict: false,
            moved: None,
        });
    };

    if options.whitespace_mode != WhitespaceMode::None {
        let input = InternedInput::new(
            NormalizedRopeLines {
                rope: left,
                count: left_count,
                mode: options.whitespace_mode,
            },
            NormalizedRopeLines {
                rope: right,
                count: right_count,
                mode: options.whitespace_mode,
            },
        );
        diff(algo, &input, &mut push_hunk);
    } else {
        let input = InternedInput::new(
            ExactRopeLines {
                rope: left,
                count: left_count,
            },
            ExactRopeLines {
                rope: right,
                count: right_count,
            },
        );
        diff(algo, &input, &mut push_hunk);
    }
    chunks
}

fn is_blank_rope_line(rope: &Rope, line: usize) -> bool {
    line < rope.len_lines() && rope.line(line).chars().all(char::is_whitespace)
}

fn chunk_has_non_blank_line(rope: &Rope, range: Range<usize>) -> bool {
    range.into_iter().any(|line| !is_blank_rope_line(rope, line))
}

/// Drops chunks whose changed lines are exclusively blank on both sides while
/// leaving non-blank chunks' pre-trim ranges intact for 3-way conflict detection.
fn drop_all_blank_chunks(left: &Rope, right: &Rope, chunks: &mut Vec<DiffChunk>) {
    chunks.retain(|chunk| {
        chunk_has_non_blank_line(left, chunk.left.clone())
            || chunk_has_non_blank_line(right, chunk.right.clone())
    });
}

/// Trims blank lines from the start and end of each side of every diff chunk,
/// dropping chunks whose differences consisted exclusively of blank lines.
fn trim_blank_line_edges(left: &Rope, right: &Rope, chunks: &mut Vec<DiffChunk>) {
    chunks.retain_mut(|chunk| {
        while chunk.left.start < chunk.left.end && is_blank_rope_line(left, chunk.left.start) {
            chunk.left.start += 1;
        }
        while chunk.left.start < chunk.left.end
            && is_blank_rope_line(left, chunk.left.end - 1)
        {
            chunk.left.end -= 1;
        }
        while chunk.right.start < chunk.right.end && is_blank_rope_line(right, chunk.right.start) {
            chunk.right.start += 1;
        }
        while chunk.right.start < chunk.right.end
            && is_blank_rope_line(right, chunk.right.end - 1)
        {
            chunk.right.end -= 1;
        }
        if chunk.left.is_empty() && chunk.right.is_empty() {
            return false;
        }
        chunk.kind = match (chunk.left.is_empty(), chunk.right.is_empty()) {
            (true, false) => ChunkKind::Insert,
            (false, true) => ChunkKind::Delete,
            _ => ChunkKind::Replace,
        };
        true
    });
}

pub fn compute_diff(
    generation: u64,
    ropes: &[Rope],
    revisions: Vec<u64>,
    options: DiffOptions,
) -> DiffResult {
    let started = Instant::now();
    let filters = CompiledTextFilters::compile(&options.text_filters);
    let orig_counts: Vec<usize> = ropes.iter().map(diff_line_count_of_rope).collect();
    let mut text_filter_warning = false;
    let effective: Vec<Cow<'_, Rope>> = ropes
        .iter()
        .map(|r| {
            let (cow, had_error) = prepare_filtered_rope(r, &filters);
            text_filter_warning |= had_error;
            cow
        })
        .collect();
    let (pairs, three_way_conflict_count) = if effective.len() == 3 {
        let (mut left_mid, mut mid_right) = rayon::join(
            || {
                compute_pair_diff_prepared(
                    effective[0].as_ref(),
                    orig_counts[0],
                    effective[1].as_ref(),
                    orig_counts[1],
                    &options,
                )
            },
            || {
                compute_pair_diff_prepared(
                    effective[1].as_ref(),
                    orig_counts[1],
                    effective[2].as_ref(),
                    orig_counts[2],
                    &options,
                )
            },
        );
        if options.trim_blank_lines {
            drop_all_blank_chunks(effective[0].as_ref(), effective[1].as_ref(), &mut left_mid);
            drop_all_blank_chunks(effective[1].as_ref(), effective[2].as_ref(), &mut mid_right);
        }
        mark_three_way_conflicts(
            effective[0].as_ref(),
            effective[2].as_ref(),
            &mut left_mid,
            &mut mid_right,
            options.whitespace_mode,
        );
        let conflict_count = count_three_way_conflicts(&left_mid, &mid_right);
        if options.trim_blank_lines {
            trim_blank_line_edges(effective[0].as_ref(), effective[1].as_ref(), &mut left_mid);
            trim_blank_line_edges(effective[1].as_ref(), effective[2].as_ref(), &mut mid_right);
        }
        let pairs = if options.move_detection != MoveDetectionMode::Off {
            let (lm, mr) = rayon::join(
                || {
                    detect_moves(
                        effective[0].as_ref(),
                        effective[1].as_ref(),
                        left_mid,
                        options.move_detection,
                        options.whitespace_mode,
                    )
                },
                || {
                    detect_moves(
                        effective[1].as_ref(),
                        effective[2].as_ref(),
                        mid_right,
                        options.move_detection,
                        options.whitespace_mode,
                    )
                },
            );
            vec![lm, mr]
        } else {
            vec![left_mid, mid_right]
        };
        (pairs, conflict_count)
    } else {
        let pairs = (0..effective.len().saturating_sub(1))
            .map(|i| {
                let mut raw = compute_pair_diff_prepared(
                    effective[i].as_ref(),
                    orig_counts[i],
                    effective[i + 1].as_ref(),
                    orig_counts[i + 1],
                    &options,
                );
                if options.trim_blank_lines {
                    trim_blank_line_edges(
                        effective[i].as_ref(),
                        effective[i + 1].as_ref(),
                        &mut raw,
                    );
                }
                detect_moves(
                    effective[i].as_ref(),
                    effective[i + 1].as_ref(),
                    raw,
                    options.move_detection,
                    options.whitespace_mode,
                )
            })
            .collect();
        (pairs, 0)
    };
    DiffResult {
        generation,
        revisions,
        options,
        pairs,
        three_way_conflict_count,
        elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
        text_filter_warning,
    }
}

/// Counts connected clusters of conflicting chunks across the two adjacent pairs
/// of a 3-way diff so the reported count is symmetric with respect to pane order.
pub fn count_three_way_conflicts(left_mid: &[DiffChunk], mid_right: &[DiffChunk]) -> usize {
    let mut intervals: Vec<Range<usize>> = left_mid
        .iter()
        .filter(|c| c.conflict)
        .map(|c| c.right.clone())
        .chain(
            mid_right
                .iter()
                .filter(|c| c.conflict)
                .map(|c| c.left.clone()),
        )
        .collect();
    intervals.sort_by_key(|r| (r.start, r.end));
    let mut clusters = 0usize;
    let mut current: Option<Range<usize>> = None;
    for r in intervals {
        match &mut current {
            Some(cur) if r.start <= cur.end => cur.end = cur.end.max(r.end),
            _ => {
                clusters += 1;
                current = Some(r);
            }
        }
    }
    clusters
}

/// Flags overlapping or touching edits against the middle pane in a 3-way diff,
/// leaving identical 1-to-1 convergent edits unmarked.
fn mark_three_way_conflicts(
    left: &Rope,
    right: &Rope,
    left_mid: &mut [DiffChunk],
    mid_right: &mut [DiffChunk],
    whitespace_mode: WhitespaceMode,
) {
    let mut i = 0;
    let mut j = 0;
    while i < left_mid.len() && j < mid_right.len() {
        let lm_mid = left_mid[i].right.clone();
        let mr_mid = mid_right[j].left.clone();
        if ranges_conflict(&lm_mid, &mr_mid) {
            let convergent = lm_mid == mr_mid
                && line_ranges_equal(
                    left,
                    left_mid[i].left.clone(),
                    right,
                    mid_right[j].right.clone(),
                    whitespace_mode,
                );
            if !convergent {
                left_mid[i].conflict = true;
                mid_right[j].conflict = true;
            }
        }
        if lm_mid.end < mr_mid.end || (lm_mid.end == mr_mid.end && lm_mid.start <= mr_mid.start) {
            i += 1;
        } else {
            j += 1;
        }
    }
}

fn ranges_conflict(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start <= b.end && b.start <= a.end
}

fn line_ranges_equal(
    left: &Rope,
    left_r: Range<usize>,
    right: &Rope,
    right_r: Range<usize>,
    whitespace_mode: WhitespaceMode,
) -> bool {
    if left_r.len() != right_r.len() {
        return false;
    }
    left_r.zip(right_r).all(|(li, ri)| {
        let l = left.line(li);
        let r = right.line(ri);
        if whitespace_mode == WhitespaceMode::None {
            l == r
        } else {
            normalize_rope_line(l, whitespace_mode) == normalize_rope_line(r, whitespace_mode)
        }
    })
}

impl DiffChunk {
    pub fn side(&self, left_side: bool) -> &Range<usize> {
        if left_side {
            &self.left
        } else {
            &self.right
        }
    }
}

/// Maps a fractional line index across `chunks` using piecewise-linear
/// interpolation inside diff hunks and across bounded inter-chunk gaps (so
/// gaps of unequal length produced by blank-line edge trimming remain continuous),
/// and a constant line offset after the final hunk.
pub fn map_line_across_chunks(chunks: &[DiffChunk], line: f32, forward: bool) -> f32 {
    if chunks.is_empty() {
        return line.max(0.0);
    }
    if line < 0.0 {
        return 0.0;
    }
    let idx = chunks.partition_point(|c| (c.side(forward).end as f32) < line);
    if let Some(chunk) = chunks.get(idx) {
        let s = chunk.side(forward);
        let d = chunk.side(!forward);
        if line >= s.start as f32 && line <= s.end as f32 {
            let s_len = (s.end - s.start) as f32;
            let d_len = (d.end - d.start) as f32;
            if s_len <= f32::EPSILON {
                return d.start as f32;
            }
            let t = (line - s.start as f32) / s_len;
            return (d.start as f32 + t * d_len).max(0.0);
        }

        let (gap_s_start, gap_d_start) = if idx == 0 {
            (0.0, 0.0)
        } else {
            let prev = &chunks[idx - 1];
            (prev.side(forward).end as f32, prev.side(!forward).end as f32)
        };
        let gap_s_end = s.start as f32;
        let gap_d_end = d.start as f32;
        let s_len = gap_s_end - gap_s_start;
        let d_len = gap_d_end - gap_d_start;
        if (s_len - d_len).abs() <= f32::EPSILON {
            return (gap_d_start + (line - gap_s_start)).max(0.0);
        }
        if s_len <= f32::EPSILON {
            return gap_d_start.max(0.0);
        }
        let t = (line - gap_s_start) / s_len;
        return (gap_d_start + t * d_len).max(0.0);
    }
    let prev = &chunks[idx - 1];
    let offset = prev.side(!forward).end as f32 - prev.side(forward).end as f32;
    (line + offset).max(0.0)
}

/// Returns the sub-slice range of `chunks` whose `side` intersects `visible_lines`.
pub fn visible_chunk_indices(
    chunks: &[DiffChunk],
    visible_lines: Range<usize>,
    left_side: bool,
) -> Range<usize> {
    let start = chunks.partition_point(|c| c.side(left_side).end < visible_lines.start);
    let end = chunks.partition_point(|c| c.side(left_side).start <= visible_lines.end);
    start.min(end)..end
}

struct InlineToken<'a> {
    line_offset: Option<usize>,
    bytes: Range<usize>,
    text: &'a str,
}

struct SliceTokens<'a>(&'a [InlineToken<'a>]);

impl<'a> TokenSource for SliceTokens<'a> {
    type Token = &'a str;
    type Tokenizer = std::iter::Map<std::slice::Iter<'a, InlineToken<'a>>, fn(&InlineToken<'a>) -> &'a str>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.0.iter().map(|t| t.text)
    }

    fn estimate_tokens(&self) -> u32 {
        self.0.len().min(u32::MAX as usize) as u32
    }
}

/// Computes lazy word/token-level diff highlight ranges for a single `Replace`
/// chunk. Returns `None` when the chunk exceeds safety bounds so minified or
/// massive replacements do not stall UI rendering.
#[cfg(test)]
pub fn compute_inline_diff(
    left: &Rope,
    left_range: Range<usize>,
    right: &Rope,
    right_range: Range<usize>,
    whitespace_mode: WhitespaceMode,
    text_filters: &CompiledTextFilters,
) -> Option<InlineDiff> {
    compute_inline_diff_checked(
        left,
        left_range,
        right,
        right_range,
        whitespace_mode,
        text_filters,
    )
    .0
}

/// Same as inline diff computation, also reporting whether any active text
/// filter aborted at runtime (for example, exceeding its backtrack limit).
pub(crate) fn compute_inline_diff_checked(
    left: &Rope,
    left_range: Range<usize>,
    right: &Rope,
    right_range: Range<usize>,
    whitespace_mode: WhitespaceMode,
    text_filters: &CompiledTextFilters,
) -> (Option<InlineDiff>, bool) {
    if left_range.is_empty()
        || right_range.is_empty()
        || left_range.len() > MAX_INLINE_CHUNK_LINES
        || right_range.len() > MAX_INLINE_CHUNK_LINES
    {
        return (None, false);
    }

    let Some(left_strs) = collect_stripped_lines(left, left_range.clone(), MAX_INLINE_CHUNK_BYTES)
    else {
        return (None, false);
    };
    let left_bytes: usize = left_strs.iter().map(|(s, _)| s.len()).sum();
    let Some(right_strs) = collect_stripped_lines(
        right,
        right_range.clone(),
        MAX_INLINE_CHUNK_BYTES.saturating_sub(left_bytes),
    ) else {
        return (None, false);
    };

    let left_total = diff_line_count_of_rope(left);
    let right_total = diff_line_count_of_rope(right);
    let mut had_error = false;
    let left_tokens = tokenize_lines(
        &left_strs,
        left_range.start == 0,
        left_range.end >= left_total,
        whitespace_mode,
        text_filters,
        &mut had_error,
    );
    let right_tokens = tokenize_lines(
        &right_strs,
        right_range.start == 0,
        right_range.end >= right_total,
        whitespace_mode,
        text_filters,
        &mut had_error,
    );
    let input = InternedInput::new(SliceTokens(&left_tokens), SliceTokens(&right_tokens));

    let mut result = InlineDiff {
        left_lines: vec![Vec::new(); left_range.len()],
        right_lines: vec![Vec::new(); right_range.len()],
    };
    diff(Algorithm::Histogram, &input, |before: Range<u32>, after: Range<u32>| {
        record_token_spans(&left_tokens[before.start as usize..before.end as usize], &mut result.left_lines);
        record_token_spans(&right_tokens[after.start as usize..after.end as usize], &mut result.right_lines);
    });
    (Some(result), had_error)
}

fn collect_stripped_lines(
    rope: &Rope,
    range: Range<usize>,
    budget: usize,
) -> Option<Vec<(Cow<'_, str>, &'static str)>> {
    let mut out = Vec::with_capacity(range.len());
    let mut used = 0usize;
    for line_idx in range {
        if line_idx >= rope.len_lines() {
            out.push((Cow::Borrowed(""), ""));
            continue;
        }
        let line_slice = rope.line(line_idx);
        let stripped_len = rope_slice_stripped_len_bytes(line_slice);
        if stripped_len > budget.saturating_sub(used) {
            return None;
        }
        let stripped = rope_slice_stripped(line_slice);
        used += stripped_len;
        out.push((stripped, line_eol_str(line_slice)));
    }
    Some(out)
}

fn tokenize_lines<'a>(
    lines: &'a [(Cow<'a, str>, &'static str)],
    at_file_start: bool,
    at_file_end: bool,
    whitespace_mode: WhitespaceMode,
    text_filters: &CompiledTextFilters,
    had_filter_error: &mut bool,
) -> Vec<InlineToken<'a>> {
    let mut tokens = Vec::new();
    let mut line_raw: Vec<(bool, Range<usize>, &'a str)> = Vec::new();
    let (per_line_kept, had_error) =
        text_filters.apply_chunk_with_origin_checked(lines, at_file_start, at_file_end);
    *had_filter_error |= had_error;
    for (line_offset, kept_ranges) in per_line_kept.into_iter().enumerate() {
        line_raw.clear();
        let line_body = lines[line_offset].0.as_ref();
        for orig_range in kept_ranges {
            let s = &line_body[orig_range.clone()];
            let mut iter = s.char_indices().peekable();
            while let Some((start, ch)) = iter.next() {
                let mut end = start + ch.len_utf8();
                let is_ws = ch.is_whitespace();
                if ch.is_alphanumeric() || ch == '_' {
                    while let Some(&(next_i, next_ch)) = iter.peek() {
                        if next_ch.is_alphanumeric() || next_ch == '_' {
                            end = next_i + next_ch.len_utf8();
                            iter.next();
                        } else {
                            break;
                        }
                    }
                } else if is_ws {
                    while let Some(&(next_i, next_ch)) = iter.peek() {
                        if next_ch.is_whitespace() {
                            end = next_i + next_ch.len_utf8();
                            iter.next();
                        } else {
                            break;
                        }
                    }
                }
                let orig_start = orig_range.start + start;
                let orig_end = orig_range.start + end;
                line_raw.push((is_ws, orig_start..orig_end, &s[start..end]));
            }
        }

        // Trim leading/trailing whitespace across the filtered token stream so
        // whitespace runs split by a removed text-filter match behave identically
        // to line-level whitespace normalization.
        let mut lo = 0usize;
        let mut hi = line_raw.len();
        if matches!(
            whitespace_mode,
            WhitespaceMode::Leading | WhitespaceMode::LeadingAndTrailing | WhitespaceMode::Changes
        ) {
            while lo < hi && line_raw[lo].0 {
                lo += 1;
            }
        }
        if matches!(
            whitespace_mode,
            WhitespaceMode::Trailing | WhitespaceMode::LeadingAndTrailing | WhitespaceMode::Changes
        ) {
            while hi > lo && line_raw[hi - 1].0 {
                hi -= 1;
            }
        }

        let mut prev_was_ws = false;
        for (is_ws, bytes, raw_text) in line_raw[lo..hi].iter().cloned() {
            if is_ws {
                match whitespace_mode {
                    WhitespaceMode::All => continue,
                    WhitespaceMode::Changes => {
                        // Collapse adjacent interior whitespace tokens separated
                        // only by a filtered-out match into a single space token.
                        if prev_was_ws {
                            continue;
                        }
                        prev_was_ws = true;
                        tokens.push(InlineToken {
                            line_offset: Some(line_offset),
                            bytes,
                            text: " ",
                        });
                    }
                    _ => {
                        prev_was_ws = true;
                        tokens.push(InlineToken {
                            line_offset: Some(line_offset),
                            bytes,
                            text: raw_text,
                        });
                    }
                }
            } else {
                prev_was_ws = false;
                tokens.push(InlineToken {
                    line_offset: Some(line_offset),
                    bytes,
                    text: raw_text,
                });
            }
        }
        if line_offset + 1 < lines.len() {
            tokens.push(InlineToken {
                line_offset: None,
                bytes: 0..0,
                text: "\n",
            });
        }
    }
    tokens
}

fn record_token_spans(tokens: &[InlineToken<'_>], per_line: &mut [Vec<Range<usize>>]) {
    for tok in tokens {
        let Some(line_offset) = tok.line_offset else {
            continue;
        };
        let spans = &mut per_line[line_offset];
        if let Some(last) = spans.last_mut() {
            if last.end == tok.bytes.start {
                last.end = tok.bytes.end;
                continue;
            }
        }
        spans.push(tok.bytes.clone());
    }
}

struct DiffRequest {
    generation: u64,
    ropes: Vec<Rope>,
    revisions: Vec<u64>,
    options: DiffOptions,
    run_at: Instant,
}

struct WorkerState {
    pending: Option<DiffRequest>,
    shutdown: bool,
    dead: bool,
}

pub enum DiffWorkerEvent {
    Result(DiffResult),
    Failed {
        generation: Option<u64>,
        message: String,
    },
}

/// Coalescing background diff thread where each new request supersedes any
/// unstarted snapshot. Automatically respawns if the worker thread ever exits.
pub struct DiffWorker {
    ctx: egui::Context,
    shared: Arc<(Mutex<WorkerState>, Condvar)>,
    rx: Option<Receiver<DiffWorkerEvent>>,
}

impl DiffWorker {
    pub fn new(ctx: egui::Context) -> Self {
        let (shared, rx) = Self::spawn_thread(ctx.clone());
        Self {
            ctx,
            shared,
            rx: Some(rx),
        }
    }

    fn spawn_thread(
        ctx: egui::Context,
    ) -> (
        Arc<(Mutex<WorkerState>, Condvar)>,
        Receiver<DiffWorkerEvent>,
    ) {
        let shared = Arc::new((
            Mutex::new(WorkerState {
                pending: None,
                shutdown: false,
                dead: false,
            }),
            Condvar::new(),
        ));
        let (tx, rx) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("contra-diff".into())
            .spawn(move || worker_loop(worker_shared, tx, ctx))
            .expect("failed to spawn diff worker thread");
        (shared, rx)
    }

    pub fn request(
        &mut self,
        generation: u64,
        ropes: Vec<Rope>,
        revisions: Vec<u64>,
        options: DiffOptions,
        debounce: Duration,
    ) {
        let req = DiffRequest {
            generation,
            ropes,
            revisions,
            options,
            run_at: Instant::now() + debounce,
        };
        if self.rx.is_some() {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !state.dead {
                state.pending = Some(req);
                cvar.notify_one();
                return;
            }
        }
        let (shared, rx) = Self::spawn_thread(self.ctx.clone());
        self.shared = shared;
        self.rx = Some(rx);
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.pending = Some(req);
        cvar.notify_one();
    }

    pub fn poll_latest(&mut self) -> Option<DiffWorkerEvent> {
        let rx = self.rx.as_ref()?;
        let mut latest = None;
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(ev) => latest = Some(ev),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if let Some(ev) = latest {
            // Keep `self.rx` intact if a buffered event arrived before disconnect so
            // the next poll still observes the disconnect cleanly.
            return Some(ev);
        }
        if disconnected {
            self.rx = None;
            return Some(DiffWorkerEvent::Failed {
                generation: None,
                message: "Background diff worker terminated unexpectedly.".into(),
            });
        }
        None
    }
}

impl Drop for DiffWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        state.pending = None;
        cvar.notify_one();
    }
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic".into()
    }
}

struct WorkerDeadGuard<'a>(&'a Mutex<WorkerState>);

impl Drop for WorkerDeadGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).dead = true;
    }
}

fn worker_loop(
    shared: Arc<(Mutex<WorkerState>, Condvar)>,
    tx: Sender<DiffWorkerEvent>,
    ctx: egui::Context,
) {
    let (lock, cvar) = &*shared;
    let _dead_guard = WorkerDeadGuard(lock);
    loop {
        let req = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                match &state.pending {
                    None => state = cvar.wait(state).unwrap_or_else(|e| e.into_inner()),
                    Some(req) => {
                        let now = Instant::now();
                        if req.run_at <= now {
                            break state.pending.take().unwrap();
                        }
                        let wait_dur = req.run_at.saturating_duration_since(now);
                        let (guard, _) = cvar
                            .wait_timeout(state, wait_dur)
                            .unwrap_or_else(|e| e.into_inner());
                        state = guard;
                    }
                }
            }
        };
        let generation = req.generation;
        let event = match panic::catch_unwind(AssertUnwindSafe(|| {
            compute_diff(generation, &req.ropes, req.revisions, req.options)
        })) {
            Ok(result) => DiffWorkerEvent::Result(result),
            Err(payload) => DiffWorkerEvent::Failed {
                generation: Some(generation),
                message: format!(
                    "Background diff failed: {}",
                    panic_payload_message(payload.as_ref())
                ),
            },
        };
        if tx.send(event).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

struct ByteLineIter<'a>(&'a [u8]);

impl<'a> Iterator for ByteLineIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        match self.0.iter().position(|&b| b == b'\n' || b == b'\r') {
            Some(pos) => {
                let end = if self.0[pos] == b'\r' && self.0.get(pos + 1) == Some(&b'\n') {
                    pos + 2
                } else {
                    pos + 1
                };
                let (line, rest) = self.0.split_at(end);
                self.0 = rest;
                Some(line)
            }
            None => {
                let line = self.0;
                self.0 = &[];
                Some(line)
            }
        }
    }
}

struct ByteLines<'a>(&'a [u8]);

impl<'a> TokenSource for ByteLines<'a> {
    type Token = &'a [u8];
    type Tokenizer = ByteLineIter<'a>;

    fn tokenize(&self) -> Self::Tokenizer {
        ByteLineIter(self.0)
    }

    fn estimate_tokens(&self) -> u32 {
        (self.0.len() / 32).min(u32::MAX as usize) as u32
    }
}

fn is_binary_probe(bytes: &[u8]) -> bool {
    let probe_len = bytes.len().min(LINE_DELTA_BINARY_PROBE_BYTES);
    bytes[..probe_len].contains(&0)
}

fn count_bytes_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    ByteLineIter(bytes).count()
}

/// Computes `(added, removed)` line counts (or `Binary`) between two raw byte
/// buffers using `imara_diff`'s Histogram algorithm on raw `\n`-delimited lines.
pub fn compute_bytes_line_delta(left: &[u8], right: &[u8]) -> FileLineDelta {
    if is_binary_probe(left) || is_binary_probe(right) {
        return FileLineDelta::Binary;
    }
    if left == right {
        return FileLineDelta::Lines {
            added: 0,
            removed: 0,
        };
    }
    if left.is_empty() {
        return FileLineDelta::Lines {
            added: count_bytes_lines(right),
            removed: 0,
        };
    }
    if right.is_empty() {
        return FileLineDelta::Lines {
            added: 0,
            removed: count_bytes_lines(left),
        };
    }
    let input = InternedInput::new(ByteLines(left), ByteLines(right));
    let mut added = 0usize;
    let mut removed = 0usize;
    diff(
        Algorithm::Histogram,
        &input,
        |before: Range<u32>, after: Range<u32>| {
            removed += (before.end - before.start) as usize;
            added += (after.end - after.start) as usize;
        },
    );
    FileLineDelta::Lines { added, removed }
}

fn read_bounded_remainder(
    file: &mut File,
    buf: &mut Vec<u8>,
    max_bytes: usize,
    is_cancelled: &impl Fn() -> bool,
) -> Option<()> {
    let mut chunk = [0u8; LINE_DELTA_STREAM_CHUNK_BYTES];
    loop {
        if is_cancelled() {
            return None;
        }
        match file.read(&mut chunk) {
            Ok(0) => return Some(()),
            Ok(n) => {
                if buf.len().saturating_add(n) > max_bytes {
                    return None;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

/// Computes the line delta for a one-sided (added/untracked or deleted/left-only)
/// file by probing the first 8 KiB for NUL bytes and then streaming `\n` counts
/// in 64 KiB chunks. Returns `None` if cancelled, inaccessible, non-regular, or
/// larger than the non-binary streaming cap.
pub fn count_single_file_delta(
    path: &Path,
    is_added: bool,
    follow_symlinks: bool,
    is_cancelled: &impl Fn() -> bool,
) -> Option<FileLineDelta> {
    if is_cancelled() {
        return None;
    }
    if follow_symlinks {
        let meta = fs::metadata(path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
    } else {
        let sym_meta = fs::symlink_metadata(path).ok()?;
        if sym_meta.file_type().is_symlink() {
            // Git tracks symlinks as single-line blobs containing the link target.
            let _ = fs::read_link(path).ok()?;
            return Some(if is_added {
                FileLineDelta::Lines {
                    added: 1,
                    removed: 0,
                }
            } else {
                FileLineDelta::Lines {
                    added: 0,
                    removed: 1,
                }
            });
        }
        if !sym_meta.file_type().is_file() {
            return None;
        }
    }

    let mut file = File::open(path).ok()?;
    let fd_meta = file.metadata().ok()?;
    if !fd_meta.file_type().is_file() {
        return None;
    }

    let mut probe = [0u8; LINE_DELTA_BINARY_PROBE_BYTES];
    let probe_len = read_chunk_full(&mut file, &mut probe).ok()?;
    if probe[..probe_len].contains(&0) {
        return Some(FileLineDelta::Binary);
    }
    if fd_meta.len() > MAX_COUNT_DELTA_BYTES {
        return None;
    }

    let mut total_bytes = probe_len as u64;
    let mut line_breaks = 0usize;
    let mut prev_was_cr = false;
    for &b in &probe[..probe_len] {
        if b == b'\n' {
            if !prev_was_cr {
                line_breaks += 1;
            }
            prev_was_cr = false;
        } else if b == b'\r' {
            line_breaks += 1;
            prev_was_cr = true;
        } else {
            prev_was_cr = false;
        }
    }
    let mut last_byte = if probe_len > 0 {
        probe[probe_len - 1]
    } else {
        0
    };

    if probe_len == LINE_DELTA_BINARY_PROBE_BYTES {
        let mut chunk = [0u8; LINE_DELTA_STREAM_CHUNK_BYTES];
        loop {
            if is_cancelled() {
                return None;
            }
            match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    total_bytes = total_bytes.saturating_add(n as u64);
                    if total_bytes > MAX_COUNT_DELTA_BYTES {
                        return None;
                    }
                    for &b in &chunk[..n] {
                        if b == b'\n' {
                            if !prev_was_cr {
                                line_breaks += 1;
                            }
                            prev_was_cr = false;
                        } else if b == b'\r' {
                            line_breaks += 1;
                            prev_was_cr = true;
                        } else {
                            prev_was_cr = false;
                        }
                    }
                    last_byte = chunk[n - 1];
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }

    let lines = if total_bytes == 0 {
        0
    } else if last_byte == b'\n' || last_byte == b'\r' {
        line_breaks
    } else {
        line_breaks + 1
    };
    Some(if is_added {
        FileLineDelta::Lines {
            added: lines,
            removed: 0,
        }
    } else {
        FileLineDelta::Lines {
            added: 0,
            removed: lines,
        }
    })
}

/// Computes the line delta between a pair of regular files (`left` -> `right`).
/// Probes the first 8 KiB of both files first so large binary files return
/// `Binary` immediately without reading the full contents, and skips non-binary
/// files exceeding the per-file diff size cap.
pub fn diff_file_pair_delta(
    left: &Path,
    right: &Path,
    is_cancelled: &impl Fn() -> bool,
) -> Option<FileLineDelta> {
    if is_cancelled() {
        return None;
    }
    if !fs::metadata(left).ok()?.file_type().is_file()
        || !fs::metadata(right).ok()?.file_type().is_file()
    {
        return None;
    }
    let mut left_file = File::open(left).ok()?;
    let mut right_file = File::open(right).ok()?;
    let left_meta = left_file.metadata().ok()?;
    let right_meta = right_file.metadata().ok()?;
    if !left_meta.file_type().is_file() || !right_meta.file_type().is_file() {
        return None;
    }

    let mut left_probe = [0u8; LINE_DELTA_BINARY_PROBE_BYTES];
    let left_probe_len = read_chunk_full(&mut left_file, &mut left_probe).ok()?;
    if left_probe[..left_probe_len].contains(&0) {
        return Some(FileLineDelta::Binary);
    }
    let mut right_probe = [0u8; LINE_DELTA_BINARY_PROBE_BYTES];
    let right_probe_len = read_chunk_full(&mut right_file, &mut right_probe).ok()?;
    if right_probe[..right_probe_len].contains(&0) {
        return Some(FileLineDelta::Binary);
    }
    if left_meta.len() > MAX_DIFF_DELTA_BYTES || right_meta.len() > MAX_DIFF_DELTA_BYTES {
        return None;
    }

    let max_bytes = MAX_DIFF_DELTA_BYTES as usize;
    let mut left_buf = Vec::with_capacity((left_meta.len() as usize).min(max_bytes));
    left_buf.extend_from_slice(&left_probe[..left_probe_len]);
    if left_probe_len == LINE_DELTA_BINARY_PROBE_BYTES {
        read_bounded_remainder(&mut left_file, &mut left_buf, max_bytes, is_cancelled)?;
    }

    let mut right_buf = Vec::with_capacity((right_meta.len() as usize).min(max_bytes));
    right_buf.extend_from_slice(&right_probe[..right_probe_len]);
    if right_probe_len == LINE_DELTA_BINARY_PROBE_BYTES {
        read_bounded_remainder(&mut right_file, &mut right_buf, max_bytes, is_cancelled)?;
    }

    if is_cancelled() {
        return None;
    }
    Some(compute_bytes_line_delta(&left_buf, &right_buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_diff_handles_exact_and_ignore_whitespace() {
        let left = Rope::from_str("let x = 1;\nlet y = 2;\n");
        let right = Rope::from_str("let   x=1;\nlet y = 3;\n");

        let exact = compute_pair_diff(&left, &right, &DiffOptions::default());
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].left, 0..2);
        assert_eq!(exact[0].right, 0..2);

        let ignore_ws = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                whitespace_mode: WhitespaceMode::All,
                ..DiffOptions::default()
            },
        );
        assert_eq!(ignore_ws.len(), 1);
        assert_eq!(ignore_ws[0].left, 1..2);
        assert_eq!(ignore_ws[0].right, 1..2);
    }

    #[test]
    fn pair_diff_distinguishes_all_six_whitespace_modes() {
        let diff_with = |a: &str, b: &str, mode: WhitespaceMode| {
            compute_pair_diff(
                &Rope::from_str(a),
                &Rope::from_str(b),
                &DiffOptions {
                    whitespace_mode: mode,
                    ..DiffOptions::default()
                },
            )
        };

        // Trailing only (also ignores CRLF vs LF at EOL, and empty/trailing-only lines)
        assert!(diff_with("foo   \n", "foo\n", WhitespaceMode::Trailing).is_empty());
        assert!(diff_with("foo\r\n", "foo\n", WhitespaceMode::Trailing).is_empty());
        assert!(diff_with("   \n", "\n", WhitespaceMode::Trailing).is_empty());
        assert!(!diff_with("  foo\n", "foo\n", WhitespaceMode::Trailing).is_empty());
        assert!(!diff_with("a  b\n", "a b\n", WhitespaceMode::Trailing).is_empty());

        // Leading only (preserves trailing spaces and EOL differences)
        assert!(diff_with("  \tfoo\n", "foo\n", WhitespaceMode::Leading).is_empty());
        assert!(diff_with("   \n", "\n", WhitespaceMode::Leading).is_empty());
        assert!(!diff_with("  foo\r\n", "foo\n", WhitespaceMode::Leading).is_empty());
        assert!(!diff_with("  foo", "foo\n", WhitespaceMode::Leading).is_empty());
        assert!(!diff_with("foo  \n", "foo\n", WhitespaceMode::Leading).is_empty());
        assert!(!diff_with("a  b\n", "a b\n", WhitespaceMode::Leading).is_empty());

        // Leading and trailing
        assert!(diff_with("  foo  \n", "foo\n", WhitespaceMode::LeadingAndTrailing).is_empty());
        assert!(diff_with("  \t \n", "\n", WhitespaceMode::LeadingAndTrailing).is_empty());
        assert!(!diff_with("a  b\n", "a b\n", WhitespaceMode::LeadingAndTrailing).is_empty());

        // Whitespace changes: ignores ends and collapses internal runs, keeping token separation
        assert!(diff_with("  a \t b  \n", "a b\n", WhitespaceMode::Changes).is_empty());
        assert!(diff_with("   \n", "\n", WhitespaceMode::Changes).is_empty());
        assert!(!diff_with("a b\n", "ab\n", WhitespaceMode::Changes).is_empty());

        // All whitespace
        assert!(diff_with("  a b  \n", "ab\n", WhitespaceMode::All).is_empty());
    }

    #[test]
    fn three_way_marks_divergent_overlap_and_ignores_convergent() {
        let mid = Rope::from_str("a\nb\nc\nd\n");
        let left = Rope::from_str("A_same\nb\nC_left\nd\n");
        let right = Rope::from_str("A_same\nb\nC_right\nd\n");

        let res = compute_diff(1, &[left, mid, right], vec![1, 1, 1], DiffOptions::default());
        assert_eq!(res.pairs.len(), 2);
        assert!(!res.pairs[0][0].conflict);
        assert!(!res.pairs[1][0].conflict);
        assert!(res.pairs[0][1].conflict);
        assert!(res.pairs[1][1].conflict);
        assert_eq!(count_three_way_conflicts(&res.pairs[0], &res.pairs[1]), 1);
    }

    #[test]
    fn three_way_conflict_count_is_symmetric_and_respects_ignore_whitespace() {
        let mid = Rope::from_str("a\nb\nc\nd\ne\n");
        let wide = Rope::from_str("X\n");
        let split = Rope::from_str("A\nb\nC\nd\nE\n");
        let r1 = compute_diff(1, &[wide.clone(), mid.clone(), split.clone()], vec![1; 3], DiffOptions::default());
        let r2 = compute_diff(2, &[split, mid, wide], vec![1; 3], DiffOptions::default());
        assert_eq!(count_three_way_conflicts(&r1.pairs[0], &r1.pairs[1]), 1);
        assert_eq!(count_three_way_conflicts(&r2.pairs[0], &r2.pairs[1]), 1);

        let base = Rope::from_str("let x = 0;\n");
        let l = Rope::from_str("let x = 1;\n");
        let r = Rope::from_str("let  x=1;\n");
        let ws = compute_diff(
            3,
            &[l, base, r],
            vec![1; 3],
            DiffOptions {
                whitespace_mode: WhitespaceMode::All,
                ..DiffOptions::default()
            },
        );
        assert_eq!(count_three_way_conflicts(&ws.pairs[0], &ws.pairs[1]), 0);
    }

    #[test]
    fn rope_slice_hashing_matches_across_chunk_splits() {
        let long_line = "abcdef0123456789".repeat(200) + "\n";
        let whole = Rope::from_str(&long_line);
        let mut piecemeal = Rope::new();
        for chunk in long_line.as_bytes().chunks(73) {
            let pos = piecemeal.len_chars();
            piecemeal.insert(pos, std::str::from_utf8(chunk).unwrap());
        }
        let chunks = compute_pair_diff(&whole, &piecemeal, &DiffOptions::default());
        assert!(chunks.is_empty());
    }

    #[test]
    fn pair_diff_applies_text_filters_and_blank_line_trimming() {
        let left = Rope::from_str("let x = 1; // old comment\n\nlet y = 2;\n");
        let right = Rope::from_str("let x = 1; // new comment\nlet y = 3;\n");
        let opts = DiffOptions {
            trim_blank_lines: true,
            text_filters: vec![TextFilterRule {
                active: true,
                name: "C++ comment".into(),
                pattern: r"//.*".into(),
            }],
            ..DiffOptions::default()
        };
        let chunks = compute_pair_diff(&left, &right, &opts);
        // Line 0 matches after stripping `//.*`, and the leading blank line on left is trimmed.
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].left, 2..3);
        assert_eq!(chunks[0].right, 1..2);

        // Pure blank-line insertion disappears completely under trim_blank_lines.
        let blank_only = compute_pair_diff(
            &Rope::from_str("a\nb\n"),
            &Rope::from_str("a\n\n\nb\n"),
            &DiffOptions {
                trim_blank_lines: true,
                ..DiffOptions::default()
            },
        );
        assert!(blank_only.is_empty());
    }

    #[test]
    fn inline_diff_highlights_changed_token() {
        let left = Rope::from_str("fn compute(alpha: i32) -> i32\n");
        let right = Rope::from_str("fn compute(beta: i32) -> i32\n");
        let empty_filters = CompiledTextFilters::default();
        let inline =
            compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::None, &empty_filters)
                .unwrap();
        assert_eq!(inline.left_lines[0], vec![11..16]);
        assert_eq!(inline.right_lines[0], vec![11..15]);
    }

    #[test]
    fn inline_diff_respects_whitespace_mode() {
        let left = Rope::from_str("  alpha   beta  \n");
        let right = Rope::from_str("alpha gamma\n");
        let empty = CompiledTextFilters::default();

        let exact =
            compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::None, &empty).unwrap();
        assert!(exact.left_lines[0].iter().any(|r| r.start == 0));

        let trailing =
            compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::Trailing, &empty)
                .unwrap();
        assert!(trailing.left_lines[0].iter().any(|r| r.start == 0));
        assert!(!trailing.left_lines[0].iter().any(|r| r.end == 16));

        let leading =
            compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::Leading, &empty)
                .unwrap();
        assert!(!leading.left_lines[0].iter().any(|r| r.start == 0));
        assert!(leading.left_lines[0].iter().any(|r| r.end == 16));

        let both_ends = compute_inline_diff(
            &left,
            0..1,
            &right,
            0..1,
            WhitespaceMode::LeadingAndTrailing,
            &empty,
        )
        .unwrap();
        assert!(!both_ends.left_lines[0].iter().any(|r| r.start == 0));
        assert!(!both_ends.left_lines[0].iter().any(|r| r.end == 16));
        // Internal run ("   " vs " ") is still highlighted under LeadingAndTrailing.
        assert!(both_ends.left_lines[0].iter().any(|r| r.start == 7));

        let changes =
            compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::Changes, &empty)
                .unwrap();
        assert_eq!(changes.left_lines[0], vec![10..14]);
        assert_eq!(changes.right_lines[0], vec![6..11]);

        let all = compute_inline_diff(
            &Rope::from_str("a + b\n"),
            0..1,
            &Rope::from_str("a+c\n"),
            0..1,
            WhitespaceMode::All,
            &empty,
        )
        .unwrap();
        assert_eq!(all.left_lines[0], vec![4..5]);
        assert_eq!(all.right_lines[0], vec![2..3]);

        // Text filter ignores C++ comments in inline diff too.
        let cpp = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "C++".into(),
            pattern: r"//.*".into(),
        }]);
        let filtered_inline = compute_inline_diff(
            &Rope::from_str("let a = 1; // foo\n"),
            0..1,
            &Rope::from_str("let b = 1; // bar\n"),
            0..1,
            WhitespaceMode::None,
            &cpp,
        )
        .unwrap();
        assert_eq!(filtered_inline.left_lines[0], vec![4..5]);
        assert_eq!(filtered_inline.right_lines[0], vec![4..5]);

        // Whitespace split by a filtered C comment behaves consistently with
        // Leading and Changes whitespace modes.
        let c_comment = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "C comment".into(),
            pattern: r"/\*.*?\*/".into(),
        }]);
        let lead_split = compute_inline_diff(
            &Rope::from_str("  /* c */  foo\n"),
            0..1,
            &Rope::from_str("bar\n"),
            0..1,
            WhitespaceMode::Leading,
            &c_comment,
        )
        .unwrap();
        assert_eq!(lead_split.left_lines[0], vec![11..14]);

        let changes_split = compute_inline_diff(
            &Rope::from_str("a /* c */ b\n"),
            0..1,
            &Rope::from_str("a  d\n"),
            0..1,
            WhitespaceMode::Changes,
            &c_comment,
        )
        .unwrap();
        assert_eq!(changes_split.left_lines[0], vec![10..11]);
        assert_eq!(changes_split.right_lines[0], vec![3..4]);
    }

    #[test]
    fn text_filters_keep_line_alignment_on_crlf_cr_and_eof_without_newline() {
        let cpp = vec![TextFilterRule {
            active: true,
            name: "C++".into(),
            pattern: r"//.*".into(),
        }];
        let opts = DiffOptions {
            text_filters: cpp.clone(),
            ..DiffOptions::default()
        };

        // CRLF: commented line matches uncommented line with identical CRLF EOL.
        let crlf_chunks = compute_pair_diff(
            &Rope::from_str("let x = 1; // comment\r\nlet y = 2;\r\n"),
            &Rope::from_str("let x = 1; \r\nlet y = 2;\r\n"),
            &opts,
        );
        assert!(crlf_chunks.is_empty());

        // Standalone CR: All whitespace filter matches \r but preserves CR line boundaries.
        let all_ws = vec![TextFilterRule {
            active: true,
            name: "All whitespace".into(),
            pattern: r"[ \t\r\f\v]*".into(),
        }];
        let cr_chunks = compute_pair_diff(
            &Rope::from_str("a b\rc d\r"),
            &Rope::from_str("ab\rc x\r"),
            &DiffOptions {
                text_filters: all_ws,
                ..DiffOptions::default()
            },
        );
        assert_eq!(cr_chunks.len(), 1);
        assert_eq!(cr_chunks[0].left, 1..2);
        assert_eq!(cr_chunks[0].right, 1..2);

        // Final line without trailing newline stripped to empty must remain a Replace
        // covering line 1..2 on both sides rather than collapsing into an Insert.
        let eof_chunks = compute_pair_diff(
            &Rope::from_str("a\n// comment"),
            &Rope::from_str("a\nlet x = 1;"),
            &opts,
        );
        assert_eq!(eof_chunks.len(), 1);
        assert_eq!(eof_chunks[0].kind, ChunkKind::Replace);
        assert_eq!(eof_chunks[0].left, 1..2);
        assert_eq!(eof_chunks[0].right, 1..2);
    }

    #[test]
    fn three_way_diff_applies_text_filters_and_trim_blank_lines_to_conflicts() {
        let opts = DiffOptions {
            trim_blank_lines: true,
            text_filters: vec![TextFilterRule {
                active: true,
                name: "C++".into(),
                pattern: r"//.*".into(),
            }],
            ..DiffOptions::default()
        };
        // Left and right converge to the same code once comments are filtered, so
        // the middle hunk must not be flagged as a conflict.
        let convergent = compute_diff(
            1,
            &[
                Rope::from_str("a\nlet x = 2; // left\nb\n"),
                Rope::from_str("a\nlet x = 1;\nb\n"),
                Rope::from_str("a\nlet x = 2; // right\nb\n"),
            ],
            vec![1, 1, 1],
            opts.clone(),
        );
        assert_eq!(count_three_way_conflicts(&convergent.pairs[0], &convergent.pairs[1]), 0);

        // Divergent non-blank changes with extra leading blank line still flag conflict.
        let divergent = compute_diff(
            2,
            &[
                Rope::from_str("a\n\nlet x = 2; // left\nb\n"),
                Rope::from_str("a\nlet x = 1;\nb\n"),
                Rope::from_str("a\nlet x = 3; // right\nb\n"),
            ],
            vec![1, 1, 1],
            opts,
        );
        assert_eq!(count_three_way_conflicts(&divergent.pairs[0], &divergent.pairs[1]), 1);
    }

    #[test]
    fn map_line_interpolates_and_offsets() {
        let chunks = vec![DiffChunk {
            left: 2..4,
            right: 2..6,
            kind: ChunkKind::Replace,
            conflict: false,
            moved: None,
        }];
        assert_eq!(map_line_across_chunks(&chunks, 1.0, true), 1.0);
        assert_eq!(map_line_across_chunks(&chunks, 3.0, true), 4.0);
        assert_eq!(map_line_across_chunks(&chunks, 10.0, true), 12.0);
        assert_eq!(map_line_across_chunks(&chunks, 12.0, false), 10.0);
    }

    #[test]
    fn map_line_interpolates_unequal_pre_and_inter_chunk_gaps_continuously() {
        let chunks = vec![
            DiffChunk {
                left: 2..3,
                right: 1..2,
                kind: ChunkKind::Replace,
                conflict: false,
                moved: None,
            },
            DiffChunk {
                left: 7..8,
                right: 4..5,
                kind: ChunkKind::Replace,
                conflict: false,
                moved: None,
            },
        ];

        assert_eq!(map_line_across_chunks(&chunks, 0.0, true), 0.0);
        assert_eq!(map_line_across_chunks(&chunks, 1.0, true), 0.5);
        assert_eq!(map_line_across_chunks(&chunks, 2.0, true), 1.0);
        assert_eq!(map_line_across_chunks(&chunks, 3.0, true), 2.0);
        assert_eq!(map_line_across_chunks(&chunks, 5.0, true), 3.0);
        assert_eq!(map_line_across_chunks(&chunks, 7.0, true), 4.0);

        let mut prev = -1.0_f32;
        for step in 0..=80 {
            let x = step as f32 * 0.1;
            let y = map_line_across_chunks(&chunks, x, true);
            assert!(y >= prev, "non-monotonic at {x}: {y} < {prev}");
            prev = y;
        }

        let offset_start = vec![DiffChunk {
            left: 0..1,
            right: 3..4,
            kind: ChunkKind::Replace,
            conflict: false,
            moved: None,
        }];
        assert_eq!(map_line_across_chunks(&offset_start, 0.0, true), 3.0);
        assert_eq!(map_line_across_chunks(&offset_start, 0.5, true), 3.5);
    }

    #[test]
    fn diff_worker_reports_disconnect_after_buffered_event_and_respawns_on_request() {
        assert_eq!(panic_payload_message(&"boom"), "boom");
        assert_eq!(panic_payload_message(&String::from("oops")), "oops");
        assert_eq!(panic_payload_message(&42usize), "unknown panic");

        let shared = Arc::new((
            Mutex::new(WorkerState {
                pending: None,
                shutdown: false,
                dead: false,
            }),
            Condvar::new(),
        ));
        let (tx, rx) = mpsc::channel::<DiffWorkerEvent>();
        tx.send(DiffWorkerEvent::Result(DiffResult {
            generation: 1,
            revisions: vec![1, 1],
            options: DiffOptions::default(),
            pairs: vec![Vec::new()],
            three_way_conflict_count: 0,
            elapsed_ms: 0.1,
            text_filter_warning: false,
        }))
        .unwrap();
        drop(tx);
        let mut worker = DiffWorker {
            ctx: egui::Context::default(),
            shared,
            rx: Some(rx),
        };
        // First poll returns the buffered result without swallowing the subsequent disconnect.
        assert!(matches!(
            worker.poll_latest(),
            Some(DiffWorkerEvent::Result(DiffResult { generation: 1, .. }))
        ));
        match worker.poll_latest() {
            Some(DiffWorkerEvent::Failed { generation: None, message }) => {
                assert!(message.contains("terminated"));
            }
            other => panic!("expected Failed on disconnect, got {:?}", other.is_some()),
        }
        assert!(worker.poll_latest().is_none());

        // Subsequent request respawns the worker thread and delivers a real diff result.
        worker.request(
            2,
            vec![Rope::from_str("a\n"), Rope::from_str("b\n")],
            vec![1, 1],
            DiffOptions::default(),
            Duration::ZERO,
        );
        let mut got = None;
        for _ in 0..80 {
            if let Some(ev) = worker.poll_latest() {
                got = Some(ev);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        match got {
            Some(DiffWorkerEvent::Result(res)) => {
                assert_eq!(res.generation, 2);
                assert_eq!(res.pairs.len(), 1);
                assert_eq!(res.pairs[0].len(), 1);
            }
            _ => panic!("expected respawned worker to compute generation 2 diff"),
        }
    }

    #[test]
    fn three_way_conflict_not_hidden_by_trim_blank_lines_on_blank_base() {
        let mid = Rope::from_str("a\n\nb\n");
        let left = Rope::from_str("a\nLEFT();\nb\n");
        let right = Rope::from_str("a\nRIGHT();\n\nb\n");
        let opts = DiffOptions {
            trim_blank_lines: true,
            ..DiffOptions::default()
        };
        let res = compute_diff(1, &[left, mid, right], vec![1, 1, 1], opts);
        assert!(
            res.pairs[0].iter().any(|c| c.conflict),
            "left_mid edit replacing blank base line must conflict with right insertion at the same slot: {:?}",
            res.pairs[0]
        );
        assert!(
            res.pairs[1].iter().any(|c| c.conflict),
            "mid_right insertion at blank base line must conflict with left replacement: {:?}",
            res.pairs[1]
        );
        assert_eq!(res.three_way_conflict_count, 1);

        // Pure blank-only edits on one side must still not create spurious conflicts.
        let mid2 = Rope::from_str("a\n\nb\n");
        let left_blank_only = Rope::from_str("a\n\n\nb\n");
        let right_edit = Rope::from_str("a\nRIGHT();\nb\n");
        let res2 = compute_diff(
            2,
            &[left_blank_only, mid2, right_edit],
            vec![1, 1, 1],
            DiffOptions {
                trim_blank_lines: true,
                ..DiffOptions::default()
            },
        );
        assert!(res2.pairs[0].is_empty());
        assert_eq!(res2.three_way_conflict_count, 0);
    }

    #[test]
    fn compute_inline_diff_respects_multiline_text_filters() {
        let filters = CompiledTextFilters::compile(&[crate::filters::TextFilterRule {
            active: true,
            name: "C block comment".into(),
            pattern: r"(?s)/\*.*?\*/".into(),
        }]);
        let left = Rope::from_str("int x = /* old\ncomment */ 1;\n");
        let right = Rope::from_str("int x = /* new\ntext */ 2;\n");
        let inline = compute_inline_diff(
            &left,
            0..2,
            &right,
            0..2,
            WhitespaceMode::None,
            &filters,
        )
        .expect("inline diff should succeed");
        // Line 0 differs only inside the multi-line filtered block comment.
        assert!(
            inline.left_lines[0].is_empty() && inline.right_lines[0].is_empty(),
            "filtered comment text on line 0 must not be highlighted: {:?}",
            inline
        );
        // Line 1 should highlight only `1` vs `2`, not `comment */` vs `text */`.
        assert_eq!(inline.left_lines[1], vec![11..12]);
        assert_eq!(inline.right_lines[1], vec![8..9]);
    }

    #[test]
    fn line_delta_helpers_handle_text_empty_crlf_binary_and_cancel() {
        assert_eq!(
            compute_bytes_line_delta(b"a\nb\nc\n", b"a\nB1\nB2\nc\n"),
            FileLineDelta::Lines {
                added: 2,
                removed: 1,
            }
        );
        assert_eq!(
            compute_bytes_line_delta(b"same\n", b"same\n"),
            FileLineDelta::Lines {
                added: 0,
                removed: 0,
            }
        );
        assert_eq!(
            compute_bytes_line_delta(b"", b"one\ntwo"),
            FileLineDelta::Lines {
                added: 2,
                removed: 0,
            }
        );
        assert_eq!(
            compute_bytes_line_delta(b"x\r\ny\r\n", b""),
            FileLineDelta::Lines {
                added: 0,
                removed: 2,
            }
        );
        assert_eq!(
            compute_bytes_line_delta(b"a\nb\n", b"a\nb"),
            FileLineDelta::Lines {
                added: 1,
                removed: 1,
            }
        );
        assert_eq!(
            compute_bytes_line_delta(b"ok\n", b"\x00bin"),
            FileLineDelta::Binary
        );

        let dir = tempfile::tempdir().unwrap();
        let left_txt = dir.path().join("left.txt");
        let right_txt = dir.path().join("right.txt");
        let empty_txt = dir.path().join("empty.txt");
        let bin_file = dir.path().join("bin.dat");
        fs::write(&left_txt, "one\ntwo\nthree\n").unwrap();
        fs::write(&right_txt, "one\ntwo_mod\nextra\nthree").unwrap();
        fs::write(&empty_txt, "").unwrap();
        fs::write(&bin_file, b"PNG\x00\x01\x02").unwrap();

        assert_eq!(
            count_single_file_delta(&left_txt, true, true, &|| false),
            Some(FileLineDelta::Lines {
                added: 3,
                removed: 0,
            })
        );
        assert_eq!(
            count_single_file_delta(&right_txt, false, true, &|| false),
            Some(FileLineDelta::Lines {
                added: 0,
                removed: 4,
            })
        );
        assert_eq!(
            count_single_file_delta(&empty_txt, true, true, &|| false),
            Some(FileLineDelta::Lines {
                added: 0,
                removed: 0,
            })
        );
        assert_eq!(
            count_single_file_delta(&bin_file, true, true, &|| false),
            Some(FileLineDelta::Binary)
        );
        assert_eq!(
            count_single_file_delta(dir.path(), true, true, &|| false),
            None
        );
        assert_eq!(
            count_single_file_delta(&left_txt, true, true, &|| true),
            None
        );

        #[cfg(unix)]
        {
            let link = dir.path().join("link_to_dir");
            std::os::unix::fs::symlink(dir.path(), &link).unwrap();
            assert_eq!(
                count_single_file_delta(&link, true, false, &|| false),
                Some(FileLineDelta::Lines {
                    added: 1,
                    removed: 0,
                })
            );
            assert_eq!(
                count_single_file_delta(&link, true, true, &|| false),
                None
            );
        }

        assert_eq!(
            diff_file_pair_delta(&left_txt, &right_txt, &|| false),
            Some(FileLineDelta::Lines {
                added: 3,
                removed: 2,
            })
        );
        assert_eq!(
            diff_file_pair_delta(&left_txt, &bin_file, &|| false),
            Some(FileLineDelta::Binary)
        );
        assert_eq!(
            diff_file_pair_delta(&left_txt, &right_txt, &|| true),
            None
        );
    }

    #[test]
    fn diff_worker_respawns_when_dead_before_poll_and_marks_dead_on_exit() {
        let dead_shared = Arc::new((
            Mutex::new(WorkerState {
                pending: None,
                shutdown: false,
                dead: true,
            }),
            Condvar::new(),
        ));
        let (_tx, rx) = mpsc::channel::<DiffWorkerEvent>();
        let mut worker = DiffWorker {
            ctx: egui::Context::default(),
            shared: dead_shared,
            rx: Some(rx),
        };
        worker.request(
            7,
            vec![Rope::from_str("left\n"), Rope::from_str("right\n")],
            vec![1, 1],
            DiffOptions::default(),
            Duration::ZERO,
        );
        let mut got = None;
        for _ in 0..80 {
            if let Some(ev) = worker.poll_latest() {
                got = Some(ev);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(
            got,
            Some(DiffWorkerEvent::Result(DiffResult { generation: 7, .. }))
        ));

        let shared = Arc::clone(&worker.shared);
        drop(worker);
        for _ in 0..80 {
            if shared.0.lock().unwrap_or_else(|e| e.into_inner()).dead {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(shared.0.lock().unwrap_or_else(|e| e.into_inner()).dead);
    }

    #[test]
    fn is_blank_rope_line_and_collect_stripped_lines_respect_bounds_and_budget() {
        let rope = Rope::from_str("   \t\r\n\u{3000}\nhello\r\nworld");
        assert!(is_blank_rope_line(&rope, 0));
        assert!(is_blank_rope_line(&rope, 1));
        assert!(!is_blank_rope_line(&rope, 2));
        assert!(!is_blank_rope_line(&rope, 99));

        assert!(collect_stripped_lines(&rope, 2..3, 5).is_some());
        assert!(collect_stripped_lines(&rope, 2..3, 4).is_none());
        assert!(collect_stripped_lines(&rope, 2..4, 10).is_some());
        assert!(collect_stripped_lines(&rope, 2..4, 9).is_none());
    }
}
