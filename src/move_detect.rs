use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ops::Range;

use ropey::Rope;

use crate::diff_engine::{
    normalize_line_body, ChunkKind, ChunkMoveInfo, DiffChunk, MoveDetectionMode, WhitespaceMode,
};
use crate::text_buf::rope_slice_stripped;

const MAX_MOVE_ANALYZE_LINES: usize = 30_000;
const MAX_MOVE_ANALYZE_BYTES: usize = 2 * 1024 * 1024;
const MAX_FUZZY_LINE_BYTES: usize = 2048;
const MAX_TOKEN_OCCURRENCES: usize = 64;
const MAX_EXACT_CANDIDATES: usize = 50_000;
const MIN_EXACT_ALNUM: usize = 20;
const MIN_EXACT_MULTILINE_LINES: usize = 3;
const MIN_EXACT_MULTILINE_ALNUM: usize = 12;

const MAX_COALESCE_GAP_LINES: usize = 8;
const MAX_EDGE_EXTEND_LINES: usize = 8;
const MIN_FUZZY_NON_BLANK_LINES: usize = 2;
const MIN_FUZZY_ALNUM: usize = 24;
const MIN_FUZZY_LINE_SIM: f32 = 0.55;
const MIN_FUZZY_BLOCK_SIM: f32 = 0.65;
const MIN_FUZZY_LINE_COVERAGE: f32 = 0.60;
const MAX_FUZZY_RARE_OCCURRENCES: usize = 32;
const MAX_FUZZY_CANDIDATES_PER_SEG: usize = 8;
const MAX_DP_CELLS: usize = 40_000;
const MAX_TOTAL_DP_CELLS: usize = 2_000_000;
const FUZZY_BAND_HALF_WIDTH: usize = 32;

/// Returns the effective whitespace comparison mode used when matching moved blocks
/// or rendering inline diffs for moved-and-edited blocks.
pub const fn move_effective_whitespace_mode(
    whitespace_mode: WhitespaceMode,
    ignore_indent: bool,
) -> WhitespaceMode {
    if !ignore_indent {
        return whitespace_mode;
    }
    match whitespace_mode {
        WhitespaceMode::None => WhitespaceMode::Leading,
        WhitespaceMode::Trailing => WhitespaceMode::LeadingAndTrailing,
        other => other,
    }
}

#[derive(Clone, Copy)]
struct LineMeta {
    token_id: u32,
    alnum: usize,
    is_blank: bool,
}

#[derive(Clone, Debug)]
struct MatchedBlock {
    ci: usize,
    l_rel: Range<usize>,
    cj: usize,
    r_rel: Range<usize>,
    edited: bool,
}

#[derive(Clone, Eq, PartialEq)]
struct ExactCandidate {
    alnum: usize,
    non_blank: usize,
    distance: usize,
    abs_l_start: usize,
    abs_r_start: usize,
    ci: usize,
    l_rel: Range<usize>,
    cj: usize,
    r_rel: Range<usize>,
}

impl Ord for ExactCandidate {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            self.alnum,
            self.non_blank,
            Reverse(self.distance),
            Reverse(self.abs_l_start),
            Reverse(self.abs_r_start),
            Reverse(self.ci),
            Reverse(self.cj),
            Reverse(self.l_rel.start),
            Reverse(self.l_rel.end),
            Reverse(self.r_rel.start),
            Reverse(self.r_rel.end),
        )
            .cmp(&(
                other.alnum,
                other.non_blank,
                Reverse(other.distance),
                Reverse(other.abs_l_start),
                Reverse(other.abs_r_start),
                Reverse(other.ci),
                Reverse(other.cj),
                Reverse(other.l_rel.start),
                Reverse(other.l_rel.end),
                Reverse(other.r_rel.start),
                Reverse(other.r_rel.end),
            ))
    }
}

impl PartialOrd for ExactCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Eq, PartialEq)]
struct FuzzyCandidate {
    matched_alnum: usize,
    sim_millis: u32,
    distance: usize,
    abs_l_start: usize,
    abs_r_start: usize,
    ci: usize,
    l_rel: Range<usize>,
    cj: usize,
    r_rel: Range<usize>,
}

impl Ord for FuzzyCandidate {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            self.matched_alnum,
            self.sim_millis,
            Reverse(self.distance),
            Reverse(self.abs_l_start),
            Reverse(self.abs_r_start),
            Reverse(self.ci),
            Reverse(self.cj),
            Reverse(self.l_rel.start),
            Reverse(self.l_rel.end),
            Reverse(self.r_rel.start),
            Reverse(self.r_rel.end),
        )
            .cmp(&(
                other.matched_alnum,
                other.sim_millis,
                Reverse(other.distance),
                Reverse(other.abs_l_start),
                Reverse(other.abs_r_start),
                Reverse(other.ci),
                Reverse(other.cj),
                Reverse(other.l_rel.start),
                Reverse(other.l_rel.end),
                Reverse(other.r_rel.start),
                Reverse(other.r_rel.end),
            ))
    }
}

impl PartialOrd for FuzzyCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct ChunkSideLines {
    lines: Vec<LineMeta>,
    used: Vec<bool>,
}

struct FuzzyLineTokens {
    /// Sorted token IDs for O(m+n) multiset Dice similarity.
    sorted_tokens: Vec<u32>,
    /// Unique alphanumeric word token IDs (len >= 3) for candidate indexing.
    rare_words: Vec<u32>,
}

struct UnusedSeg {
    chunk_idx: usize,
    rel: Range<usize>,
}

struct FuzzyDpResult {
    l_rel: Range<usize>,
    r_rel: Range<usize>,
    aligned_pairs: Vec<(usize, usize)>,
}

#[derive(Default)]
struct FuzzyDpScratch {
    scores: Vec<f32>,
    trace: Vec<u8>,
}

impl FuzzyDpScratch {
    fn reset(&mut self, total_cells: usize) {
        self.scores.clear();
        self.scores.resize(total_cells, 0.0);
        self.trace.clear();
        self.trace.resize(total_cells, 0);
    }
}

/// Incremental two-sided token multiset backed by a sparse-reset table so
/// adjacent-block coalescing computes exact Dice similarity in O(added tokens).
#[derive(Default)]
struct TokenMultiset {
    counts: Vec<(u32, u32)>,
    dirty: Vec<u32>,
    shared: usize,
    len_a: usize,
    len_b: usize,
}

impl TokenMultiset {
    fn ensure_vocab(&mut self, vocab_size: usize) {
        if self.counts.len() < vocab_size {
            self.counts.resize(vocab_size, (0, 0));
        }
    }

    fn clear(&mut self) {
        for id in self.dirty.drain(..) {
            self.counts[id as usize] = (0, 0);
        }
        self.shared = 0;
        self.len_a = 0;
        self.len_b = 0;
    }

    fn add_lines(&mut self, toks: &[FuzzyLineTokens], range: Range<usize>, left: bool) {
        for line in &toks[range] {
            for &id in &line.sorted_tokens {
                let entry = &mut self.counts[id as usize];
                if entry.0 == 0 && entry.1 == 0 {
                    self.dirty.push(id);
                }
                if left {
                    if entry.0 < entry.1 {
                        self.shared += 1;
                    }
                    entry.0 += 1;
                    self.len_a += 1;
                } else {
                    if entry.1 < entry.0 {
                        self.shared += 1;
                    }
                    entry.1 += 1;
                    self.len_b += 1;
                }
            }
        }
    }

    fn dice(&self) -> f32 {
        if self.len_a == 0 || self.len_b == 0 {
            return 0.0;
        }
        (2.0 * self.shared as f32) / (self.len_a + self.len_b) as f32
    }
}

/// Detects moved blocks across `chunks`, splitting partially moved chunks and
/// linking each moved source (`Delete`) chunk with its counterpart destination
/// (`Insert`) chunk while preserving chunk ordering and non-overlap invariants.
pub fn detect_moves(
    left: &Rope,
    right: &Rope,
    chunks: Vec<DiffChunk>,
    mode: MoveDetectionMode,
    whitespace_mode: WhitespaceMode,
) -> Vec<DiffChunk> {
    if mode == MoveDetectionMode::Off || chunks.len() < 2 {
        return chunks;
    }

    let total_changed_lines: usize = chunks.iter().map(|c| c.left.len() + c.right.len()).sum();
    if total_changed_lines == 0 || total_changed_lines > MAX_MOVE_ANALYZE_LINES {
        return chunks;
    }
    if changed_bytes_exceed_cap(left, right, &chunks, MAX_MOVE_ANALYZE_BYTES) {
        return chunks;
    }

    let ignore_indent = matches!(
        mode,
        MoveDetectionMode::ExactIgnoreIndent | MoveDetectionMode::Fuzzy
    );
    let effective_ws = move_effective_whitespace_mode(whitespace_mode, ignore_indent);

    let mut interner: HashMap<String, u32> = HashMap::new();
    let mut left_sides: Vec<ChunkSideLines> = Vec::with_capacity(chunks.len());
    let mut right_sides: Vec<ChunkSideLines> = Vec::with_capacity(chunks.len());

    for chunk in &chunks {
        left_sides.push(build_side_lines(
            left,
            chunk.left.clone(),
            effective_ws,
            &mut interner,
        ));
        right_sides.push(build_side_lines(
            right,
            chunk.right.clone(),
            effective_ws,
            &mut interner,
        ));
    }

    let mut matches = find_exact_matches(&chunks, &mut left_sides, &mut right_sides);

    if mode == MoveDetectionMode::Fuzzy {
        let mut word_interner: HashMap<String, u32> = HashMap::new();
        let left_toks = build_fuzzy_tokens(left, &chunks, true, &mut word_interner);
        let right_toks = build_fuzzy_tokens(right, &chunks, false, &mut word_interner);

        coalesce_adjacent_matches(
            &mut matches,
            &mut left_sides,
            &mut right_sides,
            &left_toks,
            &right_toks,
            word_interner.len(),
        );
        extend_match_edges(
            &mut matches,
            &mut left_sides,
            &mut right_sides,
            &left_toks,
            &right_toks,
        );
        find_fuzzy_matches(
            &chunks,
            &mut left_sides,
            &mut right_sides,
            &left_toks,
            &right_toks,
            &mut matches,
        );
    }

    if matches.is_empty() {
        return chunks;
    }

    apply_moves_to_chunks(chunks, matches)
}

