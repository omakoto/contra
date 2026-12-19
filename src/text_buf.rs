use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ropey::{Rope, RopeSlice};

const BINARY_PROBE_BYTES: usize = 8 * 1024;
const EOL_PROBE_CHARS: usize = 64 * 1024;
const MAX_UNDO_ENTRIES: usize = 500;
const MAX_UNDO_BYTES: usize = 64 * 1024 * 1024;
const COALESCE_WINDOW: Duration = Duration::from_millis(600);

/// Zero-based line and character (Unicode scalar value) offset within a line,
/// excluding trailing line-ending characters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    CrLf,
    Cr,
}

impl LineEnding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }
}

/// Identifies a regular file's on-disk state so save operations can detect
/// external modifications without re-reading the file contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: Option<SystemTime>,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
}

impl FileStamp {
    pub fn from_metadata(meta: &fs::Metadata) -> Option<Self> {
        if !meta.file_type().is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            })
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiskStamp {
    #[default]
    Untracked,
    Missing,
    Present(FileStamp),
}

impl DiskStamp {
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        FileStamp::from_metadata(meta).map_or(Self::Untracked, Self::Present)
    }

    pub fn from_path(path: &Path) -> Self {
        match fs::metadata(path) {
            Ok(meta) => Self::from_metadata(&meta),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Untracked,
        }
    }

    pub fn differs_from_path(self, path: &Path) -> bool {
        match (self, fs::metadata(path)) {
            (Self::Untracked, _) => false,
            (Self::Missing, Ok(_)) => true,
            (Self::Missing, Err(_)) => false,
            (Self::Present(expected), Ok(meta)) => {
                FileStamp::from_metadata(&meta).is_none_or(|now| now != expected)
            }
            (Self::Present(_), Err(err)) if err.kind() == io::ErrorKind::NotFound => true,
            (Self::Present(_), Err(_)) => false,
        }
    }
}

/// Describes the line range affected by the most recent buffer mutation so
/// incremental layout caches can update without rescanning the entire rope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineEditSpan {
    pub start_line: usize,
    pub old_end_line: usize,
    pub new_end_line: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditGroup {
    InsertWord,
    DeleteBack,
    DeleteForward,
    Discrete,
}

#[derive(Clone, Debug)]
struct EditRecord {
    start_char: usize,
    deleted: String,
    inserted: String,
    cursor_before: Pos,
    anchor_before: Option<Pos>,
    cursor_after: Pos,
    anchor_after: Option<Pos>,
    group: EditGroup,
    timestamp: Instant,
}

impl EditRecord {
    fn byte_len(&self) -> usize {
        self.deleted.len() + self.inserted.len()
    }
}

pub struct LoadOutcome {
    pub buffer: TextBuffer,
    pub notice: Option<String>,
    pub read_only: bool,
    pub disk_stamp: DiskStamp,
}

pub struct TextBuffer {
    rope: Rope,
    line_ending: LineEnding,
    revision: u64,
    undo_seq: u64,
    undo: Vec<EditRecord>,
    redo: Vec<EditRecord>,
    undo_bytes: usize,
    saved_undo_depth: Option<usize>,
    dirty_syntax_from: Option<usize>,
    last_edit: Option<(u64, LineEditSpan)>,
}

impl Default for TextBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl TextBuffer {
    pub fn new() -> Self {
        Self::from_rope(Rope::new())
    }

    pub fn from_str_content(text: &str) -> Self {
        Self::from_rope(Rope::from_str(text))
    }

    pub fn from_rope(rope: Rope) -> Self {
        let line_ending = detect_line_ending(&rope);
        Self {
            rope,
            line_ending,
            revision: 1,
            undo_seq: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            undo_bytes: 0,
            saved_undo_depth: Some(0),
            dirty_syntax_from: Some(0),
            last_edit: None,
        }
    }

