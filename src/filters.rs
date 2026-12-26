use std::collections::VecDeque;
use std::ops::Range;

use fancy_regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

const MAX_BRACE_EXPANSIONS: usize = 256;
const MAX_BRACE_DEPTH: usize = 16;
const MAX_BRACE_STEPS: usize = MAX_BRACE_EXPANSIONS * 4;
const TEXT_FILTER_BACKTRACK_LIMIT: usize = 100_000;
const TEXT_FILTER_DELEGATE_SIZE_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFilterRule {
    pub active: bool,
    pub name: String,
    pub pattern: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextFilterRule {
    pub active: bool,
    pub name: String,
    pub pattern: String,
}

pub fn default_file_filters() -> Vec<FileFilterRule> {
    vec![
        FileFilterRule {
            active: true,
            name: "Backups".into(),
            pattern: "#*# .#* ~* *~ *.{orig,bak,swp}".into(),
        },
        FileFilterRule {
            active: true,
            name: "OS-specific metadata".into(),
            pattern: ".DS_Store ._* .Spotlight-V100 .Trashes Thumbs.db Desktop.ini".into(),
        },
        FileFilterRule {
            active: true,
            name: "Version Control".into(),
            pattern: "_MTN .bzr .svn .hg .fslckout _FOSSIL_ .fos CVS _darcs .git .osc".into(),
        },
        FileFilterRule {
            active: true,
            name: "Binaries".into(),
            pattern: "*.{pyc,a,obj,o,so,la,lib,dll,exe}".into(),
        },
        FileFilterRule {
            active: false,
            name: "Media".into(),
            pattern: "*.{jpg,gif,png,bmp,wav,mp3,ogg,flac,avi,mpg,xcf,xpm}".into(),
        },
    ]
}

pub fn default_text_filters() -> Vec<TextFilterRule> {
    vec![
        TextFilterRule {
            active: false,
            name: "CVS/SVN keywords".into(),
            pattern: r"\$\w+(:[^\n$]+)?\$".into(),
        },
        TextFilterRule {
            active: false,
            name: "C++ comment".into(),
            pattern: r"//[^\r\n]*".into(),
        },
        TextFilterRule {
            active: false,
            name: "C comment".into(),
            pattern: r"/\*.*?\*/".into(),
        },
        TextFilterRule {
            active: false,
            name: "All whitespace".into(),
            pattern: r"[ \t\r\f\v]+".into(),
        },
        TextFilterRule {
            active: false,
            name: "Leading whitespace".into(),
            pattern: r"^[ \t\r\f\v]+".into(),
        },
        TextFilterRule {
            active: false,
            name: "Trailing whitespace".into(),
            pattern: r"[ \t\r\f\v]+$".into(),
        },
        TextFilterRule {
            active: false,
            name: "Script comment".into(),
            pattern: r"#[^\r\n]*".into(),
        },
    ]
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledGlob(Vec<GlobToken>);

impl CompiledGlob {
    pub(crate) fn parse(pattern: &str) -> Self {
        Self(parse_glob(pattern))
    }

    pub(crate) fn matches(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        self.matches_chars(&chars)
    }

    fn matches_chars(&self, chars: &[char]) -> bool {
        glob_matches(&self.0, chars)
    }
}

#[derive(Clone, Debug, Default)]
pub struct CompiledFileFilters {
    patterns: Vec<CompiledGlob>,
}

impl CompiledFileFilters {
    pub fn compile(rules: &[FileFilterRule]) -> Self {
        let mut patterns = Vec::new();
        for rule in rules.iter().filter(|r| r.active) {
            for token in rule.pattern.split_whitespace() {
                for expanded in expand_braces(token) {
                    if !expanded.is_empty() {
                        patterns.push(CompiledGlob::parse(&expanded));
                    }
                }
            }
        }
        Self { patterns }
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn is_filtered(&self, name: &str) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let chars: Vec<char> = name.chars().collect();
        self.patterns.iter().any(|pat| pat.matches_chars(&chars))
    }
}

#[derive(Clone, Debug)]
enum GlobToken {
    Star,
    AnyChar,
    Literal(char),
    Class { negated: bool, items: Vec<ClassItem> },
}

#[derive(Clone, Debug)]
enum ClassItem {
    Single(char),
    Range(char, char),
}

pub(crate) fn expand_braces(pattern: &str) -> Vec<String> {
    let mut results = Vec::new();
    let mut queue = VecDeque::new();
    queue.push_back((pattern.to_owned(), 0usize));
    let mut steps = 0usize;

    while let Some((current, depth)) = queue.pop_front() {
        if results.len() >= MAX_BRACE_EXPANSIONS {
            break;
        }
        if depth >= MAX_BRACE_DEPTH || steps >= MAX_BRACE_STEPS {
            results.push(current);
            continue;
        }
        let Some((open, close, parts)) = find_brace_group(&current) else {
            results.push(current);
            continue;
        };
        steps += 1;
        let prefix = &current[..open];
        let suffix = &current[close + 1..];
        for (pushed, part) in parts.into_iter().enumerate() {
            // Always allow at least the first branch so an in-progress expansion
            // can resolve remaining brace groups, while capping total queued +
            // completed entries at MAX_BRACE_EXPANSIONS.
            if pushed > 0 && results.len() + queue.len() >= MAX_BRACE_EXPANSIONS {
                break;
            }
            let mut combined = String::with_capacity(prefix.len() + part.len() + suffix.len());
            combined.push_str(prefix);
            combined.push_str(part);
            combined.push_str(suffix);
            queue.push_back((combined, depth + 1));
        }
    }
    results
}

fn find_brace_group(s: &str) -> Option<(usize, usize, Vec<&str>)> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'{' {
            let open = i;
            let mut depth = 1usize;
            let mut part_start = i + 1;
            let mut parts = Vec::new();
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(bytes.len());
                    continue;
                }
                match bytes[j] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            parts.push(&s[part_start..j]);
                            if parts.len() > 1 {
                                return Some((open, j, parts));
                            }
                            break;
                        }
                    }
                    b',' if depth == 1 => {
                        parts.push(&s[part_start..j]);
                        part_start = j + 1;
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        i += 1;
    }
    None
}