fn changed_bytes_exceed_cap(
    left: &Rope,
    right: &Rope,
    chunks: &[DiffChunk],
    cap: usize,
) -> bool {
    let mut total = 0usize;
    for chunk in chunks {
        for line_idx in chunk.left.clone() {
            if line_idx < left.len_lines() {
                total = total.saturating_add(left.line(line_idx).len_bytes());
                if total > cap {
                    return true;
                }
            }
        }
        for line_idx in chunk.right.clone() {
            if line_idx < right.len_lines() {
                total = total.saturating_add(right.line(line_idx).len_bytes());
                if total > cap {
                    return true;
                }
            }
        }
    }
    false
}

fn build_side_lines(
    rope: &Rope,
    range: Range<usize>,
    ws: WhitespaceMode,
    interner: &mut HashMap<String, u32>,
) -> ChunkSideLines {
    let len = range.len();
    let mut lines = Vec::with_capacity(len);
    for line_idx in range {
        let meta = if line_idx < rope.len_lines() {
            let body = rope_slice_stripped(rope.line(line_idx));
            let is_blank = body.trim().is_empty();
            let alnum = body.chars().filter(|c| c.is_alphanumeric()).count();
            let norm = normalize_line_body(&body, ws);
            let next_id = interner.len() as u32;
            let token_id = *interner.entry(norm).or_insert(next_id);
            LineMeta {
                token_id,
                alnum,
                is_blank,
            }
        } else {
            let next_id = interner.len() as u32;
            let token_id = *interner.entry(String::new()).or_insert(next_id);
            LineMeta {
                token_id,
                alnum: 0,
                is_blank: true,
            }
        };
        lines.push(meta);
    }
    ChunkSideLines {
        lines,
        used: vec![false; len],
    }
}

fn meets_exact_threshold(non_blank: usize, alnum: usize) -> bool {
    non_blank >= 1
        && (alnum >= MIN_EXACT_ALNUM
            || (non_blank >= MIN_EXACT_MULTILINE_LINES && alnum >= MIN_EXACT_MULTILINE_ALNUM))
}

fn range_stats(lines: &[LineMeta], range: Range<usize>) -> (usize, usize) {
    let mut non_blank = 0usize;
    let mut alnum = 0usize;
    for meta in &lines[range] {
        if !meta.is_blank {
            non_blank += 1;
        }
        alnum += meta.alnum;
    }
    (non_blank, alnum)
}

fn trim_blank_edges_pair(
    l_lines: &[LineMeta],
    r_lines: &[LineMeta],
    mut l_start: usize,
    mut r_start: usize,
    mut len: usize,
) -> (usize, usize, usize) {
    while len > 0 && (l_lines[l_start].is_blank || r_lines[r_start].is_blank) {
        l_start += 1;
        r_start += 1;
        len -= 1;
    }
    while len > 0 && (l_lines[l_start + len - 1].is_blank || r_lines[r_start + len - 1].is_blank) {
        len -= 1;
    }
    (l_start, r_start, len)
}

/// Walks backward along the matching diagonal from `(lo, ro)`. Returns `None`
/// if an earlier matching non-blank line was eligible to seed this run (so each
/// maximal run is seeded once), or `Some((start_l, start_r))` at the beginning
/// of the maximal matching run including any high-frequency or blank prefix.
fn find_unseeded_run_start(
    l_lines: &[LineMeta],
    r_lines: &[LineMeta],
    right_index: &HashMap<u32, Vec<(usize, usize)>>,
    mut lo: usize,
    mut ro: usize,
) -> Option<(usize, usize)> {
    while lo > 0 && ro > 0 && l_lines[lo - 1].token_id == r_lines[ro - 1].token_id {
        lo -= 1;
        ro -= 1;
        if !l_lines[lo].is_blank
            && right_index
                .get(&l_lines[lo].token_id)
                .is_some_and(|occ| occ.len() <= MAX_TOKEN_OCCURRENCES)
        {
            return None;
        }
    }
    Some((lo, ro))
}

#[allow(clippy::too_many_arguments)]
fn build_exact_candidate(
    chunks: &[DiffChunk],
    l_lines: &[LineMeta],
    r_lines: &[LineMeta],
    ci: usize,
    cj: usize,
    l_start: usize,
    r_start: usize,
    len: usize,
) -> Option<ExactCandidate> {
    let (tl, tr, tlen) = trim_blank_edges_pair(l_lines, r_lines, l_start, r_start, len);
    if tlen == 0 {
        return None;
    }
    let (non_blank, alnum) = range_stats(l_lines, tl..tl + tlen);
    if !meets_exact_threshold(non_blank, alnum) {
        return None;
    }
    let abs_l_start = chunks[ci].left.start + tl;
    let abs_r_start = chunks[cj].right.start + tr;
    Some(ExactCandidate {
        alnum,
        non_blank,
        distance: abs_l_start.abs_diff(abs_r_start),
        abs_l_start,
        abs_r_start,
        ci,
        l_rel: tl..tl + tlen,
        cj,
        r_rel: tr..tr + tlen,
    })
}

fn find_exact_matches(
    chunks: &[DiffChunk],
    left_sides: &mut [ChunkSideLines],
    right_sides: &mut [ChunkSideLines],
) -> Vec<MatchedBlock> {
    let mut right_index: HashMap<u32, Vec<(usize, usize)>> = HashMap::new();
    for (cj, side) in right_sides.iter().enumerate() {
        for (ro, meta) in side.lines.iter().enumerate() {
            if meta.is_blank {
                continue;
            }
            let entry = right_index.entry(meta.token_id).or_default();
            if entry.len() <= MAX_TOKEN_OCCURRENCES {
                entry.push((cj, ro));
            }
        }
    }

    let mut heap: BinaryHeap<ExactCandidate> = BinaryHeap::new();
    'collect: for (ci, l_side) in left_sides.iter().enumerate() {
        let l_lines = &l_side.lines;
        let l_len = l_lines.len();
        for (lo, meta) in l_lines.iter().enumerate() {
            if meta.is_blank {
                continue;
            }
            let Some(occ) = right_index.get(&meta.token_id) else {
                continue;
            };
            if occ.len() > MAX_TOKEN_OCCURRENCES {
                continue;
            }
            for &(cj, ro) in occ {
                // Only match across distinct chunks so in-place edits/re-indents
                // inside a single Replace hunk are never reported as self-moves.
                if cj == ci {
                    continue;
                }
                let r_lines = &right_sides[cj].lines;
                let Some((start_l, start_r)) =
                    find_unseeded_run_start(l_lines, r_lines, &right_index, lo, ro)
                else {
                    continue;
                };
                let max_len = (l_len - start_l).min(r_lines.len() - start_r);
                let mut len = (lo - start_l) + 1;
                while len < max_len
                    && l_lines[start_l + len].token_id == r_lines[start_r + len].token_id
                {
                    len += 1;
                }
                if let Some(cand) =
                    build_exact_candidate(chunks, l_lines, r_lines, ci, cj, start_l, start_r, len)
                {
                    heap.push(cand);
                    if heap.len() >= MAX_EXACT_CANDIDATES {
                        break 'collect;
                    }
                }
            }
        }
    }

    let mut accepted = Vec::new();
    while let Some(cand) = heap.pop() {
        let len = cand.l_rel.len();
        let all_free = (0..len).all(|k| {
            !left_sides[cand.ci].used[cand.l_rel.start + k]
                && !right_sides[cand.cj].used[cand.r_rel.start + k]
        });
        if all_free {
            for k in 0..len {
                left_sides[cand.ci].used[cand.l_rel.start + k] = true;
                right_sides[cand.cj].used[cand.r_rel.start + k] = true;
            }
            accepted.push(MatchedBlock {
                ci: cand.ci,
                l_rel: cand.l_rel,
                cj: cand.cj,
                r_rel: cand.r_rel,
                edited: false,
            });
            continue;
        }

        // Split partially overlapped candidates into maximal unused sub-runs and
        // re-enqueue them so larger untouched candidates still win priority.
        let mut k = 0;
        while k < len {
            while k < len
                && (left_sides[cand.ci].used[cand.l_rel.start + k]
                    || right_sides[cand.cj].used[cand.r_rel.start + k])
            {
                k += 1;
            }
            let sub_start = k;
            while k < len
                && !left_sides[cand.ci].used[cand.l_rel.start + k]
                && !right_sides[cand.cj].used[cand.r_rel.start + k]
            {
                k += 1;
            }
            let sub_len = k - sub_start;
            if sub_len == 0 {
                continue;
            }
            if let Some(sub_cand) = build_exact_candidate(
                chunks,
                &left_sides[cand.ci].lines,
                &right_sides[cand.cj].lines,
                cand.ci,
                cand.cj,
                cand.l_rel.start + sub_start,
                cand.r_rel.start + sub_start,
                sub_len,
            ) {
                heap.push(sub_cand);
            }
        }
    }

    accepted
}

fn build_fuzzy_tokens(
    rope: &Rope,
    chunks: &[DiffChunk],
    left_side: bool,
    interner: &mut HashMap<String, u32>,
) -> Vec<Vec<FuzzyLineTokens>> {
    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let range = chunk.side(left_side);
        let mut chunk_toks = Vec::with_capacity(range.len());
        for line_idx in range.clone() {
            if line_idx < rope.len_lines() {
                let slice = rope.line(line_idx);
                if slice.len_bytes() <= MAX_FUZZY_LINE_BYTES {
                    let body = rope_slice_stripped(slice);
                    chunk_toks.push(tokenize_line_fuzzy(&body, interner));
                    continue;
                }
            }
            chunk_toks.push(FuzzyLineTokens {
                sorted_tokens: Vec::new(),
                rare_words: Vec::new(),
            });
        }
        out.push(chunk_toks);
    }
    out
}

