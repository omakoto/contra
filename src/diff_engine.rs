use std::borrow::Cow;
use std::ops::Range;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use imara_diff::intern::{InternedInput, TokenSource};
use imara_diff::{diff, Algorithm};
use ropey::iter::Lines;
use ropey::{Rope, RopeSlice};
use serde::{Deserialize, Deserializer, Serialize};

use crate::text_buf::{diff_line_count_of_rope, rope_slice_stripped, strip_eol};

const MAX_INLINE_CHUNK_LINES: usize = 64;
const MAX_INLINE_CHUNK_BYTES: usize = 16 * 1024;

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffOptions {
    pub algorithm: DiffAlgorithmChoice,
    pub whitespace_mode: WhitespaceMode,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            algorithm: DiffAlgorithmChoice::Histogram,
            whitespace_mode: WhitespaceMode::None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkKind {
    Insert,
    Delete,
    Replace,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffChunk {
    pub left: Range<usize>,
    pub right: Range<usize>,
    pub kind: ChunkKind,
    pub conflict: bool,
}

#[derive(Clone, Debug)]
pub struct DiffResult {
    pub generation: u64,
    pub revisions: Vec<u64>,
    pub options: DiffOptions,
    pub pairs: Vec<Vec<DiffChunk>>,
    pub elapsed_ms: f32,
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

fn normalize_rope_line(slice: RopeSlice<'_>, mode: WhitespaceMode) -> String {
    match mode {
        WhitespaceMode::None => slice.to_string(),
        WhitespaceMode::Trailing => rope_slice_stripped(slice).trim_end().to_owned(),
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
        WhitespaceMode::LeadingAndTrailing => rope_slice_stripped(slice).trim().to_owned(),
        WhitespaceMode::Changes => {
            let body = rope_slice_stripped(slice);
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
        WhitespaceMode::All => rope_slice_stripped(slice)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect(),
    }
}

pub fn compute_pair_diff(left: &Rope, right: &Rope, options: DiffOptions) -> Vec<DiffChunk> {
    let left_count = diff_line_count_of_rope(left);
    let right_count = diff_line_count_of_rope(right);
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

pub fn compute_diff(
    generation: u64,
    ropes: &[Rope],
    revisions: Vec<u64>,
    options: DiffOptions,
) -> DiffResult {
    let started = Instant::now();
    let pairs = if ropes.len() == 3 {
        let (mut left_mid, mut mid_right) = rayon::join(
            || compute_pair_diff(&ropes[0], &ropes[1], options),
            || compute_pair_diff(&ropes[1], &ropes[2], options),
        );
        mark_three_way_conflicts(
            &ropes[0],
            &ropes[2],
            &mut left_mid,
            &mut mid_right,
            options.whitespace_mode,
        );
        vec![left_mid, mid_right]
    } else {
        ropes
            .windows(2)
            .map(|w| compute_pair_diff(&w[0], &w[1], options))
            .collect()
    };
    DiffResult {
        generation,
        revisions,
        options,
        pairs,
        elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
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
/// interpolation inside diff hunks and exact offsets across matching blocks.
pub fn map_line_across_chunks(chunks: &[DiffChunk], line: f32, forward: bool) -> f32 {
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
    }
    if idx == 0 {
        return line.max(0.0);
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
pub fn compute_inline_diff(
    left: &Rope,
    left_range: Range<usize>,
    right: &Rope,
    right_range: Range<usize>,
    whitespace_mode: WhitespaceMode,
) -> Option<InlineDiff> {
    if left_range.is_empty()
        || right_range.is_empty()
        || left_range.len() > MAX_INLINE_CHUNK_LINES
        || right_range.len() > MAX_INLINE_CHUNK_LINES
    {
        return None;
    }

    let left_strs = collect_stripped_lines(left, left_range.clone(), MAX_INLINE_CHUNK_BYTES)?;
    let left_bytes: usize = left_strs.iter().map(|s| s.len()).sum();
    let right_strs = collect_stripped_lines(
        right,
        right_range.clone(),
        MAX_INLINE_CHUNK_BYTES.saturating_sub(left_bytes),
    )?;

    let left_tokens = tokenize_lines(&left_strs, whitespace_mode);
    let right_tokens = tokenize_lines(&right_strs, whitespace_mode);
    let input = InternedInput::new(SliceTokens(&left_tokens), SliceTokens(&right_tokens));

    let mut result = InlineDiff {
        left_lines: vec![Vec::new(); left_range.len()],
        right_lines: vec![Vec::new(); right_range.len()],
    };
    diff(Algorithm::Histogram, &input, |before: Range<u32>, after: Range<u32>| {
        record_token_spans(&left_tokens[before.start as usize..before.end as usize], &mut result.left_lines);
        record_token_spans(&right_tokens[after.start as usize..after.end as usize], &mut result.right_lines);
    });
    Some(result)
}

fn collect_stripped_lines(rope: &Rope, range: Range<usize>, budget: usize) -> Option<Vec<Cow<'_, str>>> {
    let mut out = Vec::with_capacity(range.len());
    let mut used = 0usize;
    for line_idx in range {
        if line_idx >= rope.len_lines() {
            out.push(Cow::Borrowed(""));
            continue;
        }
        let stripped = rope_slice_stripped(rope.line(line_idx));
        used += stripped.len();
        if used > budget {
            return None;
        }
        out.push(stripped);
    }
    Some(out)
}

fn tokenize_lines<'a>(lines: &'a [Cow<'a, str>], whitespace_mode: WhitespaceMode) -> Vec<InlineToken<'a>> {
    let mut tokens = Vec::new();
    for (line_offset, line) in lines.iter().enumerate() {
        let s = line.as_ref();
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
            let text = if is_ws {
                let at_start = start == 0;
                let at_end = end == s.len();
                match whitespace_mode {
                    WhitespaceMode::None => &s[start..end],
                    WhitespaceMode::Trailing if at_end => continue,
                    WhitespaceMode::Trailing => &s[start..end],
                    WhitespaceMode::Leading if at_start => continue,
                    WhitespaceMode::Leading => &s[start..end],
                    WhitespaceMode::LeadingAndTrailing if at_start || at_end => continue,
                    WhitespaceMode::LeadingAndTrailing => &s[start..end],
                    WhitespaceMode::Changes if at_start || at_end => continue,
                    WhitespaceMode::Changes => " ",
                    WhitespaceMode::All => continue,
                }
            } else {
                &s[start..end]
            };
            tokens.push(InlineToken {
                line_offset: Some(line_offset),
                bytes: start..end,
                text,
            });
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
}

/// Coalescing background diff thread where each new request supersedes any
/// unstarted snapshot.
pub struct DiffWorker {
    shared: Arc<(Mutex<WorkerState>, Condvar)>,
    rx: Receiver<DiffResult>,
}

impl DiffWorker {
    pub fn new(ctx: egui::Context) -> Self {
        let shared = Arc::new((
            Mutex::new(WorkerState {
                pending: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let (tx, rx) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("meldrs-diff".into())
            .spawn(move || worker_loop(worker_shared, tx, ctx))
            .expect("failed to spawn diff worker thread");
        Self { shared, rx }
    }

    pub fn request(
        &self,
        generation: u64,
        ropes: Vec<Rope>,
        revisions: Vec<u64>,
        options: DiffOptions,
        debounce: Duration,
    ) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap();
        state.pending = Some(DiffRequest {
            generation,
            ropes,
            revisions,
            options,
            run_at: Instant::now() + debounce,
        });
        cvar.notify_one();
    }

    pub fn poll_latest(&self) -> Option<DiffResult> {
        let mut latest = None;
        while let Ok(res) = self.rx.try_recv() {
            latest = Some(res);
        }
        latest
    }
}

impl Drop for DiffWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap();
        state.shutdown = true;
        state.pending = None;
        cvar.notify_one();
    }
}

fn worker_loop(
    shared: Arc<(Mutex<WorkerState>, Condvar)>,
    tx: Sender<DiffResult>,
    ctx: egui::Context,
) {
    let (lock, cvar) = &*shared;
    loop {
        let req = {
            let mut state = lock.lock().unwrap();
            loop {
                if state.shutdown {
                    return;
                }
                match &state.pending {
                    None => state = cvar.wait(state).unwrap(),
                    Some(req) => {
                        let now = Instant::now();
                        if req.run_at <= now {
                            break state.pending.take().unwrap();
                        }
                        let wait_dur = req.run_at.saturating_duration_since(now);
                        let (guard, _) = cvar.wait_timeout(state, wait_dur).unwrap();
                        state = guard;
                    }
                }
            }
        };
        let result = compute_diff(req.generation, &req.ropes, req.revisions, req.options);
        if tx.send(result).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_diff_handles_exact_and_ignore_whitespace() {
        let left = Rope::from_str("let x = 1;\nlet y = 2;\n");
        let right = Rope::from_str("let   x=1;\nlet y = 3;\n");

        let exact = compute_pair_diff(&left, &right, DiffOptions::default());
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].left, 0..2);
        assert_eq!(exact[0].right, 0..2);

        let ignore_ws = compute_pair_diff(
            &left,
            &right,
            DiffOptions {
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
                DiffOptions {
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
        let chunks = compute_pair_diff(&whole, &piecemeal, DiffOptions::default());
        assert!(chunks.is_empty());
    }

    #[test]
    fn inline_diff_highlights_changed_token() {
        let left = Rope::from_str("fn compute(alpha: i32) -> i32\n");
        let right = Rope::from_str("fn compute(beta: i32) -> i32\n");
        let inline = compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::None).unwrap();
        assert_eq!(inline.left_lines[0], vec![11..16]);
        assert_eq!(inline.right_lines[0], vec![11..15]);
    }

    #[test]
    fn inline_diff_respects_whitespace_mode() {
        let left = Rope::from_str("  alpha   beta  \n");
        let right = Rope::from_str("alpha gamma\n");

        let exact = compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::None).unwrap();
        assert!(exact.left_lines[0].iter().any(|r| r.start == 0));

        let trailing = compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::Trailing).unwrap();
        assert!(trailing.left_lines[0].iter().any(|r| r.start == 0));
        assert!(!trailing.left_lines[0].iter().any(|r| r.end == 16));

        let leading = compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::Leading).unwrap();
        assert!(!leading.left_lines[0].iter().any(|r| r.start == 0));
        assert!(leading.left_lines[0].iter().any(|r| r.end == 16));

        let both_ends =
            compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::LeadingAndTrailing)
                .unwrap();
        assert!(!both_ends.left_lines[0].iter().any(|r| r.start == 0));
        assert!(!both_ends.left_lines[0].iter().any(|r| r.end == 16));
        // Internal run ("   " vs " ") is still highlighted under LeadingAndTrailing.
        assert!(both_ends.left_lines[0].iter().any(|r| r.start == 7));

        let changes = compute_inline_diff(&left, 0..1, &right, 0..1, WhitespaceMode::Changes).unwrap();
        assert_eq!(changes.left_lines[0], vec![10..14]);
        assert_eq!(changes.right_lines[0], vec![6..11]);

        let all = compute_inline_diff(
            &Rope::from_str("a + b\n"),
            0..1,
            &Rope::from_str("a+c\n"),
            0..1,
            WhitespaceMode::All,
        )
        .unwrap();
        assert_eq!(all.left_lines[0], vec![4..5]);
        assert_eq!(all.right_lines[0], vec![2..3]);
    }

    #[test]
    fn map_line_interpolates_and_offsets() {
        let chunks = vec![DiffChunk {
            left: 2..4,
            right: 2..6,
            kind: ChunkKind::Replace,
            conflict: false,
        }];
        assert_eq!(map_line_across_chunks(&chunks, 1.0, true), 1.0);
        assert_eq!(map_line_across_chunks(&chunks, 3.0, true), 4.0);
        assert_eq!(map_line_across_chunks(&chunks, 10.0, true), 12.0);
        assert_eq!(map_line_across_chunks(&chunks, 12.0, false), 10.0);
    }
}