    pub fn binary_load_outcome() -> LoadOutcome {
        LoadOutcome {
            buffer: Self::new(),
            notice: Some("Binary file (contains NUL bytes); display and editing disabled.".into()),
            read_only: true,
            disk_stamp: DiskStamp::Untracked,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> LoadOutcome {
        let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
        if bytes[..probe_len].contains(&0) {
            return Self::binary_load_outcome();
        }
        match std::str::from_utf8(bytes) {
            Ok(text) => LoadOutcome {
                buffer: Self::from_str_content(text),
                notice: None,
                read_only: false,
                disk_stamp: DiskStamp::Untracked,
            },
            Err(_) => LoadOutcome {
                buffer: Self::from_str_content(&String::from_utf8_lossy(bytes)),
                notice: Some(
                    "Invalid UTF-8 bytes detected; opened read-only with lossy decoding.".into(),
                ),
                read_only: true,
                disk_stamp: DiskStamp::Untracked,
            },
        }
    }

    pub fn load_from_path(path: &Path) -> io::Result<LoadOutcome> {
        let mut file = File::open(path)?;
        let meta = file.metadata().ok();
        let disk_stamp = meta
            .as_ref()
            .map_or(DiskStamp::Untracked, DiskStamp::from_metadata);
        // Probe the first 8 KiB before reading the rest so large binary files bail early,
        // and read non-binary streams in a single pass so FIFOs and process substitutions
        // work even when the input contains invalid UTF-8.
        let mut probe = [0u8; BINARY_PROBE_BYTES];
        let read_len = read_chunk_full(&mut file, &mut probe)?;
        if probe[..read_len].contains(&0) {
            return Ok(LoadOutcome {
                buffer: Self::new(),
                notice: Some("Binary file (contains NUL bytes); display and editing disabled.".into()),
                read_only: true,
                disk_stamp,
            });
        }
        let reserve_hint = meta
            .as_ref()
            .filter(|m| m.file_type().is_file())
            .map_or(read_len, |m| m.len().min(64 * 1024 * 1024) as usize)
            .max(read_len);
        let mut raw = Vec::with_capacity(reserve_hint);
        raw.extend_from_slice(&probe[..read_len]);
        file.read_to_end(&mut raw)?;
        let mut outcome = Self::from_bytes(&raw);
        outcome.disk_stamp = disk_stamp;
        if !outcome.read_only && meta.as_ref().is_none_or(|m| !m.file_type().is_file()) {
            outcome.read_only = true;
            outcome.notice = Some("Opened read-only (non-regular file / stream).".into());
        }
        Ok(outcome)
    }

    pub fn save_to_path(&mut self, path: &Path) -> io::Result<()> {
        write_file_atomic(path, false, |writer| self.rope.write_to(writer))?;
        self.saved_undo_depth = Some(self.undo.len());
        Ok(())
    }

    pub fn write_copy_to_path(&self, path: &Path) -> io::Result<()> {
        write_file_atomic(path, false, |writer| self.rope.write_to(writer))
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn last_edit_span(&self) -> Option<(u64, LineEditSpan)> {
        self.last_edit
    }

    #[cfg(test)]
    pub fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    pub fn ends_with_eol(&self) -> bool {
        rope_ends_with_eol(&self.rope)
    }

    pub fn is_dirty(&self) -> bool {
        self.saved_undo_depth != Some(self.undo.len())
    }

    pub fn take_dirty_syntax_from(&mut self) -> Option<usize> {
        self.dirty_syntax_from.take()
    }

    /// Logical line count fed to the diff engine. Excludes `ropey`'s trailing
    /// empty pseudo-line that follows a terminal line break (and returns 0 for
    /// an empty buffer).
    pub fn diff_line_count(&self) -> usize {
        diff_line_count_of_rope(&self.rope)
    }

    /// Row count presented in the editor widget (always at least one row so a
    /// caret can sit in an empty buffer or on the blank trailing line after EOL).
    pub fn editor_line_count(&self) -> usize {
        self.rope.len_lines().max(1)
    }

    pub fn line_text(&self, line: usize) -> Cow<'_, str> {
        if line >= self.rope.len_lines() {
            return Cow::Borrowed("");
        }
        rope_slice_stripped(self.rope.line(line))
    }

    pub fn line_len_chars(&self, line: usize) -> usize {
        if line >= self.rope.len_lines() {
            return 0;
        }
        let slice = self.rope.line(line);
        let total = slice.len_chars();
        if total == 0 {
            return 0;
        }
        let last = slice.char(total - 1);
        if last == '\n' {
            if total >= 2 && slice.char(total - 2) == '\r' {
                total - 2
            } else {
                total - 1
            }
        } else if last == '\r' {
            total - 1
        } else {
            total
        }
    }

    pub fn clamp_pos(&self, pos: Pos) -> Pos {
        let max_line = self.editor_line_count().saturating_sub(1);
        let line = pos.line.min(max_line);
        let col = pos.col.min(self.line_len_chars(line));
        Pos { line, col }
    }

    pub fn end_pos(&self) -> Pos {
        let line = self.editor_line_count().saturating_sub(1);
        Pos {
            line,
            col: self.line_len_chars(line),
        }
    }

    pub fn pos_to_char(&self, pos: Pos) -> usize {
        let clamped = self.clamp_pos(pos);
        self.rope.line_to_char(clamped.line) + clamped.col
    }

    pub fn char_to_pos(&self, char_idx: usize) -> Pos {
        let idx = char_idx.min(self.rope.len_chars());
        let line = self.rope.char_to_line(idx);
        let col = (idx - self.rope.line_to_char(line)).min(self.line_len_chars(line));
        Pos { line, col }
    }

    pub fn slice_range(&self, start: Pos, end: Pos) -> String {
        let (a, b) = if start <= end { (start, end) } else { (end, start) };
        let ca = self.pos_to_char(a);
        let cb = self.pos_to_char(b);
        self.rope.slice(ca..cb).to_string()
    }

    /// Raw text (preserving line endings) covering logical diff lines `range`.
    pub fn line_range_raw(&self, range: Range<usize>) -> String {
        let total = self.diff_line_count();
        let start = range.start.min(total);
        let end = range.end.clamp(start, total);
        if start == end {
            return String::new();
        }
        let start_char = self.rope.line_to_char(start);
        let end_char = if end == total {
            self.rope.len_chars()
        } else {
            self.rope.line_to_char(end)
        };
        self.rope.slice(start_char..end_char).to_string()
    }

    pub fn replace_chars(
        &mut self,
        range: Range<usize>,
        inserted: &str,
        cursor_before: Pos,
        anchor_before: Option<Pos>,
        group: EditGroup,
    ) -> Pos {
        let start_char = range.start.min(self.rope.len_chars());
        let end_char = range.end.clamp(start_char, self.rope.len_chars());
        let deleted = self.rope.slice(start_char..end_char).to_string();
        if deleted == inserted {
            return self.char_to_pos(start_char + inserted.chars().count());
        }

        self.apply_rope_edit(start_char, end_char, inserted);
        let inserted_chars = inserted.chars().count();
        let cursor_after = self.char_to_pos(start_char + inserted_chars);
        let now = Instant::now();

        self.redo.clear();
        if let Some(saved) = self.saved_undo_depth {
            if saved > self.undo.len() {
                self.saved_undo_depth = None;
            }
        }

        let merged = self.try_coalesce_edit(
            start_char,
            &deleted,
            inserted,
            cursor_after,
            group,
            now,
        );
        if !merged {
            let record = EditRecord {
                start_char,
                deleted,
                inserted: inserted.to_owned(),
                cursor_before,
                anchor_before,
                cursor_after,
                anchor_after: None,
                group,
                timestamp: now,
            };
            self.undo_bytes += record.byte_len();
            self.undo.push(record);
            self.undo_seq = self.undo_seq.wrapping_add(1);
            self.trim_undo_history();
        }

        cursor_after
    }

    /// Replaces logical diff line range `range` with `replacement` text
    /// (normalized to this buffer's line ending), inserting line separators
    /// only where required to avoid fusing adjacent lines or `\r`+`\n` breaks.
    pub fn replace_line_range(
        &mut self,
        range: Range<usize>,
        replacement: &str,
        cursor_before: Pos,
        anchor_before: Option<Pos>,
    ) -> Pos {
        let total = self.diff_line_count();
        let start = range.start.min(total);
        let end = range.end.clamp(start, total);
        let eol = self.line_ending.as_str();
        let normalized = self.normalize_text_eols(replacement);

        let mut text = String::with_capacity(normalized.len() + 4);
        if start == total && total > 0 && !normalized.is_empty() && !rope_ends_with_eol(&self.rope)
        {
            text.push_str(eol);
        }
        text.push_str(&normalized);
        if !normalized.is_empty() && end < total && !ends_with_eol(&text) {
            text.push_str(eol);
        }

        let mut start_char = if start == 0 {
            0
        } else if start == total {
            self.rope.len_chars()
        } else {
            self.rope.line_to_char(start)
        };
        let end_char = if end == total {
            self.rope.len_chars()
        } else {
            self.rope.line_to_char(end)
        };

        // Prevent a standalone '\r' before `start_char` or a '\n' at `end_char`
        // from fusing across the edit boundary into a single CRLF line break.
        let prev_is_cr = start_char > 0 && self.rope.char(start_char - 1) == '\r';
        let next_is_lf = end_char < self.rope.len_chars() && self.rope.char(end_char) == '\n';
        if text.is_empty() {
            if prev_is_cr && next_is_lf {
                start_char -= 1;
                text.push('\n');
            }
        } else {
            if prev_is_cr && text.starts_with('\n') {
                text.insert(0, '\r');
            }
            if next_is_lf && text.ends_with('\r') {
                text.push('\n');
            }
        }

        let prev_rev = self.revision;
        self.replace_chars(
            start_char..end_char,
            &text,
            cursor_before,
            anchor_before,
            EditGroup::Discrete,
        );
        let landing = self.clamp_pos(Pos { line: start, col: 0 });
        if self.revision != prev_rev {
            if let Some(last) = self.undo.last_mut() {
                last.cursor_after = landing;
            }
        }
        landing
    }

    /// Returns a line-ending string suitable for inserting across `start..end`
    /// without fusing an adjacent standalone `\r` and `\n` into a single CRLF.
    pub fn eol_for_boundary(&self, start: usize, end: usize) -> &'static str {
        let eol = self.line_ending.as_str();
        let prev_is_cr = start > 0 && self.rope.char(start - 1) == '\r';
        let next_is_lf = end < self.rope.len_chars() && self.rope.char(end) == '\n';
        if (prev_is_cr && eol.starts_with('\n')) || (next_is_lf && eol.ends_with('\r')) {
            "\r\n"
        } else {
            eol
        }
    }

    /// Replaces the entire buffer with `replacement` (normalized to this buffer's
    /// line ending) as a single undoable edit whose redo cursor lands at the clamped
    /// `cursor_before`. Returns `None` when the normalized text is unchanged.
    pub fn replace_all_text(
        &mut self,
        replacement: &str,
        cursor_before: Pos,
        anchor_before: Option<Pos>,
    ) -> Option<Pos> {
        let normalized = self.normalize_text_eols(replacement);
        if self.rope == normalized.as_str() {
            return None;
        }
        let prev_rev = self.revision;
        let len_chars = self.rope.len_chars();
        self.replace_chars(
            0..len_chars,
            &normalized,
            cursor_before,
            anchor_before,
            EditGroup::Discrete,
        );
        let landing = self.clamp_pos(cursor_before);
        if self.revision != prev_rev {
            if let Some(last) = self.undo.last_mut() {
                last.cursor_after = landing;
            }
        }
        Some(landing)
    }

    pub fn undo(&mut self) -> Option<(Pos, Option<Pos>)> {
        let record = self.undo.pop()?;
        self.undo_bytes = self.undo_bytes.saturating_sub(record.byte_len());
        let ins_chars = record.inserted.chars().count();
        self.apply_rope_edit(
            record.start_char,
            record.start_char + ins_chars,
            &record.deleted,
        );
        let result = (record.cursor_before, record.anchor_before);
        self.redo.push(record);
        Some(result)
    }

    pub fn redo(&mut self) -> Option<(Pos, Option<Pos>)> {
        let record = self.redo.pop()?;
        let del_chars = record.deleted.chars().count();
        self.apply_rope_edit(
            record.start_char,
            record.start_char + del_chars,
            &record.inserted,
        );
        let result = (record.cursor_after, record.anchor_after);
        self.undo_bytes += record.byte_len();
        self.undo.push(record);
        self.trim_undo_history();
        Some(result)
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// Monotonic counter incremented whenever a distinct `EditRecord` is pushed
    /// (as opposed to coalescing into the top record).
    pub fn undo_seq(&self) -> u64 {
        self.undo_seq
    }

    pub fn clear_redo(&mut self) {
        self.redo.clear();
        if let Some(saved) = self.saved_undo_depth {
            if saved > self.undo.len() {
                self.saved_undo_depth = None;
            }
        }
    }

    /// Prevents the next edit from coalescing into the current top undo record so
    /// interleaved edits across multiple diff panes stay strictly chronological.
    pub fn break_undo_coalescing(&mut self) {
        if let Some(last) = self.undo.last_mut() {
            last.group = EditGroup::Discrete;
        }
    }

    pub fn prev_word_pos(&self, pos: Pos) -> Pos {
        let mut idx = self.pos_to_char(pos);
        if idx == 0 {
            return Pos::default();
        }
        let prev = self.rope.char(idx - 1);
        let target_class = char_class(prev);
        idx -= 1;
        while idx > 0 && char_class(self.rope.char(idx - 1)) == target_class {
            idx -= 1;
        }
        self.char_to_pos(idx)
    }

    pub fn next_word_pos(&self, pos: Pos) -> Pos {
        let len = self.rope.len_chars();
        let mut idx = self.pos_to_char(pos);
        if idx >= len {
            return self.end_pos();
        }
        let target_class = char_class(self.rope.char(idx));
        idx += 1;
        while idx < len && char_class(self.rope.char(idx)) == target_class {
            idx += 1;
        }
        self.char_to_pos(idx)
    }

    /// Indents (`indent == true`) or unindents (`indent == false`) every logical
    /// line spanned by `cursor_before`/`anchor_before` as a single undoable edit,
    /// returning the updated `(cursor, anchor)` or `None` if no line changed.
    pub fn indent_lines(
        &mut self,
        cursor_before: Pos,
        anchor_before: Option<Pos>,
        indent: bool,
        insert_spaces_for_tabs: bool,
        tab_width: usize,
    ) -> Option<(Pos, Option<Pos>)> {
        let tab_width = tab_width.max(1);
        let cursor_clamped = self.clamp_pos(cursor_before);
        let anchor_clamped = anchor_before.map(|a| self.clamp_pos(a));
        let has_selection = anchor_clamped.is_some_and(|a| a != cursor_clamped);
        let (sel_start, sel_end) = match anchor_clamped {
            Some(a) if a != cursor_clamped => {
                if a <= cursor_clamped {
                    (a, cursor_clamped)
                } else {
                    (cursor_clamped, a)
                }
            }
            _ => (cursor_clamped, cursor_clamped),
        };

        let first_line = sel_start.line;
        let last_line = if has_selection && sel_end.line > sel_start.line && sel_end.col == 0 {
            sel_end.line - 1
        } else {
            sel_end.line
        };

        let unit = if insert_spaces_for_tabs {
            " ".repeat(tab_width)
        } else {
            "\t".to_owned()
        };
        let unit_chars = unit.chars().count() as isize;
        let multi_line = first_line < last_line;

        let start_char = self.rope.line_to_char(first_line);
        let end_char = self.rope.line_to_char(last_line) + self.line_len_chars(last_line);
        let mut replacement = String::with_capacity(
            (end_char.saturating_sub(start_char)) + (last_line - first_line + 1) * tab_width,
        );
        let mut deltas = Vec::with_capacity(last_line - first_line + 1);
        let mut any_changed = false;

        for line in first_line..=last_line {
            let content = self.line_text(line);
            let delta = if indent {
                if multi_line && content.is_empty() {
                    0
                } else {
                    replacement.push_str(&unit);
                    replacement.push_str(&content);
                    any_changed = true;
                    unit_chars
                }
            } else {
                let removed = if content.starts_with('\t') {
                    1
                } else {
                    content
                        .chars()
                        .take(tab_width)
                        .take_while(|&c| c == ' ')
                        .count()
                };
                if removed > 0 {
                    replacement.push_str(&content[removed..]);
                    any_changed = true;
                    -(removed as isize)
                } else {
                    replacement.push_str(&content);
                    0
                }
            };
            deltas.push(delta);

            if line < last_line {
                let raw = self.rope.line(line);
                let content_len = self.line_len_chars(line);
                for chunk in raw.slice(content_len..).chunks() {
                    replacement.push_str(chunk);
                }
            }
        }

        if !any_changed {
            return None;
        }

        let prev_rev = self.revision;
        self.replace_chars(
            start_char..end_char,
            &replacement,
            cursor_before,
            anchor_before,
            EditGroup::Discrete,
        );

        let adjust_pos = |pos: Pos, is_sel_start: bool| -> Pos {
            if pos.line < first_line || pos.line > last_line {
                return self.clamp_pos(pos);
            }
            let delta = deltas[pos.line - first_line];
            let new_col = if is_sel_start && pos.col == 0 && delta > 0 {
                0
            } else {
                (pos.col as isize + delta).max(0) as usize
            };
            let max_col = self.line_len_chars(pos.line);
            Pos {
                line: pos.line,
                col: new_col.min(max_col),
            }
        };

        let cursor_is_start = has_selection && cursor_clamped < anchor_clamped.unwrap();
        let anchor_is_start = has_selection && anchor_clamped.unwrap() < cursor_clamped;
        let cursor_after = adjust_pos(cursor_clamped, cursor_is_start);
        let anchor_after = anchor_clamped.map(|a| adjust_pos(a, anchor_is_start));

        if self.revision != prev_rev {
            if let Some(last) = self.undo.last_mut() {
                last.cursor_after = cursor_after;
                last.anchor_after = anchor_after;
            }
        }
        Some((cursor_after, anchor_after))
    }

    pub fn word_bounds_at(&self, pos: Pos) -> (Pos, Pos) {
        let clamped = self.clamp_pos(pos);
        let text = self.line_text(clamped.line);
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() {
            return (clamped, clamped);
        }
        let pivot = clamped.col.min(chars.len() - 1);
        word_bounds_from_pivot(&chars, clamped.line, pivot)
    }

    /// Selects the identifier/word at `pos`, preferring an adjacent word character
    /// immediately to the left when `pos` sits right after a word (e.g. `foo| bar`
    /// or end-of-line `foo|`), and falling back to `word_bounds_at` otherwise.
    pub fn select_word_bounds_at(&self, pos: Pos) -> (Pos, Pos) {
        let clamped = self.clamp_pos(pos);
        let text = self.line_text(clamped.line);
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() {
            return (clamped, clamped);
        }
        let pivot = if clamped.col < chars.len() && char_class(chars[clamped.col]) == 1 {
            clamped.col
        } else if clamped.col > 0 && char_class(chars[clamped.col - 1]) == 1 {
            clamped.col - 1
        } else {
            clamped.col.min(chars.len() - 1)
        };
        word_bounds_from_pivot(&chars, clamped.line, pivot)
    }

    pub fn find_next(
        &self,
        query: &str,
        from: Pos,
        case_sensitive: bool,
        backwards: bool,
    ) -> Option<(Pos, Pos)> {
        if query.is_empty() {
            return None;
        }
        let line_count = self.editor_line_count();
        let needle_lower = (!case_sensitive && !query.is_ascii()).then(|| query.to_lowercase());
        let from = self.clamp_pos(from);

        for step in 0..=line_count {
            let line = if backwards {
                (from.line + line_count - (step % line_count)) % line_count
            } else {
                (from.line + step) % line_count
            };
            let start_bound = match (step, backwards) {
                (0, false) => StartBound::AtOrAfter(from.col),
                (s, false) if s == line_count => StartBound::Before(from.col),
                (0, true) => StartBound::Before(from.col),
                (s, true) if s == line_count => StartBound::AtOrAfter(from.col),
                _ => StartBound::Any,
            };
            let raw = self.line_text(line);
            if let Some((col_start, col_end)) = find_in_line(
                &raw,
                query,
                needle_lower.as_deref(),
                start_bound,
                case_sensitive,
                backwards,
            ) {
                return Some((
                    Pos {
                        line,
                        col: col_start,
                    },
                    Pos {
                        line,
                        col: col_end,
                    },
                ));
            }
        }
        None
    }

    /// Replaces every non-overlapping match of `query` in the buffer with
    /// `replacement` as a single discrete undoable edit, returning `(count, cursor_after)`.
    pub fn replace_all(
        &mut self,
        query: &str,
        replacement: &str,
        case_sensitive: bool,
        cursor_before: Pos,
        anchor_before: Option<Pos>,
    ) -> (usize, Pos) {
        if query.is_empty() {
            return (0, cursor_before);
        }
        let line_count = self.editor_line_count();
        let needle_lower = (!case_sensitive && !query.is_ascii()).then(|| query.to_lowercase());
        let mut matches: Vec<Range<usize>> = Vec::new();
        let mut line_matches: Vec<(usize, usize)> = Vec::new();
        for line in 0..line_count {
            let raw = self.line_text(line);
            if raw.is_empty() {
                continue;
            }
            line_matches.clear();
            find_all_in_line(&raw, query, needle_lower.as_deref(), case_sensitive, &mut line_matches);
            if !line_matches.is_empty() {
                let line_char_start = self.rope.line_to_char(line);
                for &(col_start, col_end) in &line_matches {
                    matches.push((line_char_start + col_start)..(line_char_start + col_end));
                }
            }
        }
        if matches.is_empty() {
            return (0, cursor_before);
        }
        let normalized_repl = normalize_eols(replacement, self.line_ending);
        let first_start = matches.first().unwrap().start;
        let last_end = matches.last().unwrap().end;
        let mut spliced = String::new();
        let mut cursor_char = first_start;
        for m in &matches {
            if m.start > cursor_char {
                for chunk in self.rope.slice(cursor_char..m.start).chunks() {
                    spliced.push_str(chunk);
                }
            }
            spliced.push_str(&normalized_repl);
            cursor_char = m.end;
        }
        let count = matches.len();
        let prev_rev = self.revision;
        let after = self.replace_chars(
            first_start..last_end,
            &spliced,
            cursor_before,
            anchor_before,
            EditGroup::Discrete,
        );
        if self.revision == prev_rev {
            return (0, cursor_before);
        }
        (count, after)
    }

    pub fn normalize_text_eols(&self, text: &str) -> String {
        normalize_eols(text, self.line_ending)
    }

    pub fn estimate_max_line_cols(&self, sample_lines: usize) -> usize {
        let limit = self.editor_line_count().min(sample_lines);
        let mut max_cols = 0usize;
        for line in 0..limit {
            max_cols = max_cols.max(self.line_len_chars(line));
        }
        max_cols
    }

    fn try_coalesce_edit(
        &mut self,
        start_char: usize,
        deleted: &str,
        inserted: &str,
        cursor_after: Pos,
        group: EditGroup,
        now: Instant,
    ) -> bool {
        if group == EditGroup::Discrete || self.saved_undo_depth == Some(self.undo.len()) {
            return false;
        }
        let Some(last) = self.undo.last_mut() else {
            return false;
        };
        if last.group != group || now.duration_since(last.timestamp) > COALESCE_WINDOW {
            return false;
        }
        let last_ins_chars = last.inserted.chars().count();
        match group {
            EditGroup::InsertWord
                if deleted.is_empty() && start_char == last.start_char + last_ins_chars =>
            {
                last.inserted.push_str(inserted);
                self.undo_bytes += inserted.len();
            }
            EditGroup::DeleteBack
                if inserted.is_empty()
                    && start_char + deleted.chars().count() == last.start_char =>
            {
                last.deleted.insert_str(0, deleted);
                last.start_char = start_char;
                self.undo_bytes += deleted.len();
            }
            EditGroup::DeleteForward if inserted.is_empty() && start_char == last.start_char => {
                last.deleted.push_str(deleted);
                self.undo_bytes += deleted.len();
            }
            _ => return false,
        }
        last.cursor_after = cursor_after;
        last.timestamp = now;
        self.trim_undo_history();
        true
    }

    fn trim_undo_history(&mut self) {
        while self.undo.len() > 1
            && (self.undo.len() > MAX_UNDO_ENTRIES || self.undo_bytes > MAX_UNDO_BYTES)
        {
            let removed = self.undo.remove(0);
            self.undo_bytes = self.undo_bytes.saturating_sub(removed.byte_len());
            self.saved_undo_depth = self.saved_undo_depth.and_then(|d| d.checked_sub(1));
        }
    }

    fn apply_rope_edit(&mut self, start_char: usize, end_char: usize, inserted: &str) {
        let old_line_count = self.editor_line_count();
        let mut start_line = self.rope.char_to_line(start_char);
        // Editing immediately after a CR can split or fuse a CRLF sequence on the preceding line.
        if start_char > 0 && self.rope.char(start_char - 1) == '\r' {
            start_line = start_line.saturating_sub(1);
        }
        let old_end_line = (self.rope.char_to_line(end_char) + 1).min(old_line_count);
        self.rope.remove(start_char..end_char);
        if !inserted.is_empty() {
            self.rope.insert(start_char, inserted);
        }
        let new_line_count = self.editor_line_count();
        let line_delta = new_line_count as isize - old_line_count as isize;
        let new_end_line =
            (old_end_line as isize + line_delta).clamp(start_line as isize, new_line_count as isize)
                as usize;
        self.bump_revision(
            start_line,
            LineEditSpan {
                start_line,
                old_end_line,
                new_end_line,
            },
        );
    }

    fn bump_revision(&mut self, affected_line: usize, span: LineEditSpan) {
        self.revision = self.revision.wrapping_add(1);
        self.last_edit = Some((self.revision, span));
        self.dirty_syntax_from = Some(match self.dirty_syntax_from {
            Some(prev) => prev.min(affected_line),
            None => affected_line,
        });
    }
}

pub fn diff_line_count_of_rope(rope: &Rope) -> usize {
    if rope.len_bytes() == 0 {
        return 0;
    }
    let lines = rope.len_lines();
    if lines > 0 && rope.line(lines - 1).len_bytes() == 0 {
        lines - 1
    } else {
        lines
    }
}

pub fn strip_eol(s: &str) -> &str {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_suffix('\r').unwrap_or(s)
}

fn ends_with_eol(s: &str) -> bool {
    s.ends_with('\n') || s.ends_with('\r')
}

fn rope_ends_with_eol(rope: &Rope) -> bool {
    let len = rope.len_chars();
    if len == 0 {
        return false;
    }
    matches!(rope.char(len - 1), '\n' | '\r')
}

fn detect_line_ending(rope: &Rope) -> LineEnding {
    let total = rope.len_chars();
    let limit = total.min(EOL_PROBE_CHARS);
    // Peek one extra character past the probe window so a CRLF straddling the boundary
    // is not misclassified as a lone CR.
    let mut chars = rope.slice(..total.min(limit + 1)).chars().peekable();
    for _ in 0..limit {
        let Some(ch) = chars.next() else {
            break;
        };
        if ch == '\r' {
            return if chars.peek() == Some(&'\n') {
                LineEnding::CrLf
            } else {
                LineEnding::Cr
            };
        }
        if ch == '\n' {
            return LineEnding::Lf;
        }
    }
    LineEnding::Lf
}

fn char_class(ch: char) -> u8 {
    if ch.is_whitespace() {
        0
    } else if ch.is_alphanumeric() || ch == '_' {
        1
    } else {
        2
    }
}

fn word_bounds_from_pivot(chars: &[char], line: usize, pivot: usize) -> (Pos, Pos) {
    let cls = char_class(chars[pivot]);
    let mut start = pivot;
    while start > 0 && char_class(chars[start - 1]) == cls {
        start -= 1;
    }
    let mut end = pivot + 1;
    while end < chars.len() && char_class(chars[end]) == cls {
        end += 1;
    }
    (Pos { line, col: start }, Pos { line, col: end })
}

pub fn read_chunk_full(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

pub fn rope_slice_stripped(slice: RopeSlice<'_>) -> Cow<'_, str> {
    match Cow::from(slice) {
        Cow::Borrowed(s) => Cow::Borrowed(strip_eol(s)),
        Cow::Owned(mut s) => {
            let trimmed_len = strip_eol(&s).len();
            s.truncate(trimmed_len);
            Cow::Owned(s)
        }
    }
}

pub fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut pos = idx.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

pub fn char_to_byte_idx(s: &str, char_col: usize) -> usize {
    s.char_indices()
        .nth(char_col)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len())
}

#[derive(Clone, Copy)]
enum StartBound {
    Any,
    AtOrAfter(usize),
    Before(usize),
}

impl StartBound {
    fn accepts(self, col: usize) -> bool {
        match self {
            Self::Any => true,
            Self::AtOrAfter(limit) => col >= limit,
            Self::Before(limit) => col < limit,
        }
    }
}

/// Returns `true` when `text` matches `query` in full using the same case-folding
/// rules as `TextBuffer::find_next`.
pub fn text_matches_query(text: &str, query: &str, case_sensitive: bool) -> bool {
    if query.is_empty() {
        return false;
    }
    let needle_lower = (!case_sensitive && !query.is_ascii()).then(|| query.to_lowercase());
    find_in_line(
        text,
        query,
        needle_lower.as_deref(),
        StartBound::AtOrAfter(0),
        case_sensitive,
        false,
    ) == Some((0, text.chars().count()))
}

fn normalize_eols(text: &str, line_ending: LineEnding) -> String {
    if !text.contains('\r') && !text.contains('\n') {
        return text.to_owned();
    }
    let eol = line_ending.as_str();
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push_str(eol);
        } else if ch == '\n' {
            out.push_str(eol);
        } else {
            out.push(ch);
        }
    }
    out
}

fn find_all_in_line(
    raw: &str,
    query: &str,
    needle_lower: Option<&str>,
    case_sensitive: bool,
    out: &mut Vec<(usize, usize)>,
) {
    if query.is_empty() || raw.is_empty() {
        return;
    }
    if case_sensitive {
        let q_chars = query.chars().count();
        let mut prev_byte = 0usize;
        let mut prev_col = 0usize;
        for (byte_start, _) in raw.match_indices(query) {
            prev_col += raw[prev_byte..byte_start].chars().count();
            prev_byte = byte_start;
            out.push((prev_col, prev_col + q_chars));
        }
        return;
    }
    if raw.is_ascii() && query.is_ascii() {
        let rb = raw.as_bytes();
        let qb = query.as_bytes();
        let mut i = 0usize;
        while i + qb.len() <= rb.len() {
            if rb[i..i + qb.len()].eq_ignore_ascii_case(qb) {
                out.push((i, i + qb.len()));
                i += qb.len();
            } else {
                i += 1;
            }
        }
        return;
    }
    let needle_owned;
    let needle = match needle_lower {
        Some(n) => n,
        None => {
            needle_owned = query.to_lowercase();
            &needle_owned
        }
    };
    let mut lower = String::with_capacity(raw.len());
    let mut byte_to_raw_char: Vec<Option<usize>> = Vec::with_capacity(raw.len() + 1);
    let mut raw_char_count = 0usize;
    for ch in raw.chars() {
        let start_len = lower.len();
        for lc in ch.to_lowercase() {
            lower.push(lc);
        }
        byte_to_raw_char.resize(lower.len(), None);
        byte_to_raw_char[start_len] = Some(raw_char_count);
        raw_char_count += 1;
    }
    byte_to_raw_char.push(Some(raw_char_count));

    let mut min_col = 0usize;
    for (byte_start, matched) in lower.match_indices(needle) {
        let byte_end = byte_start + matched.len();
        let (Some(col_start), Some(col_end)) =
            (byte_to_raw_char[byte_start], byte_to_raw_char[byte_end])
        else {
            continue;
        };
        if col_start >= min_col && col_end > col_start {
            out.push((col_start, col_end));
            min_col = col_end;
        }
    }
}

fn find_in_line(
    raw: &str,
    query: &str,
    needle_lower: Option<&str>,
    bound: StartBound,
    case_sensitive: bool,
    backwards: bool,
) -> Option<(usize, usize)> {
    if case_sensitive {
        let q_chars = query.chars().count();
        let mut prev_byte = 0usize;
        let mut prev_col = 0usize;
        let mut best = None;
        for (byte_start, _) in raw.match_indices(query) {
            prev_col += raw[prev_byte..byte_start].chars().count();
            prev_byte = byte_start;
            let col_start = prev_col;
            if bound.accepts(col_start) {
                best = Some((col_start, col_start + q_chars));
                if !backwards {
                    break;
                }
            }
        }
        return best;
    }
    if raw.is_ascii() && query.is_ascii() {
        let rb = raw.as_bytes();
        let qb = query.as_bytes();
        if qb.len() > rb.len() {
            return None;
        }
        let max_start = rb.len() - qb.len();
        let matches_at = |i: usize| rb[i..i + qb.len()].eq_ignore_ascii_case(qb);
        return if backwards {
            (0..=max_start)
                .rev()
                .find(|&i| bound.accepts(i) && matches_at(i))
                .map(|i| (i, i + qb.len()))
        } else {
            (0..=max_start)
                .find(|&i| bound.accepts(i) && matches_at(i))
                .map(|i| (i, i + qb.len()))
        };
    }
    let needle_owned;
    let needle = match needle_lower {
        Some(n) => n,
        None => {
            needle_owned = query.to_lowercase();
            &needle_owned
        }
    };
    let mut lower = String::with_capacity(raw.len());
    let mut byte_to_raw_char: Vec<Option<usize>> = Vec::with_capacity(raw.len() + 1);
    let mut raw_char_count = 0usize;
    for ch in raw.chars() {
        let start_len = lower.len();
        for lc in ch.to_lowercase() {
            lower.push(lc);
        }
        byte_to_raw_char.resize(lower.len(), None);
        byte_to_raw_char[start_len] = Some(raw_char_count);
        raw_char_count += 1;
    }
    byte_to_raw_char.push(Some(raw_char_count));

    let mut best = None;
    for (byte_start, matched) in lower.match_indices(needle) {
        let byte_end = byte_start + matched.len();
        let (Some(col_start), Some(col_end)) =
            (byte_to_raw_char[byte_start], byte_to_raw_char[byte_end])
        else {
            continue;
        };
        if bound.accepts(col_start) {
            best = Some((col_start, col_end));
            if !backwards {
                break;
            }
        }
    }
    best
}

/// Atomically writes `path` via a sibling temporary file, resolving symlinks
/// before choosing the parent directory so targets and permissions are preserved.
pub fn write_file_atomic(
    path: &Path,
    create_parents: bool,
    write_fn: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let target = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => match fs::canonicalize(path) {
            Ok(resolved) => resolved,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let link = fs::read_link(path)?;
                if link.is_absolute() {
                    link
                } else {
                    path.parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."))
                        .join(link)
                }
            }
            Err(err) => return Err(err),
        },
        _ => path.to_path_buf(),
    };
    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if create_parents {
        fs::create_dir_all(parent)?;
    }
    let (tmp_path, file) = create_sibling_temp(parent)?;
    let write_result = (|| -> io::Result<()> {
        if let Some(perms) = existing_perms {
            file.set_permissions(perms)?;
        }
        let mut writer = BufWriter::new(file);
        write_fn(&mut writer)?;
        writer.flush()?;
        writer.into_inner().map_err(io::IntoInnerError::into_error)?.sync_all()?;
        fs::rename(&tmp_path, &target)?;
        // Best-effort parent directory fsync so the directory entry rename is durable across power loss.
        #[cfg(unix)]
        if let Ok(dir_file) = File::open(parent) {
            let _ = dir_file.sync_all();
        }
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn create_sibling_temp(dir: &Path) -> io::Result<(PathBuf, File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".contra-tmp-{pid}-{seq}"));
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Unable to allocate unique temporary save file",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_line_count_handles_trailing_newlines() {
        assert_eq!(TextBuffer::from_str_content("").diff_line_count(), 0);
        assert_eq!(TextBuffer::from_str_content("a").diff_line_count(), 1);
        assert_eq!(TextBuffer::from_str_content("a\n").diff_line_count(), 1);
        assert_eq!(TextBuffer::from_str_content("\n").diff_line_count(), 1);
        assert_eq!(TextBuffer::from_str_content("a\nb").diff_line_count(), 2);
        assert_eq!(TextBuffer::from_str_content("a\nb\n").diff_line_count(), 2);
        assert_eq!(TextBuffer::from_str_content("a\r\nb\r\n").diff_line_count(), 2);
    }

    #[test]
    fn replace_line_range_preserves_boundaries_and_round_trips_undo() {
        let mut buf = TextBuffer::from_str_content("one\ntwo");
        buf.replace_line_range(2..2, "three", Pos::default(), None);
        assert_eq!(buf.rope().to_string(), "one\ntwo\nthree");
        assert!(buf.is_dirty());

        buf.replace_line_range(1..1, "mid", Pos::default(), None);
        assert_eq!(buf.rope().to_string(), "one\nmid\ntwo\nthree");

        buf.replace_line_range(3..4, "", Pos::default(), None);
        assert_eq!(buf.rope().to_string(), "one\nmid\ntwo\n");

        buf.undo();
        buf.undo();
        buf.undo();
        assert_eq!(buf.rope().to_string(), "one\ntwo");
        assert!(!buf.is_dirty());

        buf.redo();
        assert_eq!(buf.rope().to_string(), "one\ntwo\nthree");
        assert!(buf.is_dirty());
    }

    #[test]
    fn replace_line_range_preserves_crlf_separator() {
        let mut buf = TextBuffer::from_str_content("a\r\nb");
        assert_eq!(buf.line_ending(), LineEnding::CrLf);
        buf.replace_line_range(2..2, "c", Pos::default(), None);
        assert_eq!(buf.rope().to_string(), "a\r\nb\r\nc");
    }

    #[test]
    fn empty_buffer_insert_and_delete() {
        let mut buf = TextBuffer::new();
        buf.replace_line_range(0..0, "hello\n", Pos::default(), None);
        assert_eq!(buf.rope().to_string(), "hello\n");
        buf.replace_line_range(0..1, "", Pos::default(), None);
        assert_eq!(buf.rope().to_string(), "");
    }

    #[test]
    fn binary_and_invalid_utf8_detection() {
        let bin = TextBuffer::from_bytes(b"abc\0def");
        assert!(bin.read_only);
        assert!(bin.notice.is_some());

        let latin1 = TextBuffer::from_bytes(&[0x66, 0x6f, 0x6f, 0xff]);
        assert!(latin1.read_only);
        assert!(latin1.notice.is_some());
        assert_eq!(latin1.buffer.rope().to_string(), "foo\u{FFFD}");
    }

    #[test]
    fn find_next_wraps_forward_and_backward() {
        let buf = TextBuffer::from_str_content("Alpha beta\nbeta GAMMA\nalpha");
        let m1 = buf.find_next("beta", Pos { line: 0, col: 0 }, true, false);
        assert_eq!(m1, Some((Pos { line: 0, col: 6 }, Pos { line: 0, col: 10 })));
        let m2 = buf.find_next("alpha", Pos { line: 2, col: 1 }, false, false);
        assert_eq!(m2, Some((Pos { line: 0, col: 0 }, Pos { line: 0, col: 5 })));
        let m3 = buf.find_next("gamma", Pos { line: 0, col: 0 }, false, true);
        assert_eq!(m3, Some((Pos { line: 1, col: 5 }, Pos { line: 1, col: 10 })));
    }

    #[test]
    fn find_next_wraps_across_cursor_and_maps_unicode_case_expansion() {
        let ascii = TextBuffer::from_str_content("foobar");
        assert_eq!(
            ascii.find_next("oba", Pos { line: 0, col: 3 }, true, false),
            Some((Pos { line: 0, col: 2 }, Pos { line: 0, col: 5 }))
        );
        assert_eq!(
            ascii.find_next("oba", Pos { line: 0, col: 2 }, true, true),
            Some((Pos { line: 0, col: 2 }, Pos { line: 0, col: 5 }))
        );

        let unicode = TextBuffer::from_str_content("İabc");
        assert_eq!(
            unicode.find_next("ABC", Pos { line: 0, col: 0 }, false, false),
            Some((Pos { line: 0, col: 1 }, Pos { line: 0, col: 4 }))
        );
    }

    #[test]
    fn form_feed_does_not_split_rope_lines() {
        let buf = TextBuffer::from_str_content("a\x0cb\n");
        assert_eq!(buf.diff_line_count(), 1);
        assert_eq!(buf.line_len_chars(0), 3);
    }

    #[test]
    fn replace_all_is_non_overlapping_single_undo_and_matches_query() {
        let mut buf = TextBuffer::from_str_content("aaa\r\nAA b\r\n");
        let (count, _) = buf.replace_all("aa", "x\ny", false, Pos::default(), None);
        assert_eq!(count, 2);
        assert_eq!(buf.rope().to_string(), "x\r\nya\r\nx\r\ny b\r\n");
        assert!(buf.undo().is_some());
        assert_eq!(buf.rope().to_string(), "aaa\r\nAA b\r\n");
        assert!(!buf.can_undo());

        assert!(text_matches_query("Hello", "hello", false));
        assert!(!text_matches_query("Hello", "hello", true));
        assert!(!text_matches_query("Hello world", "hello", false));

        // No-op replace leaves buffer untouched and produces no undo record.
        let mut noop = TextBuffer::from_str_content("foo foo\n");
        let (noop_count, _) = noop.replace_all("foo", "foo", true, Pos::default(), None);
        assert_eq!(noop_count, 0);
        assert!(!noop.can_undo());

        // Unicode case-insensitive replace_all and text_matches_query (including 'İ' expansion).
        let mut uni = TextBuffer::from_str_content("İabc CAFÉ café\n");
        let (u_count, _) = uni.replace_all("café", "tea", false, Pos::default(), None);
        assert_eq!(u_count, 2);
        assert_eq!(uni.rope().to_string(), "İabc tea tea\n");
        assert!(text_matches_query("CAFÉ", "café", false));
        assert!(text_matches_query("İabc", "i\u{307}ABC", false));
    }

    #[test]
    fn cr_only_files_detect_and_preserve_cr_line_endings() {
        let mut buf = TextBuffer::from_str_content("first\rsecond");
        assert_eq!(buf.line_ending(), LineEnding::Cr);
        assert_eq!(buf.normalize_text_eols("a\r\nb\nc\rd"), "a\rb\rc\rd");
        buf.replace_line_range(2..2, "third", Pos::default(), None);
        assert_eq!(buf.rope().to_string(), "first\rsecond\rthird");

        // A CRLF straddling the EOL_PROBE_CHARS boundary must still detect as CrLf.
        let mut boundary = "a".repeat(EOL_PROBE_CHARS - 1);
        boundary.push_str("\r\nnext");
        let crlf_buf = TextBuffer::from_str_content(&boundary);
        assert_eq!(crlf_buf.line_ending(), LineEnding::CrLf);
    }

    #[test]
    fn disk_stamp_detects_modifications_creations_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.txt");

        let missing = DiskStamp::from_path(&path);
        assert_eq!(missing, DiskStamp::Missing);
        assert!(!missing.differs_from_path(&path));

        fs::write(&path, "hello").unwrap();
        assert!(missing.differs_from_path(&path));

        let loaded = TextBuffer::load_from_path(&path).unwrap();
        assert!(matches!(loaded.disk_stamp, DiskStamp::Present(_)));
        assert!(!loaded.disk_stamp.differs_from_path(&path));

        // Different size is immediately detected.
        fs::write(&path, "hello world").unwrap();
        assert!(loaded.disk_stamp.differs_from_path(&path));

        // Atomic replacement of same length changes inode on Unix.
        let stamp_before_atomic = DiskStamp::from_path(&path);
        write_file_atomic(&path, false, |w| w.write_all(b"HELLO WORLD")).unwrap();
        #[cfg(unix)]
        assert!(stamp_before_atomic.differs_from_path(&path));

        // Deletion is detected.
        let stamp_before_del = DiskStamp::from_path(&path);
        fs::remove_file(&path).unwrap();
        assert!(stamp_before_del.differs_from_path(&path));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_fifo_loads_in_single_pass_with_lossy_notice() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("input.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo should be available on Unix");
        assert!(status.success());

        let writer_path = fifo.clone();
        let handle = std::thread::spawn(move || {
            let mut f = File::create(&writer_path).unwrap();
            f.write_all(b"alpha\xffbeta\n").unwrap();
        });

        let outcome = TextBuffer::load_from_path(&fifo).unwrap();
        handle.join().unwrap();
        assert!(outcome.read_only);
        assert!(outcome.notice.is_some());
        assert_eq!(outcome.disk_stamp, DiskStamp::Untracked);
        assert_eq!(outcome.buffer.rope().to_string(), "alpha\u{FFFD}beta\n");

        // Valid UTF-8 FIFO also opens read-only because non-regular streams cannot be saved in place.
        let writer_path2 = fifo.clone();
        let handle2 = std::thread::spawn(move || {
            let mut f = File::create(&writer_path2).unwrap();
            f.write_all(b"plain utf8\n").unwrap();
        });
        let utf8_outcome = TextBuffer::load_from_path(&fifo).unwrap();
        handle2.join().unwrap();
        assert!(utf8_outcome.read_only);
        assert!(utf8_outcome.notice.is_some());
        assert_eq!(utf8_outcome.disk_stamp, DiskStamp::Untracked);
        assert_eq!(utf8_outcome.buffer.rope().to_string(), "plain utf8\n");
    }

    #[test]
    fn case_sensitive_multibyte_find_next_and_undo_redo_bounds() {
        let mut buf = TextBuffer::from_str_content("αβγ foo δϵζ foo ηθι");
        assert_eq!(
            buf.find_next("foo", Pos { line: 0, col: 0 }, true, false),
            Some((Pos { line: 0, col: 4 }, Pos { line: 0, col: 7 }))
        );
        assert_eq!(
            buf.find_next("foo", Pos { line: 0, col: 7 }, true, false),
            Some((Pos { line: 0, col: 12 }, Pos { line: 0, col: 15 }))
        );
        assert_eq!(
            buf.find_next("foo", Pos { line: 0, col: 15 }, true, true),
            Some((Pos { line: 0, col: 12 }, Pos { line: 0, col: 15 }))
        );
        assert_eq!(
            buf.find_next("foo", Pos { line: 0, col: 12 }, true, true),
            Some((Pos { line: 0, col: 4 }, Pos { line: 0, col: 7 }))
        );

        let (count, _) = buf.replace_all("foo", "bar", true, Pos::default(), None);
        assert_eq!(count, 2);
        assert_eq!(buf.rope().to_string(), "αβγ bar δϵζ bar ηθι");
        assert!(buf.can_undo());
        assert!(!buf.can_redo());

        assert!(buf.undo().is_some());
        assert_eq!(buf.rope().to_string(), "αβγ foo δϵζ foo ηθι");
        assert!(!buf.can_undo());
        assert!(buf.can_redo());
        assert!(buf.undo().is_none());

        assert!(buf.redo().is_some());
        assert_eq!(buf.rope().to_string(), "αβγ bar δϵζ bar ηθι");
        assert!(buf.can_undo());
        assert!(!buf.can_redo());
        assert!(buf.redo().is_none());
    }

    #[test]
    fn indent_lines_handles_spaces_tabs_multiline_selection_and_undo() {
        let mut buf = TextBuffer::from_str_content("alpha\r\n\r\nbeta\r\ngamma\r\n");
        // Selection ending at col 0 of line 3 covers lines 0..=2 and skips the blank line 1.
        let (cur, anc) = buf
            .indent_lines(
                Pos { line: 3, col: 0 },
                Some(Pos { line: 0, col: 0 }),
                true,
                true,
                4,
            )
            .unwrap();
        assert_eq!(buf.rope().to_string(), "    alpha\r\n\r\n    beta\r\ngamma\r\n");
        assert_eq!(anc, Some(Pos { line: 0, col: 0 }));
        assert_eq!(cur, Pos { line: 3, col: 0 });

        // Unindent removes up to tab_width spaces and restores the original text as one undoable step.
        let (cur2, anc2) = buf
            .indent_lines(cur, anc, false, true, 4)
            .unwrap();
        assert_eq!(buf.rope().to_string(), "alpha\r\n\r\nbeta\r\ngamma\r\n");
        assert_eq!(anc2, Some(Pos { line: 0, col: 0 }));
        assert_eq!(cur2, Pos { line: 3, col: 0 });

        // Unindenting already flush-left lines is a no-op (no extra undo entry).
        let undo_before = buf.undo_len();
        assert_eq!(buf.indent_lines(cur2, anc2, false, true, 4), None);
        assert_eq!(buf.undo_len(), undo_before);

        // Tab mode indents with '\t' and Shift+Tab removes a leading '\t' or partial spaces.
        let mut tab_buf = TextBuffer::from_str_content("  one\n\ttwo\n");
        let (c_t, a_t) = tab_buf
            .indent_lines(
                Pos { line: 1, col: 4 },
                Some(Pos { line: 0, col: 3 }),
                true,
                false,
                4,
            )
            .unwrap();
        assert_eq!(tab_buf.rope().to_string(), "\t  one\n\t\ttwo\n");
        assert_eq!(a_t, Some(Pos { line: 0, col: 4 }));
        assert_eq!(c_t, Pos { line: 1, col: 5 });

        let (c_u, a_u) = tab_buf.indent_lines(c_t, a_t, false, false, 4).unwrap();
        assert_eq!(tab_buf.rope().to_string(), "  one\n\ttwo\n");
        assert_eq!(a_u, Some(Pos { line: 0, col: 3 }));
        assert_eq!(c_u, Pos { line: 1, col: 4 });

        // Single undo restores the indented state and selection.
        let (u_cur, u_anc) = tab_buf.undo().unwrap();
        assert_eq!(tab_buf.rope().to_string(), "\t  one\n\t\ttwo\n");
        assert_eq!(u_cur, c_t);
        assert_eq!(u_anc, a_t);

        // Single redo reapplies the unindent and selection.
        let (r_cur, r_anc) = tab_buf.redo().unwrap();
        assert_eq!(tab_buf.rope().to_string(), "  one\n\ttwo\n");
        assert_eq!(r_cur, c_u);
        assert_eq!(r_anc, a_u);

        // Reverse selection (anchor > cursor), lone '\r' endings, multibyte UTF-8,
        // partial-space unindent, and tab_width == 0 guard.
        let mut edge_buf = TextBuffer::from_str_content("  αβ\r   γδ\r");
        let (rev_cur, rev_anc) = edge_buf
            .indent_lines(
                Pos { line: 0, col: 0 },
                Some(Pos { line: 1, col: 4 }),
                true,
                true,
                0, // clamps to 1
            )
            .unwrap();
        assert_eq!(edge_buf.rope().to_string(), "   αβ\r    γδ\r");
        assert_eq!(rev_cur, Pos { line: 0, col: 0 });
        assert_eq!(rev_anc, Some(Pos { line: 1, col: 5 }));

        let (un_cur, un_anc) = edge_buf
            .indent_lines(rev_cur, rev_anc, false, true, 4)
            .unwrap();
        assert_eq!(edge_buf.rope().to_string(), "αβ\rγδ\r");
        assert_eq!(un_cur, Pos { line: 0, col: 0 });
        assert_eq!(un_anc, Some(Pos { line: 1, col: 1 }));
    }

    #[test]
    fn select_word_bounds_at_prefers_adjacent_word_at_word_end() {
        let buf = TextBuffer::from_str_content("foo_bar(baz)   \n\nαβ_1");
        // Inside word.
        assert_eq!(
            buf.select_word_bounds_at(Pos { line: 0, col: 2 }),
            (Pos { line: 0, col: 0 }, Pos { line: 0, col: 7 })
        );
        // Immediately after word (at '(') selects the preceding word `foo_bar`.
        assert_eq!(
            buf.select_word_bounds_at(Pos { line: 0, col: 7 }),
            (Pos { line: 0, col: 0 }, Pos { line: 0, col: 7 })
        );
        // Immediately before `baz` (col 8) selects `baz`.
        assert_eq!(
            buf.select_word_bounds_at(Pos { line: 0, col: 8 }),
            (Pos { line: 0, col: 8 }, Pos { line: 0, col: 11 })
        );
        // Immediately after `baz` (at ')') selects `baz`.
        assert_eq!(
            buf.select_word_bounds_at(Pos { line: 0, col: 11 }),
            (Pos { line: 0, col: 8 }, Pos { line: 0, col: 11 })
        );
        // Surrounded by whitespace falls back to the whitespace run.
        assert_eq!(
            buf.select_word_bounds_at(Pos { line: 0, col: 13 }),
            (Pos { line: 0, col: 12 }, Pos { line: 0, col: 15 })
        );
        // Empty line returns empty bounds.
        assert_eq!(
            buf.select_word_bounds_at(Pos { line: 1, col: 0 }),
            (Pos { line: 1, col: 0 }, Pos { line: 1, col: 0 })
        );
        // End-of-line right after a multibyte UTF-8 identifier selects it.
        assert_eq!(
            buf.select_word_bounds_at(Pos { line: 2, col: 4 }),
            (Pos { line: 2, col: 0 }, Pos { line: 2, col: 4 })
        );
    }

    #[test]
    fn replace_line_range_normalizes_cross_eol_and_prevents_cr_lf_fusion() {
        // Copying LF hunk into a CRLF buffer normalizes EOLs to CRLF.
        let mut crlf = TextBuffer::from_str_content("a\r\nb\r\nc\r\n");
        assert_eq!(crlf.line_ending(), LineEnding::CrLf);
        crlf.replace_line_range(1..2, "x\ny\n", Pos::default(), None);
        assert_eq!(crlf.rope().to_string(), "a\r\nx\r\ny\r\nc\r\n");

        // Copying CRLF hunk into an LF buffer normalizes EOLs to LF.
        let mut lf = TextBuffer::from_str_content("a\nb\nc\n");
        assert_eq!(lf.line_ending(), LineEnding::Lf);
        lf.replace_line_range(1..2, "x\r\ny\r\n", Pos::default(), None);
        assert_eq!(lf.rope().to_string(), "a\nx\ny\nc\n");

        // Inserting a blank LF line right after a standalone '\r' in an LF-mode
        // mixed file must not fuse into CRLF.
        let mut mixed = TextBuffer::from_str_content("h\na\rb\nc\n");
        assert_eq!(mixed.line_ending(), LineEnding::Lf);
        assert_eq!(mixed.diff_line_count(), 4);
        mixed.replace_line_range(2..2, "\n", Pos::default(), None);
        assert_eq!(mixed.diff_line_count(), 5);
        assert_eq!(mixed.line_text(0), "h");
        assert_eq!(mixed.line_text(1), "a");
        assert_eq!(mixed.line_text(2), "");
        assert_eq!(mixed.line_text(3), "b");

        // Deleting a line between a standalone '\r' and a blank '\n' line must not eat the blank line.
        let mut mixed_del = TextBuffer::from_str_content("h\na\rdrop\n\nb\n");
        assert_eq!(mixed_del.diff_line_count(), 5);
        mixed_del.replace_line_range(2..3, "", Pos::default(), None);
        assert_eq!(mixed_del.diff_line_count(), 4);
        assert_eq!(mixed_del.line_text(1), "a");
        assert_eq!(mixed_del.line_text(2), "");
        assert_eq!(mixed_del.line_text(3), "b");

        // eol_for_boundary avoids fusing '\r' + '\n' on Enter right after a lone '\r'.
        let enter_mixed = TextBuffer::from_str_content("h\na\rb\nc\n");
        assert_eq!(enter_mixed.line_ending(), LineEnding::Lf);
        let pos_after_cr = enter_mixed.pos_to_char(Pos { line: 2, col: 0 });
        assert_eq!(enter_mixed.eol_for_boundary(pos_after_cr, pos_after_cr), "\r\n");
    }
}