fn tokenize_line_fuzzy(body: &str, interner: &mut HashMap<String, u32>) -> FuzzyLineTokens {
    let mut sorted_tokens = Vec::new();
    let mut rare_words = Vec::new();
    let mut iter = body.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        if ch.is_whitespace() {
            continue;
        }
        let mut end = start + ch.len_utf8();
        let is_word = ch.is_alphanumeric() || ch == '_';
        if is_word {
            while let Some(&(next_i, next_ch)) = iter.peek() {
                if next_ch.is_alphanumeric() || next_ch == '_' {
                    end = next_i + next_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
        }
        let tok_str = &body[start..end];
        let id = if let Some(&existing) = interner.get(tok_str) {
            existing
        } else {
            let next = interner.len() as u32;
            interner.insert(tok_str.to_owned(), next);
            next
        };
        sorted_tokens.push(id);
        if is_word && tok_str.len() >= 3 {
            rare_words.push(id);
        }
    }
    sorted_tokens.sort_unstable();
    rare_words.sort_unstable();
    rare_words.dedup();
    FuzzyLineTokens {
        sorted_tokens,
        rare_words,
    }
}

fn sorted_dice_similarity(a: &[u32], b: &[u32]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut i = 0;
    let mut j = 0;
    let mut shared = 0usize;
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                shared += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    (2.0 * shared as f32) / (a.len() + b.len()) as f32
}

fn block_token_similarity(
    l_toks: &[FuzzyLineTokens],
    l_rel: Range<usize>,
    r_toks: &[FuzzyLineTokens],
    r_rel: Range<usize>,
) -> f32 {
    let mut a: Vec<u32> = Vec::new();
    for t in &l_toks[l_rel] {
        a.extend_from_slice(&t.sorted_tokens);
    }
    let mut b: Vec<u32> = Vec::new();
    for t in &r_toks[r_rel] {
        b.extend_from_slice(&t.sorted_tokens);
    }
    a.sort_unstable();
    b.sort_unstable();
    sorted_dice_similarity(&a, &b)
}

/// Coalesces adjacent exact runs in the same `(ci, cj)` pair separated by a small
/// edited gap so a moved function with a mid-body edit stays a single moved block.
fn coalesce_adjacent_matches(
    matches: &mut Vec<MatchedBlock>,
    left_sides: &mut [ChunkSideLines],
    right_sides: &mut [ChunkSideLines],
    left_toks: &[Vec<FuzzyLineTokens>],
    right_toks: &[Vec<FuzzyLineTokens>],
    vocab_size: usize,
) {
    matches.sort_by_key(|m| (m.ci, m.cj, m.l_rel.start, m.r_rel.start));
    let mut merged: Vec<MatchedBlock> = Vec::with_capacity(matches.len());
    let mut multiset = TokenMultiset::default();
    let mut multiset_valid = false;
    for m in matches.drain(..) {
        if let Some(prev) = merged.last_mut() {
            if prev.ci == m.ci
                && prev.cj == m.cj
                && prev.l_rel.end <= m.l_rel.start
                && prev.r_rel.end <= m.r_rel.start
            {
                let gap_l = prev.l_rel.end..m.l_rel.start;
                let gap_r = prev.r_rel.end..m.r_rel.start;
                if gap_l.len() <= MAX_COALESCE_GAP_LINES
                    && gap_r.len() <= MAX_COALESCE_GAP_LINES
                    && left_sides[m.ci].used[gap_l.clone()].iter().all(|&u| !u)
                    && right_sides[m.cj].used[gap_r.clone()].iter().all(|&u| !u)
                {
                    if !multiset_valid {
                        multiset.ensure_vocab(vocab_size);
                        multiset.clear();
                        multiset.add_lines(&left_toks[prev.ci], prev.l_rel.clone(), true);
                        multiset.add_lines(&right_toks[prev.cj], prev.r_rel.clone(), false);
                        multiset_valid = true;
                    }
                    multiset.add_lines(&left_toks[m.ci], prev.l_rel.end..m.l_rel.end, true);
                    multiset.add_lines(&right_toks[m.cj], prev.r_rel.end..m.r_rel.end, false);
                    if multiset.dice() >= MIN_FUZZY_BLOCK_SIM {
                        for u in &mut left_sides[m.ci].used[gap_l] {
                            *u = true;
                        }
                        for u in &mut right_sides[m.cj].used[gap_r] {
                            *u = true;
                        }
                        prev.l_rel.end = m.l_rel.end;
                        prev.r_rel.end = m.r_rel.end;
                        prev.edited = true;
                        continue;
                    }
                }
            }
        }
        // `m` becomes the new tail block, so invalidate the cached counts; any
        // prior `prev` and rejected gap/candidate tokens are cleared sparsely
        // before loading `m` if the next block is eligible to merge.
        multiset_valid = false;
        merged.push(m);
    }
    *matches = merged;
}

/// Extends match heads and tails into adjacent edited lines (e.g. a renamed
/// function signature or a changed final return identifier before a closing brace).
fn extend_match_edges(
    matches: &mut [MatchedBlock],
    left_sides: &mut [ChunkSideLines],
    right_sides: &mut [ChunkSideLines],
    left_toks: &[Vec<FuzzyLineTokens>],
    right_toks: &[Vec<FuzzyLineTokens>],
) {
    for m in matches {
        extend_match_edge(m, left_sides, right_sides, left_toks, right_toks, true);
        extend_match_edge(m, left_sides, right_sides, left_toks, right_toks, false);
    }
}

fn extend_match_edge(
    m: &mut MatchedBlock,
    left_sides: &mut [ChunkSideLines],
    right_sides: &mut [ChunkSideLines],
    left_toks: &[Vec<FuzzyLineTokens>],
    right_toks: &[Vec<FuzzyLineTokens>],
    backward: bool,
) {
    let l_limit = left_sides[m.ci].lines.len();
    let r_limit = right_sides[m.cj].lines.len();
    let mut steps = 0usize;

    while steps < MAX_EDGE_EXTEND_LINES {
        let (nl, nr) = if backward {
            if m.l_rel.start == 0 || m.r_rel.start == 0 {
                break;
            }
            (m.l_rel.start - 1, m.r_rel.start - 1)
        } else {
            if m.l_rel.end >= l_limit || m.r_rel.end >= r_limit {
                break;
            }
            (m.l_rel.end, m.r_rel.end)
        };

        if left_sides[m.ci].used[nl]
            || right_sides[m.cj].used[nr]
            || left_sides[m.ci].lines[nl].is_blank
            || right_sides[m.cj].lines[nr].is_blank
        {
            break;
        }

        let sim = sorted_dice_similarity(
            &left_toks[m.ci][nl].sorted_tokens,
            &right_toks[m.cj][nr].sorted_tokens,
        );
        if sim >= MIN_FUZZY_LINE_SIM {
            left_sides[m.ci].used[nl] = true;
            right_sides[m.cj].used[nr] = true;
            if backward {
                m.l_rel.start = nl;
                m.r_rel.start = nr;
            } else {
                m.l_rel.end = nl + 1;
                m.r_rel.end = nr + 1;
            }
            m.edited = true;
            steps += 1;
            continue;
        }

        // Look one line past a single heavily edited line when the following
        // line matches and overall block similarity stays above threshold.
        if steps + 2 > MAX_EDGE_EXTEND_LINES {
            break;
        }
        let (nl2, nr2, cand_l, cand_r) = if backward {
            if nl == 0 || nr == 0 {
                break;
            }
            (nl - 1, nr - 1, (nl - 1)..m.l_rel.end, (nr - 1)..m.r_rel.end)
        } else {
            if nl + 1 >= l_limit || nr + 1 >= r_limit {
                break;
            }
            (
                nl + 1,
                nr + 1,
                m.l_rel.start..(nl + 2),
                m.r_rel.start..(nr + 2),
            )
        };
        if left_sides[m.ci].used[nl2]
            || right_sides[m.cj].used[nr2]
            || left_sides[m.ci].lines[nl2].is_blank
            || right_sides[m.cj].lines[nr2].is_blank
        {
            break;
        }
        let sim2 = sorted_dice_similarity(
            &left_toks[m.ci][nl2].sorted_tokens,
            &right_toks[m.cj][nr2].sorted_tokens,
        );
        if sim2 < MIN_FUZZY_LINE_SIM
            || block_token_similarity(
                &left_toks[m.ci],
                cand_l.clone(),
                &right_toks[m.cj],
                cand_r.clone(),
            ) < MIN_FUZZY_BLOCK_SIM
        {
            break;
        }
        left_sides[m.ci].used[nl] = true;
        left_sides[m.ci].used[nl2] = true;
        right_sides[m.cj].used[nr] = true;
        right_sides[m.cj].used[nr2] = true;
        m.l_rel = cand_l;
        m.r_rel = cand_r;
        m.edited = true;
        steps += 2;
    }
}

fn collect_unused_segments(sides: &[ChunkSideLines]) -> Vec<UnusedSeg> {
    let mut segs = Vec::new();
    for (chunk_idx, side) in sides.iter().enumerate() {
        let len = side.lines.len();
        let mut i = 0;
        while i < len {
            while i < len && side.used[i] {
                i += 1;
            }
            let start = i;
            while i < len && !side.used[i] {
                i += 1;
            }
            if i > start {
                let (nb, alnum) = range_stats(&side.lines, start..i);
                if nb >= MIN_FUZZY_NON_BLANK_LINES && alnum >= MIN_FUZZY_ALNUM {
                    segs.push(UnusedSeg {
                        chunk_idx,
                        rel: start..i,
                    });
                }
            }
        }
    }
    segs
}

fn find_fuzzy_matches(
    chunks: &[DiffChunk],
    left_sides: &mut [ChunkSideLines],
    right_sides: &mut [ChunkSideLines],
    left_toks: &[Vec<FuzzyLineTokens>],
    right_toks: &[Vec<FuzzyLineTokens>],
    matches: &mut Vec<MatchedBlock>,
) {
    let left_segs = collect_unused_segments(left_sides);
    let right_segs = collect_unused_segments(right_sides);
    if left_segs.is_empty() || right_segs.is_empty() {
        return;
    }

    // Build rare-word inverted index over right unused segments.
    let mut right_word_index: HashMap<u32, Vec<(usize, usize)>> = HashMap::new();
    for (r_seg_idx, seg) in right_segs.iter().enumerate() {
        for (rel_off, line_off) in seg.rel.clone().enumerate() {
            for &word_id in &right_toks[seg.chunk_idx][line_off].rare_words {
                let entry = right_word_index.entry(word_id).or_default();
                if entry.len() <= MAX_FUZZY_RARE_OCCURRENCES {
                    entry.push((r_seg_idx, rel_off));
                }
            }
        }
    }

    // Count matching rare words across left unused segments so high-frequency
    // tokens are suppressed symmetrically on both sides during diagonal voting.
    let mut left_word_counts: HashMap<u32, usize> = HashMap::new();
    for seg in &left_segs {
        for line_off in seg.rel.clone() {
            for &word_id in &left_toks[seg.chunk_idx][line_off].rare_words {
                if right_word_index
                    .get(&word_id)
                    .is_some_and(|p| p.len() <= MAX_FUZZY_RARE_OCCURRENCES)
                {
                    let count = left_word_counts.entry(word_id).or_insert(0);
                    *count = count.saturating_add(1);
                }
            }
        }
    }

    let mut heap: BinaryHeap<FuzzyCandidate> = BinaryHeap::new();
    let mut dp_scratch = FuzzyDpScratch::default();
    let mut remaining_dp_cells = MAX_TOTAL_DP_CELLS;
    'segments: for l_seg in &left_segs {
        if remaining_dp_cells == 0 {
            break;
        }
        // Vote on candidate right segments and per-segment diagonals (rel_r - rel_l).
        let mut seg_hits: HashMap<usize, usize> = HashMap::new();
        let mut diag_votes: HashMap<usize, HashMap<isize, usize>> = HashMap::new();
        for (l_off, line_off) in l_seg.rel.clone().enumerate() {
            for &word_id in &left_toks[l_seg.chunk_idx][line_off].rare_words {
                let Some(postings) = right_word_index.get(&word_id) else {
                    continue;
                };
                if postings.len() > MAX_FUZZY_RARE_OCCURRENCES
                    || left_word_counts.get(&word_id).copied().unwrap_or(0)
                        > MAX_FUZZY_RARE_OCCURRENCES
                {
                    continue;
                }
                for &(r_seg_idx, r_off) in postings {
                    if right_segs[r_seg_idx].chunk_idx == l_seg.chunk_idx {
                        continue;
                    }
                    *seg_hits.entry(r_seg_idx).or_insert(0) += 1;
                    let diag = r_off as isize - l_off as isize;
                    *diag_votes
                        .entry(r_seg_idx)
                        .or_default()
                        .entry(diag)
                        .or_insert(0) += 1;
                }
            }
        }

        let mut ranked: Vec<(usize, usize)> = seg_hits
            .into_iter()
            .filter(|&(_, hits)| hits >= 2)
            .collect();
        ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(MAX_FUZZY_CANDIDATES_PER_SEG);

        for (r_seg_idx, _) in ranked {
            if remaining_dp_cells == 0 {
                break 'segments;
            }
            let r_seg = &right_segs[r_seg_idx];
            let best_diag = diag_votes
                .get(&r_seg_idx)
                .and_then(|diags| {
                    diags
                        .iter()
                        .max_by_key(|&(&diag, &votes)| (votes, Reverse(diag.unsigned_abs())))
                        .map(|(&diag, _)| diag)
                })
                .unwrap_or(0);

            if let Some(cand) = align_fuzzy_subwindow(
                chunks,
                l_seg,
                r_seg,
                best_diag,
                &left_sides[l_seg.chunk_idx].lines,
                &right_sides[r_seg.chunk_idx].lines,
                &left_toks[l_seg.chunk_idx],
                &right_toks[r_seg.chunk_idx],
                &mut dp_scratch,
                &mut remaining_dp_cells,
            ) {
                heap.push(cand);
            }
        }
    }

    while let Some(cand) = heap.pop() {
        let l_free = left_sides[cand.ci].used[cand.l_rel.clone()]
            .iter()
            .all(|&u| !u);
        let r_free = right_sides[cand.cj].used[cand.r_rel.clone()]
            .iter()
            .all(|&u| !u);
        if !l_free || !r_free {
            continue;
        }
        for u in &mut left_sides[cand.ci].used[cand.l_rel.clone()] {
            *u = true;
        }
        for u in &mut right_sides[cand.cj].used[cand.r_rel.clone()] {
            *u = true;
        }
        let exact_match = cand.l_rel.len() == cand.r_rel.len()
            && cand.l_rel.clone().zip(cand.r_rel.clone()).all(|(li, ri)| {
                left_sides[cand.ci].lines[li].token_id == right_sides[cand.cj].lines[ri].token_id
            });
        matches.push(MatchedBlock {
            ci: cand.ci,
            l_rel: cand.l_rel,
            cj: cand.cj,
            r_rel: cand.r_rel,
            edited: !exact_match,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn align_fuzzy_subwindow(
    chunks: &[DiffChunk],
    l_seg: &UnusedSeg,
    r_seg: &UnusedSeg,
    best_diag: isize,
    l_lines: &[LineMeta],
    r_lines: &[LineMeta],
    l_toks: &[FuzzyLineTokens],
    r_toks: &[FuzzyLineTokens],
    scratch: &mut FuzzyDpScratch,
    remaining_dp_cells: &mut usize,
) -> Option<FuzzyCandidate> {
    let dp = run_fuzzy_dp(
        l_seg,
        r_seg,
        best_diag,
        l_lines,
        r_lines,
        l_toks,
        r_toks,
        scratch,
        remaining_dp_cells,
    )?;
    validate_fuzzy_candidate(chunks, l_seg, r_seg, dp, l_lines, r_lines, l_toks, r_toks)
}

#[allow(clippy::too_many_arguments)]
fn run_fuzzy_dp(
    l_seg: &UnusedSeg,
    r_seg: &UnusedSeg,
    best_diag: isize,
    l_lines: &[LineMeta],
    r_lines: &[LineMeta],
    l_toks: &[FuzzyLineTokens],
    r_toks: &[FuzzyLineTokens],
    scratch: &mut FuzzyDpScratch,
    remaining_dp_cells: &mut usize,
) -> Option<FuzzyDpResult> {
    let l_len = l_seg.rel.len();
    let r_len = r_seg.rel.len();
    if l_len < MIN_FUZZY_NON_BLANK_LINES || r_len < MIN_FUZZY_NON_BLANK_LINES {
        return None;
    }

    // Use full local alignment only when both sides fit within one band width
    // and the per-pair cell limit; otherwise restrict to an active row window
    // around the best-voted diagonal so asymmetric segments stay bounded and symmetric.
    let use_band = l_len.saturating_mul(r_len) > MAX_DP_CELLS
        || l_len.max(r_len) > 2 * FUZZY_BAND_HALF_WIDTH;
    let (i_start, i_end, band_half, cols) = if use_band {
        let active_span = l_len.min(r_len).max(1);
        let half = (MAX_DP_CELLS / active_span / 2).clamp(8, FUZZY_BAND_HALF_WIDTH);
        let i_min = (1isize - best_diag - half as isize).max(1) as usize;
        let i_max = (r_len as isize - best_diag + half as isize)
            .min(l_len as isize)
            .max(0) as usize;
        if i_min > i_max {
            return None;
        }
        let c = (half * 2 + 2).min(r_len + 1);
        (i_min, i_max, half, c)
    } else {
        (1, l_len, r_len, r_len + 1)
    };

    let row_base = i_start - 1;
    let rows = (i_end - row_base) + 1;
    let total_cells = rows.checked_mul(cols)?;
    if total_cells > MAX_DP_CELLS * 2 || total_cells > *remaining_dp_cells {
        return None;
    }
    *remaining_dp_cells -= total_cells;

    // Backtrack codes: 0 = stop, 1 = diag, 2 = up (skip left), 3 = left (skip right)
    scratch.reset(total_cells);
    let scores = &mut scratch.scores;
    let trace = &mut scratch.trace;
    let mut best_score = 0.0_f32;
    let mut best_pos = (0usize, 0usize);

    let j_bounds = |i: usize| -> (usize, usize) {
        if !use_band {
            return (1, r_len);
        }
        let center = i as isize + best_diag;
        let lo = (center - band_half as isize).max(1) as usize;
        let hi = (center + band_half as isize)
            .min(r_len as isize)
            .max(0) as usize;
        (lo, hi)
    };
    let cell_idx = |i: usize, j: usize| -> Option<usize> {
        if i < row_base || i > i_end {
            return None;
        }
        let local_row = i - row_base;
        if !use_band {
            return Some(local_row * cols + j);
        }
        let origin = (i as isize + best_diag - band_half as isize).max(0) as usize;
        if j < origin || j >= origin + cols {
            return None;
        }
        Some(local_row * cols + (j - origin))
    };

    for i in i_start..=i_end {
        let li = l_seg.rel.start + i - 1;
        let l_blank = l_lines[li].is_blank;
        let (j_lo, j_hi) = j_bounds(i);
        if j_lo > j_hi {
            continue;
        }
        for j in j_lo..=j_hi {
            let ri = r_seg.rel.start + j - 1;
            let r_blank = r_lines[ri].is_blank;

            let diag_delta = if l_blank && r_blank {
                0.2
            } else if l_blank || r_blank {
                -0.8
            } else {
                let sim =
                    sorted_dice_similarity(&l_toks[li].sorted_tokens, &r_toks[ri].sorted_tokens);
                if sim >= MIN_FUZZY_LINE_SIM {
                    2.0 * sim
                } else {
                    -1.2
                }
            };

            let diag_prev = cell_idx(i - 1, j - 1).map_or(0.0, |idx| scores[idx]);
            let up_prev = cell_idx(i - 1, j).map_or(0.0, |idx| scores[idx]);
            let left_prev = cell_idx(i, j - 1).map_or(0.0, |idx| scores[idx]);

            let s_diag = diag_prev + diag_delta;
            let s_up = up_prev - if l_blank { 0.3 } else { 1.0 };
            let s_left = left_prev - if r_blank { 0.3 } else { 1.0 };

            let mut best = 0.0_f32;
            let mut dir = 0u8;
            if s_diag > best {
                best = s_diag;
                dir = 1;
            }
            if s_up > best {
                best = s_up;
                dir = 2;
            }
            if s_left > best {
                best = s_left;
                dir = 3;
            }
            if let Some(idx) = cell_idx(i, j) {
                scores[idx] = best;
                trace[idx] = dir;
                if best > best_score {
                    best_score = best;
                    best_pos = (i, j);
                }
            }
        }
    }

    if best_score <= 0.0 {
        return None;
    }

    let mut aligned_pairs: Vec<(usize, usize)> = Vec::new();
    let (mut i, mut j) = best_pos;
    let end_i = i;
    let end_j = j;
    while i >= i_start && j > 0 {
        let Some(idx) = cell_idx(i, j) else {
            break;
        };
        match trace[idx] {
            1 => {
                aligned_pairs.push((l_seg.rel.start + i - 1, r_seg.rel.start + j - 1));
                i -= 1;
                j -= 1;
            }
            2 => i -= 1,
            3 => j -= 1,
            _ => break,
        }
    }

    Some(FuzzyDpResult {
        l_rel: (l_seg.rel.start + i)..(l_seg.rel.start + end_i),
        r_rel: (r_seg.rel.start + j)..(r_seg.rel.start + end_j),
        aligned_pairs,
    })
}

#[allow(clippy::too_many_arguments)]
fn validate_fuzzy_candidate(
    chunks: &[DiffChunk],
    l_seg: &UnusedSeg,
    r_seg: &UnusedSeg,
    dp: FuzzyDpResult,
    l_lines: &[LineMeta],
    r_lines: &[LineMeta],
    l_toks: &[FuzzyLineTokens],
    r_toks: &[FuzzyLineTokens],
) -> Option<FuzzyCandidate> {
    let mut l_start = dp.l_rel.start;
    let mut l_end = dp.l_rel.end;
    let mut r_start = dp.r_rel.start;
    let mut r_end = dp.r_rel.end;

    // Trim leading/trailing blank lines on both sides.
    while l_start < l_end && l_lines[l_start].is_blank {
        l_start += 1;
    }
    while l_start < l_end && l_lines[l_end - 1].is_blank {
        l_end -= 1;
    }
    while r_start < r_end && r_lines[r_start].is_blank {
        r_start += 1;
    }
    while r_start < r_end && r_lines[r_end - 1].is_blank {
        r_end -= 1;
    }
    if l_start >= l_end || r_start >= r_end {
        return None;
    }

    let (l_nb, l_alnum) = range_stats(l_lines, l_start..l_end);
    let (r_nb, r_alnum) = range_stats(r_lines, r_start..r_end);
    if l_nb < MIN_FUZZY_NON_BLANK_LINES
        || r_nb < MIN_FUZZY_NON_BLANK_LINES
        || l_alnum < MIN_FUZZY_ALNUM
        || r_alnum < MIN_FUZZY_ALNUM
    {
        return None;
    }
    if l_nb.min(r_nb) * 2 < l_nb.max(r_nb) {
        return None;
    }

    let good_aligned = dp
        .aligned_pairs
        .iter()
        .filter(|&&(li, ri)| {
            li >= l_start
                && li < l_end
                && ri >= r_start
                && ri < r_end
                && !l_lines[li].is_blank
                && !r_lines[ri].is_blank
                && sorted_dice_similarity(&l_toks[li].sorted_tokens, &r_toks[ri].sorted_tokens)
                    >= MIN_FUZZY_LINE_SIM
        })
        .count();
    let coverage = good_aligned as f32 / l_nb.max(r_nb) as f32;
    if coverage < MIN_FUZZY_LINE_COVERAGE {
        return None;
    }

    let block_sim = block_token_similarity(l_toks, l_start..l_end, r_toks, r_start..r_end);
    if block_sim < MIN_FUZZY_BLOCK_SIM {
        return None;
    }

    let abs_l_start = chunks[l_seg.chunk_idx].left.start + l_start;
    let abs_r_start = chunks[r_seg.chunk_idx].right.start + r_start;
    Some(FuzzyCandidate {
        matched_alnum: l_alnum.min(r_alnum),
        sim_millis: (block_sim * 1000.0).round() as u32,
        distance: abs_l_start.abs_diff(abs_r_start),
        abs_l_start,
        abs_r_start,
        ci: l_seg.chunk_idx,
        l_rel: l_start..l_end,
        cj: r_seg.chunk_idx,
        r_rel: r_start..r_end,
    })
}

#[derive(Clone)]
struct SideSegment {
    range: Range<usize>,
    moved: Option<(usize, bool)>,
}

fn partition_range_with_moves(
    full: Range<usize>,
    moves: &[(Range<usize>, usize, bool)],
) -> Vec<SideSegment> {
    let mut segs = Vec::new();
    let mut cursor = full.start;
    for (r, move_id, edited) in moves {
        if r.start > cursor {
            segs.push(SideSegment {
                range: cursor..r.start,
                moved: None,
            });
        }
        segs.push(SideSegment {
            range: r.clone(),
            moved: Some((*move_id, *edited)),
        });
        cursor = r.end;
    }
    if cursor < full.end {
        segs.push(SideSegment {
            range: cursor..full.end,
            moved: None,
        });
    }
    segs
}

fn apply_moves_to_chunks(chunks: Vec<DiffChunk>, mut matches: Vec<MatchedBlock>) -> Vec<DiffChunk> {
    // Assign deterministic move IDs ordered by source then destination line.
    matches.sort_by_key(|m| {
        (
            chunks[m.ci].left.start + m.l_rel.start,
            chunks[m.cj].right.start + m.r_rel.start,
        )
    });

    let mut left_by_chunk: Vec<Vec<(Range<usize>, usize, bool)>> = vec![Vec::new(); chunks.len()];
    let mut right_by_chunk: Vec<Vec<(Range<usize>, usize, bool)>> = vec![Vec::new(); chunks.len()];

    for (move_id, m) in matches.iter().enumerate() {
        let l_abs =
            (chunks[m.ci].left.start + m.l_rel.start)..(chunks[m.ci].left.start + m.l_rel.end);
        let r_abs =
            (chunks[m.cj].right.start + m.r_rel.start)..(chunks[m.cj].right.start + m.r_rel.end);
        left_by_chunk[m.ci].push((l_abs, move_id, m.edited));
        right_by_chunk[m.cj].push((r_abs, move_id, m.edited));
    }
    for v in &mut left_by_chunk {
        v.sort_by_key(|(r, _, _)| r.start);
    }
    for v in &mut right_by_chunk {
        v.sort_by_key(|(r, _, _)| r.start);
    }

    let move_count = matches.len();
    let mut src_indices: Vec<Option<usize>> = vec![None; move_count];
    let mut dst_indices: Vec<Option<usize>> = vec![None; move_count];
    let mut out: Vec<DiffChunk> = Vec::with_capacity(chunks.len() + move_count * 2);

    for (orig_idx, orig) in chunks.into_iter().enumerate() {
        let l_moves = &left_by_chunk[orig_idx];
        let r_moves = &right_by_chunk[orig_idx];
        if l_moves.is_empty() && r_moves.is_empty() {
            out.push(orig);
            continue;
        }

        let l_segs = if orig.left.is_empty() {
            Vec::new()
        } else {
            partition_range_with_moves(orig.left.clone(), l_moves)
        };
        let r_segs = if orig.right.is_empty() {
            Vec::new()
        } else {
            partition_range_with_moves(orig.right.clone(), r_moves)
        };

        let mut li = 0usize;
        let mut ri = 0usize;
        let mut l_cursor = orig.left.start;
        let mut r_cursor = orig.right.start;

        // Every split piece intentionally inherits `orig.conflict` so 3-way conflict
        // cluster counts stay invariant and conflicted regions never lose red emphasis.
        while li < l_segs.len() || ri < r_segs.len() {
            if li < l_segs.len() && l_segs[li].moved.is_some() {
                let (move_id, edited) = l_segs[li].moved.unwrap();
                let new_idx = out.len();
                src_indices[move_id] = Some(new_idx);
                let l_range = l_segs[li].range.clone();
                l_cursor = l_range.end;
                out.push(DiffChunk {
                    left: l_range,
                    right: r_cursor..r_cursor,
                    kind: ChunkKind::Delete,
                    conflict: orig.conflict,
                    moved: Some(ChunkMoveInfo {
                        partner_chunk: 0,
                        move_id,
                        edited,
                    }),
                });
                li += 1;
            } else if ri < r_segs.len() && r_segs[ri].moved.is_some() {
                let (move_id, edited) = r_segs[ri].moved.unwrap();
                let new_idx = out.len();
                dst_indices[move_id] = Some(new_idx);
                let r_range = r_segs[ri].range.clone();
                r_cursor = r_range.end;
                out.push(DiffChunk {
                    left: l_cursor..l_cursor,
                    right: r_range,
                    kind: ChunkKind::Insert,
                    conflict: orig.conflict,
                    moved: Some(ChunkMoveInfo {
                        partner_chunk: 0,
                        move_id,
                        edited,
                    }),
                });
                ri += 1;
            } else if li < l_segs.len() && ri < r_segs.len() {
                let l_range = l_segs[li].range.clone();
                let r_range = r_segs[ri].range.clone();
                l_cursor = l_range.end;
                r_cursor = r_range.end;
                out.push(DiffChunk {
                    left: l_range,
                    right: r_range,
                    kind: ChunkKind::Replace,
                    conflict: orig.conflict,
                    moved: None,
                });
                li += 1;
                ri += 1;
            } else if li < l_segs.len() {
                let l_range = l_segs[li].range.clone();
                l_cursor = l_range.end;
                out.push(DiffChunk {
                    left: l_range,
                    right: r_cursor..r_cursor,
                    kind: ChunkKind::Delete,
                    conflict: orig.conflict,
                    moved: None,
                });
                li += 1;
            } else {
                let r_range = r_segs[ri].range.clone();
                r_cursor = r_range.end;
                out.push(DiffChunk {
                    left: l_cursor..l_cursor,
                    right: r_range,
                    kind: ChunkKind::Insert,
                    conflict: orig.conflict,
                    moved: None,
                });
                ri += 1;
            }
        }
    }

    for move_id in 0..move_count {
        if let (Some(src), Some(dst)) = (src_indices[move_id], dst_indices[move_id]) {
            if let Some(m) = &mut out[src].moved {
                m.partner_chunk = dst;
            }
            if let Some(m) = &mut out[dst].moved {
                m.partner_chunk = src;
            }
        }
    }

    #[cfg(any(debug_assertions, test))]
    debug_assert!(verify_chunk_invariants(&out));
    out
}

#[cfg(any(debug_assertions, test))]
pub(crate) fn verify_chunk_invariants(chunks: &[DiffChunk]) -> bool {
    for (idx, chunk) in chunks.iter().enumerate() {
        let expected_kind = match (chunk.left.is_empty(), chunk.right.is_empty()) {
            (true, true) => return false,
            (true, false) => ChunkKind::Insert,
            (false, true) => ChunkKind::Delete,
            (false, false) => ChunkKind::Replace,
        };
        if chunk.kind != expected_kind {
            return false;
        }
        if chunk.left.start > chunk.left.end || chunk.right.start > chunk.right.end {
            return false;
        }
        if idx > 0 {
            let prev = &chunks[idx - 1];
            if prev.left.end > chunk.left.start || prev.right.end > chunk.right.start {
                return false;
            }
        }
        if let Some(m) = chunk.moved {
            let Some(partner) = chunks.get(m.partner_chunk) else {
                return false;
            };
            if m.partner_chunk == idx {
                return false;
            }
            let Some(pm) = partner.moved else {
                return false;
            };
            if pm.partner_chunk != idx || pm.move_id != m.move_id || pm.edited != m.edited {
                return false;
            }
            let valid_pair = matches!(
                (chunk.kind, partner.kind),
                (ChunkKind::Delete, ChunkKind::Insert) | (ChunkKind::Insert, ChunkKind::Delete)
            );
            if !valid_pair {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff_engine::{
        compute_diff, compute_pair_diff, count_three_way_conflicts, map_line_across_chunks,
        DiffOptions,
    };

    #[test]
    fn exact_detects_moved_function_and_preserves_invariants() {
        let left = Rope::from_str(
            "fn helper_one(x: i32) -> i32 {\n\
             \x20   let doubled = x * 2;\n\
             \x20   doubled + 1\n\
             }\n\
             \n\
             fn main() {\n\
             \x20   let a = 1;\n\
             \x20   let b = 2;\n\
             \x20   let c = a + b;\n\
             \x20   println!(\"hello {c}\");\n\
             }\n\
             const AFTER_MAIN: usize = 1;\n",
        );
        let right = Rope::from_str(
            "fn main() {\n\
             \x20   let a = 1;\n\
             \x20   let b = 2;\n\
             \x20   let c = a + b;\n\
             \x20   println!(\"hello {c}\");\n\
             }\n\
             const AFTER_MAIN: usize = 1;\n\
             \n\
             fn helper_one(x: i32) -> i32 {\n\
             \x20   let doubled = x * 2;\n\
             \x20   doubled + 1\n\
             }\n",
        );

        let off = compute_pair_diff(&left, &right, &DiffOptions::default());
        assert!(off.iter().all(|c| c.moved.is_none()));

        let exact = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Exact,
                ..DiffOptions::default()
            },
        );
        assert!(verify_chunk_invariants(&exact));
        let moved_sources: Vec<_> = exact
            .iter()
            .filter(|c| c.moved.is_some() && c.kind == ChunkKind::Delete)
            .collect();
        assert_eq!(moved_sources.len(), 1);
        let src = moved_sources[0];
        let info = src.moved.unwrap();
        assert!(!info.edited);
        assert_eq!(src.left, 0..4);
        let dst = &exact[info.partner_chunk];
        assert_eq!(dst.kind, ChunkKind::Insert);
        assert_eq!(dst.right, 8..12);
    }

    #[test]
    fn exact_detects_move_preceded_by_blank_lines_on_both_sides() {
        let left = Rope::from_str(
            "\n\
             fn moved_after_blank(v: i32) -> i32 {\n\
             \x20   v.wrapping_mul(7)\n\
             }\n\
             fn big_anchor() {\n\
             \x20   step_one();\n\
             \x20   step_two();\n\
             \x20   step_three();\n\
             }\n\
             const END_ANCHOR: i32 = 0;\n",
        );
        let right = Rope::from_str(
            "fn big_anchor() {\n\
             \x20   step_one();\n\
             \x20   step_two();\n\
             \x20   step_three();\n\
             }\n\
             const END_ANCHOR: i32 = 0;\n\
             \n\
             fn moved_after_blank(v: i32) -> i32 {\n\
             \x20   v.wrapping_mul(7)\n\
             }\n",
        );
        let exact = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Exact,
                ..DiffOptions::default()
            },
        );
        assert!(verify_chunk_invariants(&exact));
        let moved_sources: Vec<_> = exact
            .iter()
            .filter(|c| c.moved.is_some() && c.kind == ChunkKind::Delete)
            .collect();
        assert_eq!(moved_sources.len(), 1);
        assert_eq!(moved_sources[0].left, 1..4);
    }

    #[test]
    fn exact_splits_replace_chunk_and_keeps_scroll_mapping_monotonic() {
        let left = Rope::from_str(
            "fn moved_fn(alpha: usize) -> usize {\n\
             \x20   alpha.saturating_add(42)\n\
             }\n\
             fn anchor() {\n\
             \x20   keep_this_anchor_unchanged();\n\
             \x20   still_unchanged_here();\n\
             }\n\
             const ANCHOR_SENTINEL: usize = 1;\n",
        );
        let right = Rope::from_str(
            "const NEW_LIMIT: usize = 99;\n\
             const NEW_OFFSET: usize = 7;\n\
             fn anchor() {\n\
             \x20   keep_this_anchor_unchanged();\n\
             \x20   still_unchanged_here();\n\
             }\n\
             const ANCHOR_SENTINEL: usize = 1;\n\
             fn moved_fn(alpha: usize) -> usize {\n\
             \x20   alpha.saturating_add(42)\n\
             }\n",
        );

        let chunks = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Exact,
                ..DiffOptions::default()
            },
        );
        assert!(verify_chunk_invariants(&chunks));
        // Moved function at top-left splits cleanly from the new code inserted at top-right.
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].kind, ChunkKind::Delete);
        assert_eq!(chunks[0].left, 0..3);
        assert!(chunks[0].moved.is_some());
        assert_eq!(chunks[1].kind, ChunkKind::Insert);
        assert_eq!(chunks[1].right, 0..2);
        assert!(chunks[1].moved.is_none());
        assert_eq!(chunks[2].kind, ChunkKind::Insert);
        assert_eq!(chunks[2].right, 7..10);
        assert_eq!(chunks[0].moved.unwrap().partner_chunk, 2);
        assert_eq!(chunks[2].moved.unwrap().partner_chunk, 0);

        for forward in [true, false] {
            let mut prev = -1.0_f32;
            for step in 0..=100 {
                let mapped = map_line_across_chunks(&chunks, step as f32 * 0.1, forward);
                assert!(mapped >= prev, "non-monotonic scroll map at step {step}");
                prev = mapped;
            }
        }
    }

    #[test]
    fn exact_splits_overlapping_candidates_so_remaining_subrun_matches() {
        let left = Rope::from_str(
            "let block_line_alpha = compute_alpha_value(10);\n\
             let block_line_beta = compute_beta_value(20);\n\
             let block_line_gamma = compute_gamma_value(30);\n\
             let block_line_delta = compute_delta_value(40);\n\
             let anchor_one_a = keep_one_a();\n\
             let anchor_one_b = keep_one_b();\n\
             let anchor_one_c = keep_one_c();\n\
             let anchor_two_a = keep_two_a();\n\
             let anchor_two_b = keep_two_b();\n\
             let anchor_two_c = keep_two_c();\n",
        );
        let right = Rope::from_str(
            "let anchor_one_a = keep_one_a();\n\
             let anchor_one_b = keep_one_b();\n\
             let anchor_one_c = keep_one_c();\n\
             let block_line_alpha = compute_alpha_value(10);\n\
             let block_line_beta = compute_beta_value(20);\n\
             let block_line_gamma = compute_gamma_value(30);\n\
             let anchor_two_a = keep_two_a();\n\
             let anchor_two_b = keep_two_b();\n\
             let anchor_two_c = keep_two_c();\n\
             let block_line_beta = compute_beta_value(20);\n\
             let block_line_gamma = compute_gamma_value(30);\n\
             let block_line_delta = compute_delta_value(40);\n",
        );

        let chunks = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Exact,
                ..DiffOptions::default()
            },
        );
        assert!(verify_chunk_invariants(&chunks));
        // `[alpha, beta, gamma]` wins first (3 lines), partially overlapping the
        // `[beta, gamma, delta]` candidate, which splits and still matches `delta`!
        let moved_sources: Vec<_> = chunks
            .iter()
            .filter(|c| c.moved.is_some() && c.kind == ChunkKind::Delete)
            .collect();
        assert_eq!(moved_sources.len(), 2);
        assert_eq!(moved_sources[0].left, 0..3);
        assert_eq!(moved_sources[1].left, 3..4);
    }

    #[test]
    fn exact_ignore_indent_detects_reindented_move_while_exact_does_not() {
        let left = Rope::from_str(
            "fn compute_total(items: &[u64]) -> u64 {\n\
             \x20   items.iter().copied().sum()\n\
             }\n\
             fn stay_here() {\n\
             \x20   keep();\n\
             }\n",
        );
        let right = Rope::from_str(
            "fn stay_here() {\n\
             \x20   keep();\n\
             }\n\
             mod inner {\n\
             \x20   fn compute_total(items: &[u64]) -> u64 {\n\
             \x20       items.iter().copied().sum()\n\
             \x20   }\n\
             }\n",
        );

        let exact = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Exact,
                ..DiffOptions::default()
            },
        );
        assert!(exact.iter().all(|c| c.moved.is_none()));

        let ignore_indent = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::ExactIgnoreIndent,
                ..DiffOptions::default()
            },
        );
        assert!(verify_chunk_invariants(&ignore_indent));
        let moved: Vec<_> = ignore_indent
            .iter()
            .filter(|c| c.moved.is_some() && c.kind == ChunkKind::Delete)
            .collect();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].left, 0..3);
        assert!(!moved[0].moved.unwrap().edited);
        let dst = &ignore_indent[moved[0].moved.unwrap().partner_chunk];
        assert_eq!(dst.right, 4..7);
    }

    #[test]
    fn in_place_reindent_is_not_flagged_as_move() {
        let left = Rope::from_str(
            "let alpha = compute_value();\n\
             let beta = transform_value(alpha);\n\
             publish_result(beta);\n",
        );
        let right = Rope::from_str(
            "if enabled {\n\
             \x20   let alpha = compute_value();\n\
             \x20   let beta = transform_value(alpha);\n\
             \x20   publish_result(beta);\n\
             }\n",
        );

        for mode in [
            MoveDetectionMode::Exact,
            MoveDetectionMode::ExactIgnoreIndent,
            MoveDetectionMode::Fuzzy,
        ] {
            let chunks = compute_pair_diff(
                &left,
                &right,
                &DiffOptions {
                    move_detection: mode,
                    ..DiffOptions::default()
                },
            );
            assert!(
                chunks.iter().all(|c| c.moved.is_none()),
                "in-place wrap should not be marked as moved under {mode:?}"
            );
        }
    }

    #[test]
    fn fuzzy_detects_moved_and_edited_function_as_single_block() {
        let left = Rope::from_str(
            "fn process_records(records: &[Record]) -> usize {\n\
             \x20   let mut count = 0;\n\
             \x20   for item in records {\n\
             \x20       if item.is_valid() {\n\
             \x20           count += 1;\n\
             \x20       }\n\
             \x20   }\n\
             \x20   count\n\
             }\n\
             fn untouched_middle() {\n\
             \x20   stay_put();\n\
             }\n\
             const ANCHOR_AFTER: usize = 1;\n",
        );
        let right = Rope::from_str(
            "fn untouched_middle() {\n\
             \x20   stay_put();\n\
             }\n\
             const ANCHOR_AFTER: usize = 1;\n\
             fn process_valid_records(records: &[Record]) -> usize {\n\
             \x20   let mut total = 0;\n\
             \x20   for item in records {\n\
             \x20       if item.is_valid() {\n\
             \x20           total += 1;\n\
             \x20       }\n\
             \x20   }\n\
             \x20   total\n\
             }\n",
        );

        let exact = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Exact,
                ..DiffOptions::default()
            },
        );
        assert!(exact.iter().filter(|c| c.moved.is_some()).count() <= 2);

        let fuzzy = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Fuzzy,
                ..DiffOptions::default()
            },
        );
        assert!(verify_chunk_invariants(&fuzzy));
        let moved_sources: Vec<_> = fuzzy
            .iter()
            .filter(|c| c.moved.is_some() && c.kind == ChunkKind::Delete)
            .collect();
        assert_eq!(moved_sources.len(), 1);
        let src = moved_sources[0];
        let info = src.moved.unwrap();
        assert!(info.edited);
        assert_eq!(src.left, 0..9);
        assert_eq!(fuzzy[info.partner_chunk].right, 4..13);
    }

    #[test]
    fn fuzzy_local_alignment_detects_move_when_every_line_is_edited() {
        let left = Rope::from_str(
            "let alpha_val = compute_metric(source_ctx, first_key, 10);\n\
             let beta_val = compute_metric(source_ctx, second_key, 20);\n\
             let gamma_val = combine_metrics(alpha_val, beta_val, 100);\n\
             emit_telemetry_report(source_ctx, gamma_val, \"old_stage\");\n\
             fn unchanged_anchor_body() {\n\
             \x20   anchor_step_a();\n\
             \x20   anchor_step_b();\n\
             \x20   anchor_step_c();\n\
             }\n\
             const SENTINEL_LINE: usize = 7;\n",
        );
        let right = Rope::from_str(
            "fn unchanged_anchor_body() {\n\
             \x20   anchor_step_a();\n\
             \x20   anchor_step_b();\n\
             \x20   anchor_step_c();\n\
             }\n\
             const SENTINEL_LINE: usize = 7;\n\
             let alpha_val = compute_metric(target_ctx, first_key, 11);\n\
             let beta_val = compute_metric(target_ctx, second_key, 21);\n\
             let gamma_val = combine_metrics(alpha_val, beta_val, 200);\n\
             emit_telemetry_report(target_ctx, gamma_val, \"new_stage\");\n",
        );

        let exact = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::ExactIgnoreIndent,
                ..DiffOptions::default()
            },
        );
        assert!(exact.iter().all(|c| c.moved.is_none()));

        let fuzzy = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Fuzzy,
                ..DiffOptions::default()
            },
        );
        assert!(verify_chunk_invariants(&fuzzy));
        let moved_sources: Vec<_> = fuzzy
            .iter()
            .filter(|c| c.moved.is_some() && c.kind == ChunkKind::Delete)
            .collect();
        assert_eq!(moved_sources.len(), 1);
        assert!(moved_sources[0].moved.unwrap().edited);
        assert_eq!(moved_sources[0].left, 0..4);
        assert_eq!(fuzzy[moved_sources[0].moved.unwrap().partner_chunk].right, 6..10);
    }

    #[test]
    fn fuzzy_banded_dp_is_symmetric_for_large_asymmetric_segments() {
        let mut big = String::new();
        for i in 0..4500 {
            big.push_str(&format!("let filler_item_{i} = placeholder_value({i});\n"));
        }
        let target_a = "let alpha_val = compute_metric(source_ctx, first_key, 10);\n\
                        let beta_val = compute_metric(source_ctx, second_key, 20);\n\
                        let gamma_val = combine_metrics(alpha_val, beta_val, 100);\n\
                        emit_telemetry_report(source_ctx, gamma_val, \"old_stage\");\n";
        let target_b = "let alpha_val = compute_metric(target_ctx, first_key, 11);\n\
                        let beta_val = compute_metric(target_ctx, second_key, 21);\n\
                        let gamma_val = combine_metrics(alpha_val, beta_val, 200);\n\
                        emit_telemetry_report(target_ctx, gamma_val, \"new_stage\");\n";
        let anchor = "const ANCHOR_ONE: usize = 1;\n\
                      const ANCHOR_TWO: usize = 2;\n\
                      const ANCHOR_THREE: usize = 3;\n\
                      const ANCHOR_FOUR: usize = 4;\n";

        // Case 1: Large left segment (4504 lines) vs small right segment (4 lines).
        let left_big = Rope::from_str(&format!("{big}{target_a}{anchor}"));
        let right_small = Rope::from_str(&format!("{anchor}{target_b}"));
        let opts = DiffOptions {
            move_detection: MoveDetectionMode::Fuzzy,
            ..DiffOptions::default()
        };
        let res1 = compute_pair_diff(&left_big, &right_small, &opts);
        assert!(verify_chunk_invariants(&res1));
        assert!(
            res1.iter().any(|c| c.moved.is_some()),
            "large-left/small-right banded DP must detect fuzzy move"
        );

        // Case 2: Small left segment (4 lines) vs large right segment (4504 lines).
        let left_small = Rope::from_str(&format!("{target_a}{anchor}"));
        let right_big = Rope::from_str(&format!("{anchor}{big}{target_b}"));
        let res2 = compute_pair_diff(&left_small, &right_big, &opts);
        assert!(verify_chunk_invariants(&res2));
        assert!(
            res2.iter().any(|c| c.moved.is_some()),
            "small-left/large-right banded DP must detect fuzzy move"
        );
    }

    #[test]
    fn trivial_punctuation_and_short_lines_are_not_flagged_as_moves() {
        let left = Rope::from_str("}\nreturn;\nanchor_line_one();\nanchor_line_two();\n");
        let right = Rope::from_str("anchor_line_one();\nanchor_line_two();\n}\nreturn;\n");

        for mode in [
            MoveDetectionMode::Exact,
            MoveDetectionMode::ExactIgnoreIndent,
            MoveDetectionMode::Fuzzy,
        ] {
            let chunks = compute_pair_diff(
                &left,
                &right,
                &DiffOptions {
                    move_detection: mode,
                    ..DiffOptions::default()
                },
            );
            assert!(
                chunks.iter().all(|c| c.moved.is_none()),
                "trivial lines should not be flagged as moves under {mode:?}"
            );
        }
    }

    #[test]
    fn unrelated_deleted_and_inserted_blocks_are_not_fuzzy_matched() {
        let left = Rope::from_str(
            "fn parse_config_file(path: &Path) -> Result<Config> {\n\
             \x20   let raw = std::fs::read_to_string(path)?;\n\
             \x20   serde_json::from_str(&raw)\n\
             }\n\
             fn keep_middle_anchor() {\n\
             \x20   unchanged();\n\
             }\n",
        );
        let right = Rope::from_str(
            "fn keep_middle_anchor() {\n\
             \x20   unchanged();\n\
             }\n\
             fn render_bezier_curve(painter: &Painter, pts: [Pos2; 4]) {\n\
             \x20   let shape = CubicBezierShape::new(pts);\n\
             \x20   painter.add(shape);\n\
             }\n",
        );

        let fuzzy = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Fuzzy,
                ..DiffOptions::default()
            },
        );
        assert!(fuzzy.iter().all(|c| c.moved.is_none()));
    }

    #[test]
    fn three_way_diff_preserves_conflicts_with_move_detection() {
        let base = Rope::from_str(
            "fn moved_helper(value: i32) -> i32 {\n\
             \x20   value * 10 + 5\n\
             }\n\
             fn shared_anchor() {\n\
             \x20   anchor_step_one();\n\
             \x20   anchor_step_two();\n\
             \x20   anchor_step_three();\n\
             }\n\
             let conflict_line = 0;\n",
        );
        let left = Rope::from_str(
            "fn shared_anchor() {\n\
             \x20   anchor_step_one();\n\
             \x20   anchor_step_two();\n\
             \x20   anchor_step_three();\n\
             }\n\
             fn moved_helper(value: i32) -> i32 {\n\
             \x20   value * 10 + 5\n\
             }\n\
             let conflict_line = 1;\n",
        );
        let right = Rope::from_str(
            "fn moved_helper(value: i32) -> i32 {\n\
             \x20   value * 10 + 5\n\
             }\n\
             fn shared_anchor() {\n\
             \x20   anchor_step_one();\n\
             \x20   anchor_step_two();\n\
             \x20   anchor_step_three();\n\
             }\n\
             let conflict_line = 2;\n",
        );

        let res = compute_diff(
            1,
            &[left, base, right],
            vec![1, 1, 1],
            DiffOptions {
                move_detection: MoveDetectionMode::Exact,
                ..DiffOptions::default()
            },
        );
        assert_eq!(count_three_way_conflicts(&res.pairs[0], &res.pairs[1]), 1);
        assert!(verify_chunk_invariants(&res.pairs[0]));
        assert!(verify_chunk_invariants(&res.pairs[1]));
        assert!(res.pairs[0].iter().any(|c| c.moved.is_some()));
    }

    #[test]
    fn exact_move_detection_handles_high_frequency_prefix_lines() {
        // Build > MAX_TOKEN_OCCURRENCES occurrences of `#[test]` on the right side
        // so `#[test]` cannot seed exact runs, while the moved block begins with `#[test]`.
        let moved_block = "#[test]\n\
                           fn unique_moved_test_case() {\n\
                           \x20   verify_moved_behavior_alpha();\n\
                           \x20   verify_moved_behavior_beta();\n\
                           }\n";
        let anchor = "fn stable_anchor_one() { anchor_a(); }\n\
                      fn stable_anchor_two() { anchor_b(); }\n\
                      fn stable_anchor_three() { anchor_c(); }\n\
                      fn stable_anchor_four() { anchor_d(); }\n\
                      fn stable_anchor_five() { anchor_e(); }\n\
                      fn stable_anchor_six() { anchor_f(); }\n\
                      fn stable_anchor_seven() { anchor_g(); }\n\
                      fn stable_anchor_eight() { anchor_h(); }\n";

        let mut right_extras = String::new();
        for i in 0..(MAX_TOKEN_OCCURRENCES + 10) {
            right_extras.push_str(&format!("#[test]\nfn generated_extra_{i}() {{}}\n"));
        }

        let left = Rope::from_str(&format!("{moved_block}{anchor}"));
        let right = Rope::from_str(&format!("{anchor}{right_extras}{moved_block}"));
        let chunks = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Exact,
                ..DiffOptions::default()
            },
        );
        assert!(verify_chunk_invariants(&chunks));
        let moved_left: Vec<_> = chunks
            .iter()
            .filter(|c| c.moved.is_some() && !c.left.is_empty())
            .collect();
        assert!(
            !moved_left.is_empty(),
            "moved block starting with high-frequency `#[test]` must still be detected: {chunks:?}"
        );
        // Backward extension must include the leading `#[test]` line (line 0).
        assert_eq!(moved_left[0].left, 0..5);
    }

    #[test]
    fn fuzzy_move_detection_does_not_match_unrelated_oversized_lines() {
        assert_eq!(sorted_dice_similarity(&[], &[]), 0.0);

        let long_left = format!("const LEFT_BLOB = \"{}\";\n", "a".repeat(MAX_FUZZY_LINE_BYTES + 200));
        let long_right = format!("const RIGHT_BLOB = \"{}\";\n", "z".repeat(MAX_FUZZY_LINE_BYTES + 200));
        let anchor = "fn shared_anchor_1() { do_one(); }\n\
                      fn shared_anchor_2() { do_two(); }\n\
                      fn shared_anchor_3() { do_three(); }\n";

        let left = Rope::from_str(&format!("{long_left}{long_left}{long_left}{anchor}"));
        let right = Rope::from_str(&format!("{anchor}{long_right}{long_right}{long_right}"));
        let chunks = compute_pair_diff(
            &left,
            &right,
            &DiffOptions {
                move_detection: MoveDetectionMode::Fuzzy,
                ..DiffOptions::default()
            },
        );
        assert!(verify_chunk_invariants(&chunks));
        assert!(
            chunks.iter().all(|c| c.moved.is_none()),
            "unrelated >2 KiB lines must not be matched as moved blocks: {chunks:?}"
        );
    }

    #[test]
    fn token_multiset_matches_block_similarity_and_coalesces_across_rejections() {
        let mut interner = HashMap::new();
        let left_lines = [
            "alpha_one",
            "alpha_two",
            "gap_shared gap_l",
            "alpha_one alpha_three",
            "la1 la2 la3 la4",
            "lb1 lb2 lb3 lb4",
            "lc1 lc2 lc3 lc4",
            "ld1 ld2 ld3 ld4",
            "tail_a",
            "tgap_shared tgap_l",
            "tail_b",
        ];
        let right_lines = [
            "alpha_one",
            "alpha_two",
            "gap_shared gap_r",
            "alpha_one alpha_three",
            "ra1 ra2 ra3 ra4",
            "rb1 rb2 rb3 rb4",
            "rc1 rc2 rc3 rc4",
            "rd1 rd2 rd3 rd4",
            "tail_a",
            "tgap_shared tgap_r",
            "tail_b",
        ];
        let l_toks: Vec<FuzzyLineTokens> = left_lines
            .iter()
            .map(|s| tokenize_line_fuzzy(s, &mut interner))
            .collect();
        let r_toks: Vec<FuzzyLineTokens> = right_lines
            .iter()
            .map(|s| tokenize_line_fuzzy(s, &mut interner))
            .collect();

        let mut ms = TokenMultiset::default();
        ms.ensure_vocab(interner.len());
        assert_eq!(ms.dice(), 0.0);
        for end in 1..=l_toks.len() {
            ms.add_lines(&l_toks, (end - 1)..end, true);
            ms.add_lines(&r_toks, (end - 1)..end, false);
            assert_eq!(
                ms.dice().to_bits(),
                block_token_similarity(&l_toks, 0..end, &r_toks, 0..end).to_bits()
            );
        }
        ms.clear();
        ms.add_lines(&l_toks, 8..11, true);
        ms.add_lines(&r_toks, 8..11, false);
        assert_eq!(
            ms.dice().to_bits(),
            block_token_similarity(&l_toks, 8..11, &r_toks, 8..11).to_bits()
        );

        let make_side = |len: usize| ChunkSideLines {
            lines: vec![
                LineMeta {
                    token_id: 0,
                    alnum: 10,
                    is_blank: false,
                };
                len
            ],
            used: vec![false; len],
        };
        let mut left_sides = vec![make_side(left_lines.len())];
        let mut right_sides = vec![make_side(right_lines.len())];
        for idx in [0, 1, 3, 8, 10] {
            left_sides[0].used[idx] = true;
            right_sides[0].used[idx] = true;
        }
        let mut matches = vec![
            MatchedBlock {
                ci: 0,
                l_rel: 0..2,
                cj: 0,
                r_rel: 0..2,
                edited: false,
            },
            MatchedBlock {
                ci: 0,
                l_rel: 3..4,
                cj: 0,
                r_rel: 3..4,
                edited: false,
            },
            MatchedBlock {
                ci: 0,
                l_rel: 8..9,
                cj: 0,
                r_rel: 8..9,
                edited: false,
            },
            MatchedBlock {
                ci: 0,
                l_rel: 10..11,
                cj: 0,
                r_rel: 10..11,
                edited: false,
            },
        ];
        coalesce_adjacent_matches(
            &mut matches,
            &mut left_sides,
            &mut right_sides,
            &[l_toks],
            &[r_toks],
            interner.len(),
        );
        // 0..2 merges with 3..4, rejects the noisy 4..8 gap, then resets cleanly and merges 8..9 with 10..11.
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].l_rel, 0..4);
        assert_eq!(matches[0].r_rel, 0..4);
        assert!(matches[0].edited);
        assert_eq!(matches[1].l_rel, 8..11);
        assert_eq!(matches[1].r_rel, 8..11);
        assert!(matches[1].edited);
    }

    #[test]
    fn fuzzy_dp_respects_budget_reuses_scratch_and_bands_moderately_asymmetric_segments() {
        let mut interner = HashMap::new();
        let l_toks = vec![
            tokenize_line_fuzzy("let alpha_val = compute_metric(source_ctx, 10);", &mut interner),
            tokenize_line_fuzzy("let beta_val = compute_metric(source_ctx, 20);", &mut interner),
        ];
        let r_toks = vec![
            tokenize_line_fuzzy("let alpha_val = compute_metric(target_ctx, 11);", &mut interner),
            tokenize_line_fuzzy("let beta_val = compute_metric(target_ctx, 21);", &mut interner),
        ];
        let meta = vec![
            LineMeta {
                token_id: 0,
                alnum: 30,
                is_blank: false,
            };
            2
        ];
        let seg = UnusedSeg {
            chunk_idx: 0,
            rel: 0..2,
        };
        let mut scratch = FuzzyDpScratch::default();
        let mut empty_budget = 4usize; // 3x3 = 9 cells required
        assert!(run_fuzzy_dp(
            &seg,
            &seg,
            0,
            &meta,
            &meta,
            &l_toks,
            &r_toks,
            &mut scratch,
            &mut empty_budget
        )
        .is_none());
        assert_eq!(empty_budget, 4);

        let mut budget = 20usize;
        let dp = run_fuzzy_dp(
            &seg,
            &seg,
            0,
            &meta,
            &meta,
            &l_toks,
            &r_toks,
            &mut scratch,
            &mut budget,
        );
        assert!(dp.is_some());
        assert_eq!(budget, 11);
        let cap_after_first = scratch.scores.capacity();
        assert!(run_fuzzy_dp(
            &seg,
            &seg,
            0,
            &meta,
            &meta,
            &l_toks,
            &r_toks,
            &mut scratch,
            &mut budget,
        )
        .is_some());
        assert_eq!(budget, 2);
        assert_eq!(scratch.scores.capacity(), cap_after_first);

        // Moderately asymmetric segments (120 vs 4) band when max length exceeds 2 * FUZZY_BAND_HALF_WIDTH.
        let mut filler = String::new();
        for i in 0..120 {
            filler.push_str(&format!("let common_word_{i} = filler_value({i});\n"));
        }
        let target_a = "let alpha_val = compute_metric(source_ctx, first_key, 10);\n\
                        let beta_val = compute_metric(source_ctx, second_key, 20);\n\
                        let gamma_val = combine_metrics(alpha_val, beta_val, 100);\n\
                        emit_telemetry_report(source_ctx, gamma_val, \"old_stage\");\n";
        let target_b = "let alpha_val = compute_metric(target_ctx, first_key, 11);\n\
                        let beta_val = compute_metric(target_ctx, second_key, 21);\n\
                        let gamma_val = combine_metrics(alpha_val, beta_val, 200);\n\
                        emit_telemetry_report(target_ctx, gamma_val, \"new_stage\");\n";
        let anchor = "const ANCHOR_ONE: usize = 1;\n\
                      const ANCHOR_TWO: usize = 2;\n\
                      const ANCHOR_THREE: usize = 3;\n";
        let opts = DiffOptions {
            move_detection: MoveDetectionMode::Fuzzy,
            ..DiffOptions::default()
        };
        let res_lr = compute_pair_diff(
            &Rope::from_str(&format!("{filler}{target_a}{anchor}")),
            &Rope::from_str(&format!("{anchor}{target_b}")),
            &opts,
        );
        let res_rl = compute_pair_diff(
            &Rope::from_str(&format!("{target_a}{anchor}")),
            &Rope::from_str(&format!("{anchor}{filler}{target_b}")),
            &opts,
        );
        assert!(res_lr.iter().any(|c| c.moved.is_some()));
        assert!(res_rl.iter().any(|c| c.moved.is_some()));
    }
}