fn parse_glob(pattern: &str) -> Vec<GlobToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                tokens.push(GlobToken::Literal(chars[i + 1]));
                i += 2;
            }
            '*' => {
                if !matches!(tokens.last(), Some(GlobToken::Star)) {
                    tokens.push(GlobToken::Star);
                }
                i += 1;
            }
            '?' => {
                tokens.push(GlobToken::AnyChar);
                i += 1;
            }
            '[' => {
                if let Some((tok, next_i)) = parse_char_class(&chars, i + 1) {
                    tokens.push(tok);
                    i = next_i;
                } else {
                    tokens.push(GlobToken::Literal('['));
                    i += 1;
                }
            }
            ch => {
                tokens.push(GlobToken::Literal(ch));
                i += 1;
            }
        }
    }
    tokens
}

fn parse_char_class(chars: &[char], mut i: usize) -> Option<(GlobToken, usize)> {
    if i >= chars.len() {
        return None;
    }
    let negated = if matches!(chars[i], '!' | '^') {
        i += 1;
        true
    } else {
        false
    };
    let mut items = Vec::new();
    let start_i = i;
    while i < chars.len() {
        if chars[i] == ']' && i > start_i {
            return Some((GlobToken::Class { negated, items }, i + 1));
        }
        let ch = if chars[i] == '\\' && i + 1 < chars.len() {
            i += 1;
            chars[i]
        } else {
            chars[i]
        };
        if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i + 2] != ']' {
            let (end, next_i) = if chars[i + 2] == '\\' && i + 3 < chars.len() {
                (chars[i + 3], i + 4)
            } else {
                (chars[i + 2], i + 3)
            };
            items.push(ClassItem::Range(ch.min(end), ch.max(end)));
            i = next_i;
        } else {
            items.push(ClassItem::Single(ch));
            i += 1;
        }
    }
    None
}

fn glob_matches(pattern: &[GlobToken], text: &[char]) -> bool {
    let mut p = 0usize;
    let mut t = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;

    while t < text.len() {
        if p < pattern.len() {
            match &pattern[p] {
                GlobToken::Star => {
                    star_p = Some(p);
                    p += 1;
                    star_t = t;
                    continue;
                }
                GlobToken::AnyChar => {
                    p += 1;
                    t += 1;
                    continue;
                }
                GlobToken::Literal(ch) if *ch == text[t] => {
                    p += 1;
                    t += 1;
                    continue;
                }
                GlobToken::Class { negated, items } if class_matches(*negated, items, text[t]) => {
                    p += 1;
                    t += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_p {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pattern.len() && matches!(pattern[p], GlobToken::Star) {
        p += 1;
    }
    p == pattern.len()
}

fn class_matches(negated: bool, items: &[ClassItem], ch: char) -> bool {
    let hit = items.iter().any(|item| match *item {
        ClassItem::Single(c) => c == ch,
        ClassItem::Range(a, b) => ch >= a && ch <= b,
    });
    if negated { !hit } else { hit }
}

pub fn active_file_filter_patterns(rules: &[FileFilterRule]) -> Vec<&str> {
    rules
        .iter()
        .filter(|r| r.active)
        .map(|r| r.pattern.as_str())
        .filter(|p| !p.trim().is_empty())
        .collect()
}

pub fn active_text_filter_patterns(rules: &[TextFilterRule]) -> Vec<&str> {
    rules
        .iter()
        .filter(|r| r.active && !r.pattern.is_empty())
        .map(|r| r.pattern.as_str())
        .collect()
}

pub fn validate_text_filter_pattern(pattern: &str) -> Result<(), String> {
    if pattern.is_empty() {
        return Ok(());
    }
    compile_single_text_regex(pattern).map(|_| ())
}

fn compile_single_text_regex(pattern: &str) -> Result<Regex, String> {
    let with_multiline = format!("(?m){pattern}");
    RegexBuilder::new(&with_multiline)
        .backtrack_limit(TEXT_FILTER_BACKTRACK_LIMIT)
        .delegate_size_limit(TEXT_FILTER_DELEGATE_SIZE_LIMIT)
        .build()
        .map_err(|err| err.to_string())
}

#[derive(Default)]
pub struct CompiledTextFilters {
    regexes: Vec<Regex>,
}

impl CompiledTextFilters {
    pub fn compile(rules: &[TextFilterRule]) -> Self {
        let mut regexes = Vec::new();
        for rule in rules.iter().filter(|r| r.active && !r.pattern.is_empty()) {
            if let Ok(re) = compile_single_text_regex(&rule.pattern) {
                regexes.push(re);
            }
        }
        Self { regexes }
    }

    pub fn is_empty(&self) -> bool {
        self.regexes.is_empty()
    }

    /// Applies all active regex text filters to `text`, replacing each match (or
    /// only its explicit capture groups when the regex defines groups) with the
    /// empty string while preserving line breaks so line indices stay aligned.
    /// Returns `None` when no active filter removes any non-EOL character so
    /// callers can reuse the original buffer without rebuilding a `Rope`.
    #[cfg(test)]
    pub fn apply_if_matched(&self, text: &str) -> Option<String> {
        self.apply_if_matched_checked(text).0
    }

    /// Same as [`Self::apply_if_matched`], also returning `true` when any filter
    /// aborted at runtime (for example, exceeding its backtrack limit). An
    /// aborting filter leaves its input untouched so partial matches never split
    /// the output inconsistently across panes.
    pub(crate) fn apply_if_matched_checked(&self, text: &str) -> (Option<String>, bool) {
        let mut owned: Option<String> = None;
        let mut had_error = false;
        for re in &self.regexes {
            let current = owned.as_deref().unwrap_or(text);
            let spans = match matched_removal_spans(re, current) {
                Ok(spans) => spans,
                Err(_) => {
                    had_error = true;
                    continue;
                }
            };
            if spans.is_empty() || spans_are_eol_only(current, &spans) {
                continue;
            }
            owned = Some(strip_spans_preserving_line_breaks(current, &spans));
        }
        (owned, had_error)
    }

    #[cfg(test)]
    pub fn apply(&self, text: &str) -> String {
        self.apply_if_matched(text)
            .unwrap_or_else(|| text.to_owned())
    }

    /// Computes the remaining `(original_byte_range, text_slice)` spans of a
    /// single stripped line after applying active text filters.
    #[cfg(test)]
    pub fn apply_line_with_origin<'a>(&self, line: &'a str) -> Vec<(Range<usize>, &'a str)> {
        self.apply_chunk_with_origin(&[(line, "")], true, true)
            .into_iter()
            .next()
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                let s = &line[r.clone()];
                (r, s)
            })
            .collect()
    }

    /// Computes the remaining original byte ranges for each line of a chunk
    /// after applying active text filters across the joined chunk text, so
    /// multi-line, EOL-dependent, and file-anchored filters behave consistently
    /// with full-buffer diffing.
    #[cfg(test)]
    pub fn apply_chunk_with_origin<S: AsRef<str>>(
        &self,
        lines: &[(S, &str)],
        at_file_start: bool,
        at_file_end: bool,
    ) -> Vec<Vec<Range<usize>>> {
        self.apply_chunk_with_origin_checked(lines, at_file_start, at_file_end)
            .0
    }

    /// Same as [`Self::apply_chunk_with_origin`], also reporting whether any
    /// active filter aborted at runtime (leaving its input untouched).
    pub(crate) fn apply_chunk_with_origin_checked<S: AsRef<str>>(
        &self,
        lines: &[(S, &str)],
        at_file_start: bool,
        at_file_end: bool,
    ) -> (Vec<Vec<Range<usize>>>, bool) {
        if lines.is_empty() {
            return (Vec::new(), false);
        }
        if self.regexes.is_empty() {
            return (
                lines
                    .iter()
                    .map(|(body, _)| {
                        let body = body.as_ref();
                        if body.is_empty() {
                            Vec::new()
                        } else {
                            std::iter::once(0..body.len()).collect()
                        }
                    })
                    .collect(),
                false,
            );
        }

        let approx_bytes: usize = lines
            .iter()
            .map(|(b, e)| b.as_ref().len() + e.len())
            .sum::<usize>()
            + 2;
        let mut text = String::with_capacity(approx_bytes);
        // `Some((line_idx, start_byte, end_byte))` identifies a character belonging
        // to `lines[line_idx]`; `None` identifies line breaks and start/end anchor
        // sentinels that must remain in place across chained filters.
        let mut origins: Vec<Option<(usize, usize, usize)>> = Vec::with_capacity(approx_bytes);

        if !at_file_start {
            text.push('\n');
            origins.push(None);
        }
        for (line_idx, (body, eol)) in lines.iter().enumerate() {
            for (b, ch) in body.as_ref().char_indices() {
                text.push(ch);
                origins.push(Some((line_idx, b, b + ch.len_utf8())));
            }
            for ch in eol.chars() {
                text.push(ch);
                origins.push(None);
            }
        }
        if !at_file_end {
            // Append a non-newline sentinel (after a line break if the chunk did not
            // already end with one) so neither `\z` nor `\Z` matches the last chunk
            // line and a trailing CR-only line break cannot fuse with `\n`.
            if !text.ends_with('\n') && !text.ends_with('\r') {
                text.push('\n');
                origins.push(None);
            }
            text.push('\0');
            origins.push(None);
        }

        let mut had_error = false;
        for re in &self.regexes {
            let spans = match matched_removal_spans(re, &text) {
                Ok(spans) => spans,
                Err(_) => {
                    had_error = true;
                    continue;
                }
            };
            if spans.is_empty() || spans_are_eol_only(&text, &spans) {
                continue;
            }
            let mut next_text = String::with_capacity(text.len());
            let mut next_origins = Vec::with_capacity(origins.len());
            let mut span_idx = 0usize;
            let mut last_kept_cr_src_idx: Option<usize> = None;
            for (ci, (byte_idx, ch)) in text.char_indices().enumerate() {
                while span_idx < spans.len() && spans[span_idx].end <= byte_idx {
                    span_idx += 1;
                }
                let removed = span_idx < spans.len()
                    && byte_idx >= spans[span_idx].start
                    && byte_idx < spans[span_idx].end;
                let origin = origins[ci];
                if !removed || origin.is_none() {
                    if ch == '\n' {
                        if let Some(cr_idx) = last_kept_cr_src_idx {
                            if cr_idx + 1 != byte_idx && next_text.ends_with('\r') {
                                next_text.pop();
                                next_text.push('\n');
                            }
                        }
                    }
                    next_text.push(ch);
                    next_origins.push(origin);
                    last_kept_cr_src_idx = if ch == '\r' { Some(byte_idx) } else { None };
                }
            }
            text = next_text;
            origins = next_origins;
        }

        // Coalesce contiguous original byte ranges per line.
        let mut out: Vec<Vec<Range<usize>>> = vec![Vec::new(); lines.len()];
        for (line_idx, start, end) in origins.into_iter().flatten() {
            let line_spans = &mut out[line_idx];
            if let Some(last_range) = line_spans.last_mut() {
                if last_range.end == start {
                    last_range.end = end;
                    continue;
                }
            }
            line_spans.push(start..end);
        }
        (out, had_error)
    }
}

fn spans_are_eol_only(text: &str, spans: &[Range<usize>]) -> bool {
    let bytes = text.as_bytes();
    spans
        .iter()
        .all(|span| bytes[span.clone()].iter().all(|&b| b == b'\r' || b == b'\n'))
}

fn matched_removal_spans(
    re: &Regex,
    text: &str,
) -> Result<Vec<Range<usize>>, Box<fancy_regex::Error>> {
    let has_groups = re.captures_len() > 1;
    let mut spans: Vec<Range<usize>> = Vec::new();
    if has_groups {
        for caps in re.captures_iter(text) {
            let caps = caps?;
            for idx in 1..caps.len() {
                if let Some(m) = caps.get(idx) {
                    if m.start() < m.end() {
                        spans.push(m.start()..m.end());
                    }
                }
            }
        }
    } else {
        for mat in re.find_iter(text) {
            let m = mat?;
            if m.start() < m.end() {
                spans.push(m.start()..m.end());
            }
        }
    }
    if spans.len() > 1 {
        spans.sort_unstable_by_key(|r| (r.start, r.end));
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(spans.len());
        for span in spans {
            if let Some(last) = merged.last_mut() {
                if span.start <= last.end {
                    last.end = last.end.max(span.end);
                    continue;
                }
            }
            merged.push(span);
        }
        Ok(merged)
    } else {
        Ok(spans)
    }
}

fn strip_spans_preserving_line_breaks(text: &str, spans: &[Range<usize>]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut last_cr_src_idx: Option<usize> = None;

    let push_kept = |out: &mut String, slice: &str, src_start: usize, last_cr: &mut Option<usize>| {
        if slice.is_empty() {
            return;
        }
        // Prevent a standalone '\r' from merging with a later '\n' into a single
        // CRLF line break when every character between them was stripped.
        if slice.starts_with('\n') {
            if let Some(cr_idx) = *last_cr {
                if cr_idx + 1 != src_start && out.ends_with('\r') {
                    out.pop();
                    out.push('\n');
                }
            }
        }
        out.push_str(slice);
        *last_cr = if slice.ends_with('\r') {
            Some(src_start + slice.len() - 1)
        } else {
            None
        };
    };

    for span in spans {
        if span.start > cursor {
            push_kept(&mut out, &text[cursor..span.start], cursor, &mut last_cr_src_idx);
        }
        for (rel_idx, ch) in text[span.start..span.end].char_indices() {
            let abs_idx = span.start + rel_idx;
            if ch == '\r' {
                out.push('\r');
                last_cr_src_idx = Some(abs_idx);
            } else if ch == '\n' {
                if let Some(cr_idx) = last_cr_src_idx {
                    if cr_idx + 1 != abs_idx && out.ends_with('\r') {
                        out.pop();
                        out.push('\n');
                    }
                }
                out.push('\n');
                last_cr_src_idx = None;
            }
        }
        cursor = span.end;
    }
    if cursor < text.len() {
        push_kept(&mut out, &text[cursor..], cursor, &mut last_cr_src_idx);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_file_filters_match_expected_names_with_braces_and_globs() {
        let compiled = CompiledFileFilters::compile(&default_file_filters());
        assert!(compiled.is_filtered(".git"));
        assert!(compiled.is_filtered(".svn"));
        assert!(compiled.is_filtered("foo.bak"));
        assert!(compiled.is_filtered("foo.orig"));
        assert!(compiled.is_filtered("foo.swp"));
        assert!(compiled.is_filtered("#autosave#"));
        assert!(compiled.is_filtered("main.o"));
        assert!(compiled.is_filtered("libfoo.so"));
        assert!(compiled.is_filtered(".DS_Store"));
        assert!(compiled.is_filtered("._appledouble"));
        // Media is inactive by default
        assert!(!compiled.is_filtered("photo.png"));
        // Normal source files are never filtered
        assert!(!compiled.is_filtered("main.rs"));
        assert!(!compiled.is_filtered("Cargo.toml"));
    }

    #[test]
    fn glob_supports_question_mark_and_char_classes() {
        let compiled = CompiledFileFilters::compile(&[FileFilterRule {
            active: true,
            name: "Custom".into(),
            pattern: "file?.txt log[0-9].out [!a]*.tmp".into(),
        }]);
        assert!(compiled.is_filtered("file1.txt"));
        assert!(!compiled.is_filtered("file12.txt"));
        assert!(compiled.is_filtered("log5.out"));
        assert!(!compiled.is_filtered("loga.out"));
        assert!(compiled.is_filtered("bfoo.tmp"));
        assert!(!compiled.is_filtered("afoo.tmp"));
    }

    #[test]
    fn all_default_text_filters_compile_cleanly_and_are_inactive_by_default() {
        let defaults = default_text_filters();
        for rule in &defaults {
            assert!(
                !rule.active,
                "default text filter '{}' should be inactive by default",
                rule.name
            );
            validate_text_filter_pattern(&rule.pattern)
                .unwrap_or_else(|e| panic!("default filter '{}' failed: {e}", rule.name));
        }
        assert!(CompiledTextFilters::compile(&defaults).is_empty());
    }

    #[test]
    fn text_filters_replace_groups_only_and_preserve_newlines() {
        // Activate the built-in CVS/SVN keywords rule to verify capture-group replacement (:[^\n$]+)?.
        let mut cvs_rule = default_text_filters()
            .into_iter()
            .find(|r| r.name == "CVS/SVN keywords")
            .expect("CVS/SVN keywords rule should exist in defaults");
        cvs_rule.active = true;
        let compiled = CompiledTextFilters::compile(&[cvs_rule]);
        assert_eq!(
            compiled.apply("// $Id: main.rs 42 2026-01-01 $\nlet x = 1;\n"),
            "// $Id$\nlet x = 1;\n"
        );
        // Non-matching optional group leaves $Id$ intact.
        assert_eq!(compiled.apply("// $Id$\n"), "// $Id$\n");

        // C++ comment filter stops at EOL (multiline mode without dotall).
        let cpp = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "C++".into(),
            pattern: r"//.*".into(),
        }]);
        assert_eq!(cpp.apply("let a = 1; // one\nlet b = 2; // two\n"), "let a = 1; \nlet b = 2; \n");

        // Multi-line regex preserves newlines so line indices stay aligned.
        let multiline = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "Block".into(),
            pattern: r"(?s)/\*.*?\*/".into(),
        }]);
        assert_eq!(
            multiline.apply("a /* line1\nline2\nline3 */ b\n"),
            "a \n\n b\n"
        );
    }

    #[test]
    fn glob_supports_nested_and_escaped_braces_and_escaped_class_ranges() {
        let compiled = CompiledFileFilters::compile(&[FileFilterRule {
            active: true,
            name: "Advanced".into(),
            pattern: r"f.{a{1,2},b} \{lit,eral\} {x\,y,z}.txt [a-\]].dat".into(),
        }]);
        assert!(compiled.is_filtered("f.a1"));
        assert!(compiled.is_filtered("f.a2"));
        assert!(compiled.is_filtered("f.b"));
        assert!(!compiled.is_filtered("f.a3"));
        assert!(compiled.is_filtered("{lit,eral}"));
        assert!(!compiled.is_filtered("lit"));
        assert!(compiled.is_filtered("x,y.txt"));
        assert!(compiled.is_filtered("z.txt"));
        assert!(!compiled.is_filtered("x.txt"));
        assert!(compiled.is_filtered("].dat"));
        assert!(compiled.is_filtered("_.dat"));
        assert!(compiled.is_filtered("a.dat"));
    }

    #[test]
    fn text_filters_preserve_crlf_cr_and_mixed_line_breaks() {
        let cpp = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "C++".into(),
            pattern: r"//.*".into(),
        }]);
        // CRLF line endings stay intact after stripping a trailing comment.
        assert_eq!(cpp.apply("let x = 1; // c\r\nlet y = 2;\r\n"), "let x = 1; \r\nlet y = 2;\r\n");

        // Standalone CR line endings are preserved even under whitespace filters matching \r.
        let all_ws = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "All whitespace".into(),
            pattern: r"[ \t\r\f\v]*".into(),
        }]);
        assert_eq!(all_ws.apply("a b\rc d\r"), "ab\rcd\r");

        // Stripping the text between a standalone '\r' and a following '\n' must
        // not fuse them into a single CRLF line break.
        let strip_y = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "Strip y".into(),
            pattern: r"y".into(),
        }]);
        let mixed = strip_y.apply("a\ry\nc");
        assert_eq!(ropey::Rope::from_str(&mixed).len_lines(), ropey::Rope::from_str("a\ry\nc").len_lines());

        // No-match returns None without allocating.
        assert!(cpp.apply_if_matched("let x = 1;\n").is_none());
        assert!(cpp.apply_line_with_origin("").is_empty());
    }

    #[test]
    fn apply_line_with_origin_maps_filtered_slices_to_original_bytes() {
        let compiled = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "C comment".into(),
            pattern: r"/\*.*?\*/".into(),
        }]);
        let line = "let /* note */ x = 1;";
        let kept = compiled.apply_line_with_origin(line);
        assert_eq!(kept, vec![(0..4, "let "), (14..21, " x = 1;")]);
    }

    #[test]
    fn expand_braces_handles_deep_sequential_groups_without_stack_overflow() {
        let deep = "{a,b}".repeat(1000);
        let expanded = expand_braces(&deep);
        assert!(!expanded.is_empty());
        assert!(expanded.len() <= MAX_BRACE_EXPANSIONS);

        assert_eq!(
            expand_braces("{a,b}{1,2}"),
            vec!["a1", "a2", "b1", "b2"]
        );
    }

    #[test]
    fn apply_chunk_with_origin_handles_multiline_and_file_anchors() {
        let block_comment = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "C block".into(),
            pattern: r"(?s)/\*.*?\*/".into(),
        }]);
        let lines = [
            ("int x = /* start", "\n"),
            ("  middle line", "\n"),
            ("end */ 1;", "\n"),
        ];
        let kept = block_comment.apply_chunk_with_origin(&lines, true, true);
        assert_eq!(kept, vec![vec![0..8], vec![], vec![6..9]]);

        let anchored = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "Header only".into(),
            pattern: r"\A#.*".into(),
        }]);
        let mid_chunk = [("# not file start", "\n")];
        assert_eq!(
            anchored.apply_chunk_with_origin(&mid_chunk, false, false),
            vec![vec![0..16]]
        );
        assert_eq!(
            anchored.apply_chunk_with_origin(&mid_chunk, true, false),
            vec![Vec::<Range<usize>>::new()]
        );

        // `\Z` must not match a mid-file chunk, and CR-only EOLs must not fuse into CRLF.
        let end_anchored = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "Footer only".into(),
            pattern: r"footer\n?\Z".into(),
        }]);
        let footer_chunk = [("footer", "\n")];
        assert_eq!(
            end_anchored.apply_chunk_with_origin(&footer_chunk, false, false),
            vec![vec![0..6]]
        );
        assert_eq!(
            end_anchored.apply_chunk_with_origin(&footer_chunk, false, true),
            vec![Vec::<Range<usize>>::new()]
        );

        let cr_only_filter = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "No CRLF".into(),
            pattern: r"alpha\r\n".into(),
        }]);
        let cr_chunk = [("alpha", "\r")];
        assert_eq!(
            cr_only_filter.apply_chunk_with_origin(&cr_chunk, false, false),
            vec![vec![0..5]]
        );
    }

    #[test]
    fn default_comment_filters_stop_at_cr_lf_and_crlf() {
        let mut cpp_rule = default_text_filters()
            .into_iter()
            .find(|r| r.name == "C++ comment")
            .expect("C++ comment default filter should exist");
        cpp_rule.active = true;
        let cpp = CompiledTextFilters::compile(&[cpp_rule]);
        assert_eq!(cpp.apply("a // note\rb\r"), "a \rb\r");
        assert_eq!(cpp.apply("a // note\nb\n"), "a \nb\n");
        assert_eq!(cpp.apply("a // note\r\nb\r\n"), "a \r\nb\r\n");

        let mut script_rule = default_text_filters()
            .into_iter()
            .find(|r| r.name == "Script comment")
            .expect("Script comment default filter should exist");
        script_rule.active = true;
        let script = CompiledTextFilters::compile(&[script_rule]);
        assert_eq!(script.apply("x = 1 # note\ry = 2\r"), "x = 1 \ry = 2\r");
        assert_eq!(script.apply("x = 1 # note\ny = 2\n"), "x = 1 \ny = 2\n");
        assert_eq!(script.apply("x = 1 # note\r\ny = 2\r\n"), "x = 1 \r\ny = 2\r\n");
    }

    #[test]
    fn whitespace_filters_skip_rewriting_eol_only_matches() {
        for name in ["All whitespace", "Leading whitespace", "Trailing whitespace"] {
            let mut rule = default_text_filters()
                .into_iter()
                .find(|r| r.name == name)
                .unwrap_or_else(|| panic!("missing default filter {name}"));
            rule.active = true;
            let compiled = CompiledTextFilters::compile(&[rule]);
            assert_eq!(
                compiled.apply_if_matched("alpha\r\nbeta\r\n"),
                None,
                "{name} should not rewrite clean CRLF text"
            );
        }
        let mut trailing = default_text_filters()
            .into_iter()
            .find(|r| r.name == "Trailing whitespace")
            .unwrap();
        trailing.active = true;
        let compiled = CompiledTextFilters::compile(&[trailing]);
        assert_eq!(
            compiled.apply_if_matched("alpha  \r\nbeta\r\n").as_deref(),
            Some("alpha\r\nbeta\r\n")
        );
    }

    #[test]
    fn backtrack_limit_error_discards_partial_matches_and_flags_error() {
        let compiled = CompiledTextFilters::compile(&[TextFilterRule {
            active: true,
            name: "Runaway".into(),
            pattern: r"^(?:ok|(?i)(?:a|b|ab)*(?>c))".into(),
        }]);
        let input = format!("ok\n{}\n", "ab".repeat(28));
        assert_eq!(compiled.apply_if_matched_checked(&input), (None, true));
        let lines = [("ok", "\n"), (&input[3..input.len() - 1], "\n")];
        let (kept, had_error) = compiled.apply_chunk_with_origin_checked(&lines, true, true);
        assert!(had_error);
        assert_eq!(kept, vec![vec![0..2], vec![0..56]]);
    }
}
