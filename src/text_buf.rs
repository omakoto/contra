use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ropey::{Rope, RopeBuilder, RopeSlice};

pub const MAX_TEXT_LOAD_BYTES: usize = 128 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8 * 1024;
const STREAM_READ_CHUNK_BYTES: usize = 64 * 1024;
const EOL_PROBE_CHARS: usize = 64 * 1024;
const MAX_UNDO_ENTRIES: usize = 500;
const MAX_UNDO_BYTES: usize = 64 * 1024 * 1024;
const COALESCE_WINDOW: Duration = Duration::from_millis(600);
const MAX_SYNTAX_DIRTY_LOG: usize = 64;
const MAX_SYMLINK_HOPS: usize = 40;

static NEXT_HISTORY_ORDER: AtomicU64 = AtomicU64::new(1);

pub fn next_history_order() -> u64 {
    NEXT_HISTORY_ORDER.fetch_add(1, Ordering::Relaxed)
}
const ASCII_CI_FAST_NEEDLE_MIN: usize = 16;
const ASCII_CI_FAST_HAYSTACK_MIN: usize = 256;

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
struct TextEdit {
    start_char: usize,
    deleted: String,
    inserted: String,
}

impl TextEdit {
    fn byte_len(&self) -> usize {
        self.deleted.len() + self.inserted.len()
    }
}

#[derive(Clone, Debug)]
enum EditPayload {
    Single(TextEdit),
    /// Non-overlapping edits stored in descending `start_char` order of the
    /// pre-edit buffer so forward application leaves earlier indices intact
    /// and reverse application restores the exact prior buffer.
    Batch(Vec<TextEdit>),
}

// Accounts for `Vec<TextEdit>` slot size plus 64-bit allocator chunk rounding
// (24-byte minimum usable payload + 8-byte header) so dense batch undo cannot
// evade `MAX_UNDO_BYTES`.
const TEXT_EDIT_MIN_HEAP_CHUNK: usize = 24;
const TEXT_EDIT_HEAP_HEADER: usize = 8;

fn heap_alloc_bytes(bytes: usize) -> usize {
    if bytes == 0 {
        0
    } else {
        bytes
            .max(TEXT_EDIT_MIN_HEAP_CHUNK)
            .saturating_add(TEXT_EDIT_HEAP_HEADER)
    }
}

impl EditPayload {
    fn byte_len(&self) -> usize {
        match self {
            Self::Single(edit) => edit.byte_len(),
            Self::Batch(edits) => {
                let vec_bytes = edits
                    .capacity()
                    .saturating_mul(std::mem::size_of::<TextEdit>());
                edits
                    .iter()
                    .map(|edit| {
                        heap_alloc_bytes(edit.deleted.capacity())
                            .saturating_add(heap_alloc_bytes(edit.inserted.capacity()))
                    })
                    .fold(vec_bytes, usize::saturating_add)
            }
        }
    }
}

#[derive(Clone, Debug)]
struct EditRecord {
    payload: EditPayload,
    cursor_before: Pos,
    anchor_before: Option<Pos>,
    cursor_after: Pos,
    anchor_after: Option<Pos>,
    group: EditGroup,
    timestamp: Instant,
    /// Global monotonic order assigned when this edit was made, used to
    /// interleave undo chronologically across panes and shared buffers.
    edit_order: u64,
    /// Global monotonic order assigned when this edit was moved onto the redo
    /// stack, used to redo in strict LIFO order across panes.
    undo_order: u64,
}

impl EditRecord {
    fn byte_len(&self) -> usize {
        self.payload.byte_len()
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
    undo: Vec<EditRecord>,
    redo: Vec<EditRecord>,
    undo_bytes: usize,
    saved_undo_depth: Option<usize>,
    syntax_dirty_log: VecDeque<(u64, usize)>,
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
        Self::from_rope_with_line_ending(rope, line_ending)
    }

    pub fn from_rope_with_line_ending(rope: Rope, line_ending: LineEnding) -> Self {
        Self {
            rope,
            line_ending,
            revision: 1,
            undo: Vec::new(),
            redo: Vec::new(),
            undo_bytes: 0,
            saved_undo_depth: Some(0),
            syntax_dirty_log: VecDeque::new(),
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

    pub fn too_large_load_outcome(limit: usize) -> LoadOutcome {
        let limit_label = if limit >= 1024 * 1024 {
            format!("{} MiB", limit.div_ceil(1024 * 1024))
        } else {
            format!("{limit} bytes")
        };
        LoadOutcome {
            buffer: Self::new(),
            notice: Some(format!(
                "File exceeds the {limit_label} limit; display and editing disabled."
            )),
            read_only: true,
            disk_stamp: DiskStamp::Untracked,
        }
    }

    #[cfg(test)]
    pub fn from_bytes(bytes: &[u8]) -> LoadOutcome {
        let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
        if bytes[..probe_len].contains(&0) {
            return Self::binary_load_outcome();
        }
        if bytes.len() > MAX_TEXT_LOAD_BYTES {
            return Self::too_large_load_outcome(MAX_TEXT_LOAD_BYTES);
        }
        let mut probe = [0u8; BINARY_PROBE_BYTES];
        probe[..probe_len].copy_from_slice(&bytes[..probe_len]);
        let mut rest = &bytes[probe_len..];
        Self::load_from_probed_reader(
            &mut probe,
            probe_len,
            probe_len == bytes.len(),
            &mut rest,
            true,
            DiskStamp::Untracked,
            MAX_TEXT_LOAD_BYTES,
        )
        .expect("in-memory slice read cannot fail")
    }

    pub fn load_from_path(path: &Path) -> io::Result<LoadOutcome> {
        let mut file = File::open(path)?;
        let meta = file.metadata().ok();
        let disk_stamp = meta
            .as_ref()
            .map_or(DiskStamp::Untracked, DiskStamp::from_metadata);
        let is_regular = meta.as_ref().is_some_and(|m| m.file_type().is_file());
        let meta_len = meta.as_ref().map(fs::Metadata::len);
        Self::load_from_reader_with_limit(
            &mut file,
            is_regular,
            meta_len,
            disk_stamp,
            MAX_TEXT_LOAD_BYTES,
        )
    }

    fn load_from_reader_with_limit(
        reader: &mut impl Read,
        is_regular: bool,
        meta_len: Option<u64>,
        disk_stamp: DiskStamp,
        max_bytes: usize,
    ) -> io::Result<LoadOutcome> {
        // Probe the first 8 KiB before rejecting oversized regular files so huge
        // binary files report as binary, and stream the remainder directly into
        // `RopeBuilder` in a single pass so FIFOs work even with invalid UTF-8.
        let mut probe = [0u8; BINARY_PROBE_BYTES];
        let probe_cap = BINARY_PROBE_BYTES.min(max_bytes.saturating_add(1));
        let read_len = read_chunk_full(reader, &mut probe[..probe_cap])?;
        if probe[..read_len].contains(&0) {
            let mut outcome = Self::binary_load_outcome();
            outcome.disk_stamp = disk_stamp;
            return Ok(outcome);
        }
        if read_len > max_bytes
            || (is_regular && meta_len.is_some_and(|len| len > max_bytes as u64))
        {
            let mut outcome = Self::too_large_load_outcome(max_bytes);
            outcome.disk_stamp = disk_stamp;
            return Ok(outcome);
        }

        Self::load_from_probed_reader(
            &mut probe,
            read_len,
            read_len < probe_cap,
            reader,
            is_regular,
            disk_stamp,
            max_bytes,
        )
    }

    /// Streams an already-probed, NUL-free byte prefix and the remainder of
    /// `reader` directly into `RopeBuilder` in a single pass, enforcing
    /// `max_bytes` without buffering the whole payload in a contiguous `Vec<u8>`.
    pub(crate) fn load_from_probed_reader(
        probe: &mut [u8],
        read_len: usize,
        hit_eof: bool,
        reader: &mut impl Read,
        is_regular: bool,
        disk_stamp: DiskStamp,
        max_bytes: usize,
    ) -> io::Result<LoadOutcome> {
        if read_len > max_bytes {
            let mut outcome = Self::too_large_load_outcome(max_bytes);
            outcome.disk_stamp = disk_stamp;
            return Ok(outcome);
        }
        let mut builder = RopeBuilder::new();
        let mut had_invalid_utf8 = false;
        let mut pending_len =
            decode_utf8_stream_chunk(probe, read_len, &mut builder, &mut had_invalid_utf8);

        if !hit_eof {
            let mut buf = vec![0u8; 3 + STREAM_READ_CHUNK_BYTES];
            buf[..pending_len].copy_from_slice(&probe[..pending_len]);
            let mut total_read = read_len;
            let remaining_cap = ((max_bytes - read_len) as u64).saturating_add(1);
            let mut limited = reader.by_ref().take(remaining_cap);
            loop {
                let n = read_chunk_full(&mut limited, &mut buf[pending_len..])?;
                if n == 0 {
                    break;
                }
                if n > max_bytes - total_read {
                    let mut outcome = Self::too_large_load_outcome(max_bytes);
                    outcome.disk_stamp = disk_stamp;
                    return Ok(outcome);
                }
                total_read += n;
                pending_len = decode_utf8_stream_chunk(
                    &mut buf,
                    pending_len + n,
                    &mut builder,
                    &mut had_invalid_utf8,
                );
            }
        }

        if pending_len > 0 {
            had_invalid_utf8 = true;
            builder.append("\u{FFFD}");
        }

        let buffer = Self::from_rope(builder.finish());
        let (read_only, notice) = if had_invalid_utf8 {
            (
                true,
                Some("Invalid UTF-8 bytes detected; opened read-only with lossy decoding.".into()),
            )
        } else if !is_regular {
            (
                true,
                Some("Opened read-only (non-regular file / stream).".into()),
            )
        } else {
            (false, None)
        };
        Ok(LoadOutcome {
            buffer,
            notice,
            read_only,
            disk_stamp,
        })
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

    pub fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    pub fn ends_with_eol(&self) -> bool {
        rope_ends_with_eol(&self.rope)
    }

    pub fn is_dirty(&self) -> bool {
        self.saved_undo_depth != Some(self.undo.len())
    }

    /// Returns the earliest logical line that needs syntax re-highlighting
    /// since an observer last synced at `seen_rev`, or `None` if unchanged.
    /// Non-destructive so multiple panes sharing one buffer each track their
    /// own syntax cache independently.
    pub fn dirty_syntax_from_since(&self, seen_rev: u64) -> Option<usize> {
        if seen_rev == self.revision {
            return None;
        }
        if seen_rev == 0 || seen_rev > self.revision {
            return Some(0);
        }
        let Some(&(oldest_rev, _)) = self.syntax_dirty_log.front() else {
            return Some(0);
        };
        if oldest_rev > seen_rev.saturating_add(1) {
            return Some(0);
        }
        self.syntax_dirty_log
            .iter()
            .filter(|&&(rev, _)| rev > seen_rev)
            .map(|&(_, line)| line)
            .min()
            .or(Some(0))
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

    pub fn stripped_line_len_bytes(&self, line_idx: usize) -> usize {
        if line_idx >= self.rope.len_lines() {
            return 0;
        }
        rope_slice_stripped_len_bytes(self.rope.line(line_idx))
    }

    /// Returns a UTF-8 char-boundary prefix of the first line (excluding any
    /// trailing line break) of at most `max_bytes` bytes without cloning the
    /// entire line, or `None` when the buffer is empty.
    pub fn first_line_prefix(&self, max_bytes: usize) -> Option<String> {
        if self.rope.len_bytes() == 0 {
            return None;
        }
        let slice = self.rope.line(0);
        let limit = rope_slice_stripped_len_bytes(slice).min(max_bytes);
        if limit == 0 {
            return Some(String::new());
        }
        let mut out = String::with_capacity(limit.min(4096));
        for chunk in slice.chunks() {
            let remaining = limit - out.len();
            if remaining == 0 {
                break;
            }
            if chunk.len() <= remaining {
                out.push_str(chunk);
            } else {
                let take = floor_char_boundary(chunk, remaining);
                out.push_str(&chunk[..take]);
                break;
            }
        }
        Some(out)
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

        self.clear_redo();

        let merged = self.try_coalesce_edit(
            start_char,
            &deleted,
            inserted,
            cursor_after,
            group,
            now,
        );
        if !merged {
            self.push_edit_record(
                EditPayload::Single(TextEdit {
                    start_char,
                    deleted,
                    inserted: inserted.to_owned(),
                }),
                cursor_before,
                anchor_before,
                cursor_after,
                group,
                now,
            );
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

        let start_char = if start == 0 {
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

        let start_char = self.adjust_for_cr_lf_boundary(start_char, end_char, &mut text);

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

    /// Adjusts `start_char` and `text` so editing across `start_char..end_char`
    /// never fuses a standalone preceding `'\r'` or following `'\n'` into a
    /// single CRLF line break (preserving logical line counts under `cr_lines`).
    fn adjust_for_cr_lf_boundary(
        &self,
        start_char: usize,
        end_char: usize,
        text: &mut String,
    ) -> usize {
        let next_is_lf = end_char < self.rope.len_chars() && self.rope.char(end_char) == '\n';
        self.adjust_for_cr_lf_boundary_with_next(start_char, next_is_lf, text)
    }

    fn adjust_for_cr_lf_boundary_with_next(
        &self,
        mut start_char: usize,
        next_is_lf: bool,
        text: &mut String,
    ) -> usize {
        let prev_is_cr = start_char > 0 && self.rope.char(start_char - 1) == '\r';
        if text.is_empty() {
            if prev_is_cr && next_is_lf {
                // Convert the entire contiguous preceding run of standalone `'\r'`
                // bytes so replacing only the last one does not fuse an earlier
                // `'\r'` with the inserted `'\n'` into a single CRLF line break.
                while start_char > 0 && self.rope.char(start_char - 1) == '\r' {
                    start_char -= 1;
                    text.push('\n');
                }
            }
        } else {
            if prev_is_cr && text.starts_with('\n') {
                text.insert(0, '\r');
            }
            if next_is_lf && text.ends_with('\r') {
                text.push('\n');
            }
        }
        start_char
    }

    pub fn undo(&mut self) -> Option<(Pos, Option<Pos>)> {
        let mut record = self.undo.pop()?;
        self.undo_bytes = self.undo_bytes.saturating_sub(record.byte_len());
        match &record.payload {
            EditPayload::Single(edit) => {
                let ins_chars = edit.inserted.chars().count();
                self.apply_rope_edit(
                    edit.start_char,
                    edit.start_char + ins_chars,
                    &edit.deleted,
                );
            }
            EditPayload::Batch(edits) => self.undo_rope_batch(edits),
        }
        let result = (record.cursor_before, record.anchor_before);
        record.undo_order = next_history_order();
        self.redo.push(record);
        Some(result)
    }

    pub fn redo(&mut self) -> Option<(Pos, Option<Pos>)> {
        let mut record = self.redo.pop()?;
        match &record.payload {
            EditPayload::Single(edit) => {
                let del_chars = edit.deleted.chars().count();
                self.apply_rope_edit(
                    edit.start_char,
                    edit.start_char + del_chars,
                    &edit.inserted,
                );
            }
            EditPayload::Batch(edits) => self.apply_rope_batch(edits),
        }
        let result = (record.cursor_after, record.anchor_after);
        record.edit_order = next_history_order();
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

    pub fn top_undo_order(&self) -> Option<u64> {
        self.undo.last().map(|r| r.edit_order)
    }

    pub fn top_redo_order(&self) -> Option<u64> {
        self.redo.last().map(|r| r.undo_order)
    }

    #[cfg(test)]
    pub fn undo_len(&self) -> usize {
        self.undo.len()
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
        let needle_lower =
            (!case_sensitive && !query.is_ascii()).then(|| lowercase_per_char(query));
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
        let normalized_repl = normalize_eols(replacement, self.line_ending);
        if case_sensitive && query == normalized_repl {
            return (0, cursor_before);
        }
        let line_count = self.editor_line_count();
        let needle_lower =
            (!case_sensitive && !query.is_ascii()).then(|| lowercase_per_char(query));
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
        let count = matches.len();
        if !case_sensitive {
            // Drop matches already identical to `normalized_repl` before choosing
            // between `Single` and `Batch` so both paths land the cursor on the
            // same position and neither allocates capacity for no-op matches.
            matches.retain(|m| self.rope.slice(m.clone()) != normalized_repl.as_str());
            if matches.is_empty() {
                return (0, cursor_before);
            }
        }
        let active_count = matches.len();
        let first_match_start = matches[0].start;
        let last_match_end = matches[active_count - 1].end;
        let span_del_bytes = self.rope.char_to_byte(last_match_end)
            - self.rope.char_to_byte(first_match_start);
        let repl_bytes = normalized_repl.len();
        let contiguous_ins_hint = if active_count > 1 {
            self.should_use_contiguous_replace_all(&matches, span_del_bytes, repl_bytes)
        } else {
            None
        };
        let (payload, after) = if let Some(estimated_ins_bytes) = contiguous_ins_hint {
            let (first, last_end, spliced) =
                self.build_contiguous_replacement(&matches, &normalized_repl, estimated_ins_bytes);
            let deleted_slice = self.rope.slice(first..last_end);
            if deleted_slice == spliced.as_str() {
                return (0, cursor_before);
            }
            let deleted = deleted_slice.to_string();
            let ins_chars = spliced.chars().count();
            self.apply_rope_edit(first, last_end, &spliced);
            (
                EditPayload::Single(TextEdit {
                    start_char: first,
                    deleted,
                    inserted: spliced,
                }),
                self.char_to_pos(first + ins_chars),
            )
        } else {
            // Record only individual matched spans in descending `start_char` order
            // when matches are sparse so unchanged text between distant matches is
            // neither copied nor retained in undo history.
            let rope_len = self.rope.len_chars();
            let mut suffix_start = rope_len;
            let mut suffix_is_lf = false;
            let mut edits: Vec<TextEdit> = Vec::with_capacity(active_count);
            for m in matches.into_iter().rev() {
                let next_is_lf = if m.end == suffix_start {
                    suffix_is_lf
                } else {
                    m.end < rope_len && self.rope.char(m.end) == '\n'
                };
                let mut inserted = normalized_repl.clone();
                let start_char =
                    self.adjust_for_cr_lf_boundary_with_next(m.start, next_is_lf, &mut inserted);
                suffix_start = start_char;
                suffix_is_lf = if inserted.is_empty() {
                    next_is_lf
                } else {
                    inserted.starts_with('\n')
                };
                let deleted_slice = self.rope.slice(start_char..m.end);
                if deleted_slice == inserted.as_str() {
                    continue;
                }
                edits.push(TextEdit {
                    start_char,
                    deleted: deleted_slice.to_string(),
                    inserted,
                });
            }
            if edits.is_empty() {
                return (0, cursor_before);
            }
            if edits.len() == 1 {
                let edit = edits.pop().unwrap();
                let start_char = edit.start_char;
                let del_chars = edit.deleted.chars().count();
                let ins_chars = edit.inserted.chars().count();
                self.apply_rope_edit(start_char, start_char + del_chars, &edit.inserted);
                (
                    EditPayload::Single(edit),
                    self.char_to_pos(start_char + ins_chars),
                )
            } else {
                edits.shrink_to_fit();
                let end_post = batch_post_end_char(&edits);
                self.apply_rope_batch(&edits);
                (EditPayload::Batch(edits), self.char_to_pos(end_post))
            }
        };
        self.clear_redo();
        self.push_edit_record(
            payload,
            cursor_before,
            anchor_before,
            after,
            EditGroup::Discrete,
            Instant::now(),
        );
        (count, after)
    }

    fn should_use_contiguous_replace_all(
        &self,
        matches: &[Range<usize>],
        span_del_bytes: usize,
        repl_bytes: usize,
    ) -> Option<usize> {
        let count = matches.len();
        let total_repl_bytes = count.saturating_mul(repl_bytes);
        let mut total_del_bytes = 0usize;
        let per_edit_base = std::mem::size_of::<TextEdit>()
            .saturating_add(heap_alloc_bytes(repl_bytes));
        let mut batch_est = count.saturating_mul(per_edit_base);
        // Sum exact UTF-8 byte lengths across matches so the contiguous estimate
        // reflects the net size change (shrinking or expanding replacements).
        for m in matches {
            let del_b = self.rope.char_to_byte(m.end) - self.rope.char_to_byte(m.start);
            total_del_bytes = total_del_bytes.saturating_add(del_b);
            batch_est = batch_est.saturating_add(heap_alloc_bytes(del_b));
        }
        let single_ins_bytes = span_del_bytes
            .saturating_sub(total_del_bytes)
            .saturating_add(total_repl_bytes);
        let single_est = span_del_bytes.saturating_add(single_ins_bytes);
        (batch_est > single_est).then_some(single_ins_bytes)
    }

    fn empty_match_chain_reaches_lf(
        &self,
        matches: &[Range<usize>],
        start_idx: usize,
    ) -> (usize, bool) {
        let rope_len = self.rope.len_chars();
        let mut k = start_idx;
        while let Some(next_m) = matches.get(k + 1) {
            if self
                .rope
                .slice(matches[k].end..next_m.start)
                .chars()
                .all(|c| c == '\r')
            {
                k += 1;
            } else {
                break;
            }
        }
        let tail = matches[k].end;
        let reaches = tail < rope_len && self.rope.char(tail) == '\n';
        (k + 1, reaches)
    }

    fn build_contiguous_replacement(
        &self,
        matches: &[Range<usize>],
        normalized_repl: &str,
        estimated_ins_bytes: usize,
    ) -> (usize, usize, String) {
        let rope_len = self.rope.len_chars();
        let repl_is_empty = normalized_repl.is_empty();
        let repl_starts_lf = normalized_repl.starts_with('\n');
        let last_end = matches[matches.len() - 1].end;
        let mut first_start = None;
        let mut cursor = 0usize;
        let mut spliced = String::with_capacity(estimated_ins_bytes);
        let mut lf_chain_end = 0usize;
        let mut lf_chain_reaches = false;
        let mut scratch = String::with_capacity(normalized_repl.len());
        for (i, m) in matches.iter().enumerate() {
            let prev_is_cr = m.start > 0 && self.rope.char(m.start - 1) == '\r';
            let next_is_lf = if repl_is_empty {
                if !prev_is_cr {
                    false
                } else {
                    if i >= lf_chain_end {
                        let (end_idx, reaches) = self.empty_match_chain_reaches_lf(matches, i);
                        lf_chain_end = end_idx;
                        lf_chain_reaches = reaches;
                    }
                    lf_chain_reaches
                }
            } else if let Some(next_m) = matches.get(i + 1) {
                if next_m.start == m.end {
                    repl_starts_lf
                } else {
                    self.rope.char(m.end) == '\n'
                }
            } else {
                m.end < rope_len && self.rope.char(m.end) == '\n'
            };
            scratch.clear();
            scratch.push_str(normalized_repl);
            let start_char =
                self.adjust_for_cr_lf_boundary_with_next(m.start, next_is_lf, &mut scratch);
            if first_start.is_some() {
                for chunk in self.rope.slice(cursor..start_char).chunks() {
                    spliced.push_str(chunk);
                }
            } else {
                first_start = Some(start_char);
            }
            spliced.push_str(&scratch);
            cursor = m.end;
        }
        if spliced.is_empty() {
            spliced = String::new();
        } else if spliced.capacity() > spliced.len().saturating_add(1024) {
            spliced.shrink_to_fit();
        }
        (first_start.unwrap_or(last_end), last_end, spliced)
    }

    pub fn normalize_text_eols(&self, text: &str) -> String {
        normalize_eols(text, self.line_ending)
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
        let EditPayload::Single(last_edit) = &mut last.payload else {
            return false;
        };
        let last_ins_chars = last_edit.inserted.chars().count();
        match group {
            EditGroup::InsertWord
                if deleted.is_empty() && start_char == last_edit.start_char + last_ins_chars =>
            {
                last_edit.inserted.push_str(inserted);
                self.undo_bytes += inserted.len();
            }
            EditGroup::DeleteBack
                if inserted.is_empty()
                    && start_char + deleted.chars().count() == last_edit.start_char =>
            {
                last_edit.deleted.insert_str(0, deleted);
                last_edit.start_char = start_char;
                self.undo_bytes += deleted.len();
            }
            EditGroup::DeleteForward
                if inserted.is_empty() && start_char == last_edit.start_char =>
            {
                last_edit.deleted.push_str(deleted);
                self.undo_bytes += deleted.len();
            }
            _ => return false,
        }
        last.cursor_after = cursor_after;
        last.timestamp = now;
        last.edit_order = next_history_order();
        self.trim_undo_history();
        true
    }

    fn push_edit_record(
        &mut self,
        payload: EditPayload,
        cursor_before: Pos,
        anchor_before: Option<Pos>,
        cursor_after: Pos,
        group: EditGroup,
        timestamp: Instant,
    ) {
        let record = EditRecord {
            payload,
            cursor_before,
            anchor_before,
            cursor_after,
            anchor_after: None,
            group,
            timestamp,
            edit_order: next_history_order(),
            undo_order: 0,
        };
        self.undo_bytes += record.byte_len();
        self.undo.push(record);
        self.trim_undo_history();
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
        self.apply_rope_mutation(start_char, end_char, |rope| {
            rope.remove(start_char..end_char);
            if !inserted.is_empty() {
                rope.insert(start_char, inserted);
            }
        });
    }

    fn apply_rope_batch(&mut self, edits: &[TextEdit]) {
        let first_start = edits.last().expect("batch edit is non-empty").start_char;
        let latest = &edits[0];
        let last_end = latest.start_char + latest.deleted.chars().count();
        self.apply_rope_mutation(first_start, last_end, |rope| {
            for edit in edits {
                let del_chars = edit.deleted.chars().count();
                rope.remove(edit.start_char..edit.start_char + del_chars);
                if !edit.inserted.is_empty() {
                    rope.insert(edit.start_char, &edit.inserted);
                }
            }
        });
    }

    fn undo_rope_batch(&mut self, edits: &[TextEdit]) {
        let first_start = edits.last().expect("batch edit is non-empty").start_char;
        let last_end = batch_post_end_char(edits);
        self.apply_rope_mutation(first_start, last_end, |rope| {
            for edit in edits.iter().rev() {
                let ins_chars = edit.inserted.chars().count();
                rope.remove(edit.start_char..edit.start_char + ins_chars);
                if !edit.deleted.is_empty() {
                    rope.insert(edit.start_char, &edit.deleted);
                }
            }
        });
    }

    fn apply_rope_mutation(
        &mut self,
        first_start: usize,
        last_end: usize,
        mutate: impl FnOnce(&mut Rope),
    ) {
        let old_line_count = self.editor_line_count();
        let mut start_line = self.rope.char_to_line(first_start);
        // Editing immediately after a CR can split or fuse a CRLF sequence on the preceding line.
        if first_start > 0 && self.rope.char(first_start - 1) == '\r' {
            start_line = start_line.saturating_sub(1);
        }
        let old_end_line = (self.rope.char_to_line(last_end) + 1).min(old_line_count);
        mutate(&mut self.rope);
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
        if self.syntax_dirty_log.len() >= MAX_SYNTAX_DIRTY_LOG {
            self.syntax_dirty_log.pop_front();
        }
        self.syntax_dirty_log.push_back((self.revision, affected_line));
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

fn batch_post_end_char(edits: &[TextEdit]) -> usize {
    let latest = &edits[0];
    let shift: isize = edits[1..]
        .iter()
        .map(|e| e.inserted.chars().count() as isize - e.deleted.chars().count() as isize)
        .sum();
    (latest.start_char as isize + shift) as usize + latest.inserted.chars().count()
}

/// Decodes valid UTF-8 from `buf[..filled]` into `builder`, emitting `'\u{FFFD}'`
/// for invalid sequences and shifting any incomplete trailing sequence (1..=3
/// bytes) to the front of `buf`, returning its byte length.
fn decode_utf8_stream_chunk(
    buf: &mut [u8],
    filled: usize,
    builder: &mut RopeBuilder,
    had_invalid_utf8: &mut bool,
) -> usize {
    let mut offset = 0usize;
    while offset < filled {
        match std::str::from_utf8(&buf[offset..filled]) {
            Ok(valid) => {
                builder.append(valid);
                return 0;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    let valid = std::str::from_utf8(&buf[offset..offset + valid_up_to])
                        .expect("prefix before valid_up_to is valid UTF-8");
                    builder.append(valid);
                }
                offset += valid_up_to;
                match err.error_len() {
                    Some(bad_len) => {
                        *had_invalid_utf8 = true;
                        builder.append("\u{FFFD}");
                        offset += bad_len;
                    }
                    None => {
                        let rem = filled - offset;
                        debug_assert!(rem <= 3);
                        buf.copy_within(offset..filled, 0);
                        return rem;
                    }
                }
            }
        }
    }
    0
}

pub(crate) fn line_eol_str(slice: RopeSlice<'_>) -> &'static str {
    let n = slice.len_chars();
    if n == 0 {
        return "";
    }
    let last = slice.char(n - 1);
    if last == '\n' {
        if n >= 2 && slice.char(n - 2) == '\r' {
            "\r\n"
        } else {
            "\n"
        }
    } else if last == '\r' {
        "\r"
    } else {
        ""
    }
}

pub(crate) fn rope_slice_stripped_len_bytes(slice: RopeSlice<'_>) -> usize {
    slice.len_bytes().saturating_sub(line_eol_str(slice).len())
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

/// Lowercases `s` one scalar at a time so needle and haystack use the same
/// mapping without contextual word-final differences such as `'Σ' -> 'ς'`.
fn lowercase_per_char(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        for lc in ch.to_lowercase() {
            out.push(lc);
        }
    }
    out
}

/// Maps each starting byte of `lowercase_per_char(raw)` to its corresponding raw
/// scalar index in `raw`, using `usize::MAX` for interior bytes of a scalar or
/// its multi-scalar lowercase expansion.
fn build_lower_byte_to_raw_char(raw: &str, lower_len: usize) -> Vec<usize> {
    let mut map = vec![usize::MAX; lower_len + 1];
    let mut byte_pos = 0usize;
    let mut raw_col = 0usize;
    for ch in raw.chars() {
        map[byte_pos] = raw_col;
        for lc in ch.to_lowercase() {
            byte_pos += lc.len_utf8();
        }
        raw_col += 1;
    }
    map[byte_pos] = raw_col;
    map
}

/// Returns `true` when `text` matches `query` in full using the same case-folding
/// rules as `TextBuffer::find_next`.
pub fn text_matches_query(text: &str, query: &str, case_sensitive: bool) -> bool {
    if query.is_empty() {
        return false;
    }
    let needle_lower = (!case_sensitive && !query.is_ascii()).then(|| lowercase_per_char(query));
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
        if qb.len() >= ASCII_CI_FAST_NEEDLE_MIN && rb.len() >= ASCII_CI_FAST_HAYSTACK_MIN {
            let raw_lower = raw.to_ascii_lowercase();
            let query_lower = query.to_ascii_lowercase();
            for (byte_start, _) in raw_lower.match_indices(&query_lower) {
                out.push((byte_start, byte_start + qb.len()));
            }
            return;
        }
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
            needle_owned = lowercase_per_char(query);
            &needle_owned
        }
    };
    let lower = lowercase_per_char(raw);
    if !lower.contains(needle) {
        return;
    }
    let byte_to_raw_char = build_lower_byte_to_raw_char(raw, lower.len());
    let pattern = needle.as_bytes();
    let m = pattern.len();
    if m == 0 {
        return;
    }
    let lps = kmp_prefix_table(pattern);
    let mut matched = 0usize;
    let mut min_col = 0usize;
    // Use KMP so rejecting a hit that ends or starts inside a multi-char lowercase
    // expansion still checks overlapping starts in linear time (matching `find_in_line`).
    for (idx, &b) in lower.as_bytes().iter().enumerate() {
        while matched > 0 && b != pattern[matched] {
            matched = lps[matched - 1];
        }
        if b == pattern[matched] {
            matched += 1;
            if matched == m {
                let byte_start = idx + 1 - m;
                let col_start = byte_to_raw_char[byte_start];
                let col_end = byte_to_raw_char[byte_start + m];
                if col_start != usize::MAX
                    && col_end != usize::MAX
                    && col_start >= min_col
                    && col_end > col_start
                {
                    out.push((col_start, col_end));
                    min_col = col_end;
                    matched = 0;
                } else {
                    matched = lps[matched - 1];
                }
            }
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
    if query.is_empty() || raw.is_empty() {
        return None;
    }
    if case_sensitive {
        let q_chars = query.chars().count();
        if backwards {
            // Allow matches that start before `limit` to extend past it.
            let search_end = match bound {
                StartBound::Before(0) => return None,
                StartBound::Before(limit) => {
                    let max_start_byte = char_to_byte_idx(raw, limit - 1);
                    floor_char_boundary(raw, max_start_byte.saturating_add(query.len()))
                }
                StartBound::Any | StartBound::AtOrAfter(_) => raw.len(),
            };
            let byte_start = raw[..search_end].rfind(query)?;
            let col_start = raw[..byte_start].chars().count();
            return bound
                .accepts(col_start)
                .then_some((col_start, col_start + q_chars));
        }
        let (min_col, min_byte) = match bound {
            StartBound::AtOrAfter(limit) => (limit, char_to_byte_idx(raw, limit)),
            StartBound::Any | StartBound::Before(_) => (0, 0),
        };
        let rel = raw[min_byte..].find(query)?;
        let col_start = min_col + raw[min_byte..min_byte + rel].chars().count();
        return bound
            .accepts(col_start)
            .then_some((col_start, col_start + q_chars));
    }
    if raw.is_ascii() && query.is_ascii() {
        let rb = raw.as_bytes();
        let qb = query.as_bytes();
        if qb.len() > rb.len() {
            return None;
        }
        if qb.len() >= ASCII_CI_FAST_NEEDLE_MIN && rb.len() >= ASCII_CI_FAST_HAYSTACK_MIN {
            let raw_lower = raw.to_ascii_lowercase();
            let query_lower = query.to_ascii_lowercase();
            if backwards {
                let search_end = match bound {
                    StartBound::Before(0) => return None,
                    StartBound::Before(limit) => {
                        (limit - 1).saturating_add(qb.len()).min(rb.len())
                    }
                    StartBound::Any | StartBound::AtOrAfter(_) => rb.len(),
                };
                let pos = raw_lower[..search_end].rfind(&query_lower)?;
                return bound.accepts(pos).then_some((pos, pos + qb.len()));
            }
            let min_pos = match bound {
                StartBound::AtOrAfter(limit) => limit.min(rb.len()),
                StartBound::Any | StartBound::Before(_) => 0,
            };
            let rel = raw_lower[min_pos..].find(&query_lower)?;
            let pos = min_pos + rel;
            return bound.accepts(pos).then_some((pos, pos + qb.len()));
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
            needle_owned = lowercase_per_char(query);
            &needle_owned
        }
    };
    if matches!(bound, StartBound::Before(0)) {
        return None;
    }
    let lower = lowercase_per_char(raw);
    lower.find(needle)?;
    let byte_to_raw_char = build_lower_byte_to_raw_char(raw, lower.len());
    let first_lower_byte_ge = |target_col: usize| -> Option<usize> {
        byte_to_raw_char
            .iter()
            .position(|&col| col != usize::MAX && col >= target_col)
    };
    let (min_start_byte, limit_start_byte) = match bound {
        StartBound::Any => (0usize, lower.len()),
        StartBound::AtOrAfter(limit) => (first_lower_byte_ge(limit)?, lower.len()),
        StartBound::Before(limit) => (0usize, first_lower_byte_ge(limit).unwrap_or(lower.len())),
    };
    if min_start_byte >= limit_start_byte || min_start_byte.saturating_add(needle.len()) > lower.len()
    {
        return None;
    }
    let max_end = limit_start_byte
        .saturating_sub(1)
        .saturating_add(needle.len())
        .min(lower.len());
    if backwards {
        // Bound `rfind` directly by the last allowable starting byte so repeated
        // overlapping runs stay linear. If the first hit lands inside a multi-char
        // lowercase expansion (`usize::MAX`), fall back to reversed KMP so dense
        // expansion collisions remain O(N + M).
        let search_end = floor_char_boundary(&lower, max_end);
        if search_end < min_start_byte.saturating_add(needle.len()) {
            return None;
        }
        let byte_start = lower[..search_end].rfind(needle)?;
        if byte_start < min_start_byte {
            return None;
        }
        let col_start = byte_to_raw_char[byte_start];
        let col_end = byte_to_raw_char[byte_start + needle.len()];
        if col_start != usize::MAX && col_end != usize::MAX {
            return Some((col_start, col_end));
        }
        let retry_end = byte_start.saturating_add(needle.len()).saturating_sub(1);
        kmp_find_raw_aligned(
            lower.as_bytes(),
            needle.as_bytes(),
            min_start_byte,
            limit_start_byte,
            retry_end,
            true,
            &byte_to_raw_char,
        )
    } else {
        let rel = lower[min_start_byte..].find(needle)?;
        let byte_start = min_start_byte + rel;
        if byte_start >= limit_start_byte {
            return None;
        }
        let col_start = byte_to_raw_char[byte_start];
        let col_end = byte_to_raw_char[byte_start + needle.len()];
        if col_start != usize::MAX && col_end != usize::MAX {
            return Some((col_start, col_end));
        }
        kmp_find_raw_aligned(
            lower.as_bytes(),
            needle.as_bytes(),
            byte_start.saturating_add(1),
            limit_start_byte,
            max_end,
            false,
            &byte_to_raw_char,
        )
    }
}

fn kmp_prefix_table(pattern: &[u8]) -> Vec<usize> {
    let mut lps = vec![0usize; pattern.len()];
    let mut matched = 0usize;
    for i in 1..pattern.len() {
        while matched > 0 && pattern[i] != pattern[matched] {
            matched = lps[matched - 1];
        }
        if pattern[i] == pattern[matched] {
            matched += 1;
            lps[i] = matched;
        }
    }
    lps
}

fn kmp_find_raw_aligned(
    haystack: &[u8],
    needle: &[u8],
    min_start: usize,
    limit_start: usize,
    search_end: usize,
    backwards: bool,
    byte_to_raw_char: &[usize],
) -> Option<(usize, usize)> {
    let m = needle.len();
    if m == 0 || min_start >= limit_start || search_end < min_start.saturating_add(m) {
        return None;
    }
    let mut matched = 0usize;
    if backwards {
        let rev: Vec<u8> = needle.iter().copied().rev().collect();
        let lps = kmp_prefix_table(&rev);
        for i in (min_start..search_end).rev() {
            let b = haystack[i];
            while matched > 0 && b != rev[matched] {
                matched = lps[matched - 1];
            }
            if b == rev[matched] {
                matched += 1;
                if matched == m {
                    let col_start = byte_to_raw_char[i];
                    let col_end = byte_to_raw_char[i + m];
                    if i < limit_start && col_start != usize::MAX && col_end != usize::MAX {
                        return Some((col_start, col_end));
                    }
                    matched = lps[matched - 1];
                }
            }
        }
    } else {
        let lps = kmp_prefix_table(needle);
        for (offset, &b) in haystack[min_start..search_end].iter().enumerate() {
            while matched > 0 && b != needle[matched] {
                matched = lps[matched - 1];
            }
            if b == needle[matched] {
                matched += 1;
                if matched == m {
                    let start = min_start + offset + 1 - m;
                    let col_start = byte_to_raw_char[start];
                    let col_end = byte_to_raw_char[start + m];
                    if start < limit_start && col_start != usize::MAX && col_end != usize::MAX {
                        return Some((col_start, col_end));
                    }
                    matched = lps[matched - 1];
                }
            }
        }
    }
    None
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
            Err(err) if err.kind() == io::ErrorKind::NotFound => resolve_dangling_symlink(path)?,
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

fn resolve_dangling_symlink(path: &Path) -> io::Result<PathBuf> {
    let mut cur = path.to_path_buf();
    for hop in 0..=MAX_SYMLINK_HOPS {
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if hop == MAX_SYMLINK_HOPS {
                    return Err(io::Error::other(
                        "Too many levels of symbolic links while resolving save target",
                    ));
                }
                let link = fs::read_link(&cur)?;
                cur = if link.is_absolute() {
                    link
                } else {
                    cur.parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."))
                        .join(link)
                };
            }
            Ok(_) => return Ok(cur),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(cur),
            Err(err) => return Err(err),
        }
    }
    unreachable!("loop always returns at or before MAX_SYMLINK_HOPS")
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

    #[test]
    fn stripped_len_and_first_line_prefix_handle_eols_and_utf8() {
        let empty = TextBuffer::new();
        assert_eq!(empty.stripped_line_len_bytes(0), 0);
        assert_eq!(empty.stripped_line_len_bytes(5), 0);
        assert_eq!(empty.first_line_prefix(16), None);

        let buf = TextBuffer::from_str_content("aé🦀\r\nsecond\r");
        assert_eq!(buf.stripped_line_len_bytes(0), 1 + 2 + 4);
        assert_eq!(buf.stripped_line_len_bytes(1), 6);
        assert_eq!(buf.stripped_line_len_bytes(99), 0);
        assert_eq!(buf.first_line_prefix(0).as_deref(), Some(""));
        assert_eq!(buf.first_line_prefix(2).as_deref(), Some("a"));
        assert_eq!(buf.first_line_prefix(3).as_deref(), Some("aé"));
        assert_eq!(buf.first_line_prefix(6).as_deref(), Some("aé"));
        assert_eq!(buf.first_line_prefix(7).as_deref(), Some("aé🦀"));
        assert_eq!(buf.first_line_prefix(100).as_deref(), Some("aé🦀"));

        let blank_line = TextBuffer::from_str_content("\r\nbody");
        assert_eq!(blank_line.first_line_prefix(10).as_deref(), Some(""));
    }

    #[test]
    fn search_handles_greek_sigma_overlaps_and_large_ascii_ci() {
        // Per-char lowercasing keeps 'Σ' consistent with haystack mapping instead of final 'ς'.
        let sigma = TextBuffer::from_str_content("ΟΣ οσ");
        assert_eq!(
            sigma.find_next("ΟΣ", Pos { line: 0, col: 0 }, false, false),
            Some((Pos { line: 0, col: 0 }, Pos { line: 0, col: 2 }))
        );
        assert_eq!(
            sigma.find_next("ΟΣ", Pos { line: 0, col: 1 }, false, false),
            Some((Pos { line: 0, col: 3 }, Pos { line: 0, col: 5 }))
        );
        assert!(text_matches_query("ΟΣ", "ΟΣ", false));
        assert!(text_matches_query("ΟΣ", "οσ", false));

        // Overlapping matches work forward and backward for case-sensitive and Unicode CI search.
        let aaa = TextBuffer::from_str_content("aaa");
        assert_eq!(
            aaa.find_next("aa", Pos { line: 0, col: 1 }, true, false),
            Some((Pos { line: 0, col: 1 }, Pos { line: 0, col: 3 }))
        );
        assert_eq!(
            aaa.find_next("aa", Pos { line: 0, col: 2 }, true, true),
            Some((Pos { line: 0, col: 1 }, Pos { line: 0, col: 3 }))
        );
        let alpha = TextBuffer::from_str_content("ΑαΑ");
        assert_eq!(
            alpha.find_next("αα", Pos { line: 0, col: 1 }, false, false),
            Some((Pos { line: 0, col: 1 }, Pos { line: 0, col: 3 }))
        );
        assert_eq!(
            alpha.find_next("αα", Pos { line: 0, col: 2 }, false, true),
            Some((Pos { line: 0, col: 1 }, Pos { line: 0, col: 3 }))
        );
        let alpha_cs = TextBuffer::from_str_content("ααα");
        assert_eq!(
            alpha_cs.find_next("αα", Pos { line: 0, col: 2 }, true, true),
            Some((Pos { line: 0, col: 1 }, Pos { line: 0, col: 3 }))
        );

        // Large ASCII case-insensitive path (needle >= 16, haystack >= 256) handles overlaps and replace_all.
        let needle = "AbCd".repeat(4);
        let mut text = "x".repeat(300);
        text.push_str(&"abcd".repeat(5)); // overlapping matches at 300 and 304
        let mut big = TextBuffer::from_str_content(&text);
        assert_eq!(
            big.find_next(&needle, Pos { line: 0, col: 301 }, false, false),
            Some((Pos { line: 0, col: 304 }, Pos { line: 0, col: 320 }))
        );
        assert_eq!(
            big.find_next(&needle, Pos { line: 0, col: 305 }, false, true),
            Some((Pos { line: 0, col: 304 }, Pos { line: 0, col: 320 }))
        );
        assert_eq!(
            big.find_next(&needle, Pos { line: 0, col: 304 }, false, true),
            Some((Pos { line: 0, col: 300 }, Pos { line: 0, col: 316 }))
        );
        let (count, _) = big.replace_all(&needle, "Z", false, Pos::default(), None);
        assert_eq!(count, 1);
    }

    #[test]
    fn streaming_load_enforces_limit_and_preserves_split_utf8() {
        let too_large = TextBuffer::too_large_load_outcome(MAX_TEXT_LOAD_BYTES);
        assert!(too_large.read_only);
        assert!(too_large.notice.as_deref().is_some_and(|n| n.contains("128 MiB")));
        assert_eq!(too_large.buffer.rope().len_bytes(), 0);

        // Binary probe takes precedence over regular-file size exceeding the limit.
        let mut bin_reader = io::Cursor::new(b"hdr\0payload");
        let bin = TextBuffer::load_from_reader_with_limit(
            &mut bin_reader,
            true,
            Some((MAX_TEXT_LOAD_BYTES + 1) as u64),
            DiskStamp::Missing,
            MAX_TEXT_LOAD_BYTES,
        )
        .unwrap();
        assert!(bin.read_only);
        assert!(bin.notice.as_deref().is_some_and(|n| n.contains("Binary")));
        assert_eq!(bin.disk_stamp, DiskStamp::Missing);

        // Regular file metadata over the limit is rejected immediately.
        let mut txt_reader = io::Cursor::new(b"plain text");
        let over_meta = TextBuffer::load_from_reader_with_limit(
            &mut txt_reader,
            true,
            Some(100),
            DiskStamp::Missing,
            50,
        )
        .unwrap();
        assert!(over_meta.read_only);
        assert!(over_meta.notice.as_deref().is_some_and(|n| n.contains("exceeds")));
        assert_eq!(over_meta.disk_stamp, DiskStamp::Missing);

        // A 4-byte UTF-8 character straddling the probe boundary decodes without replacement.
        let mut split_valid = vec![b'a'; BINARY_PROBE_BYTES - 1];
        split_valid.extend_from_slice("🦀\r\nok".as_bytes());
        let valid_len = split_valid.len();
        let mut valid_reader = io::Cursor::new(&split_valid);
        let loaded = TextBuffer::load_from_reader_with_limit(
            &mut valid_reader,
            true,
            Some(valid_len as u64),
            DiskStamp::Untracked,
            valid_len,
        )
        .unwrap();
        assert!(!loaded.read_only);
        assert!(loaded.notice.is_none());
        assert_eq!(loaded.buffer.line_ending(), LineEnding::CrLf);
        assert!(loaded.buffer.rope().to_string().ends_with("🦀\r\nok"));

        // Exceeding the limit by one byte during streaming returns too_large_load_outcome.
        let mut over_stream_reader = io::Cursor::new(&split_valid);
        let over_stream = TextBuffer::load_from_reader_with_limit(
            &mut over_stream_reader,
            false,
            None,
            DiskStamp::Untracked,
            valid_len - 1,
        )
        .unwrap();
        assert!(over_stream.read_only);
        assert!(over_stream.notice.as_deref().is_some_and(|n| n.contains("exceeds")));

        // Truncated UTF-8 at EOF and invalid bytes split across the probe boundary become U+FFFD.
        let mut split_invalid = vec![b'x'; BINARY_PROBE_BYTES - 1];
        split_invalid.extend_from_slice(&[0xF0, b' ', 0xE2, 0x82]);
        let mut invalid_reader = io::Cursor::new(&split_invalid);
        let invalid = TextBuffer::load_from_reader_with_limit(
            &mut invalid_reader,
            true,
            Some(split_invalid.len() as u64),
            DiskStamp::Untracked,
            split_invalid.len(),
        )
        .unwrap();
        assert!(invalid.read_only);
        assert!(invalid.buffer.rope().to_string().ends_with("\u{FFFD} \u{FFFD}"));
    }

    #[test]
    fn replace_all_stores_sparse_batch_undo_and_avoids_cr_lf_fusion() {
        let gap = "m".repeat(20_000);
        let initial = format!("foo {gap}\nbar foo\n");
        let mut buf = TextBuffer::from_str_content(&initial);
        let rev_before = buf.revision();
        let (count, after) = buf.replace_all("foo", "quux", true, Pos::default(), None);
        assert_eq!(count, 2);
        assert_eq!(buf.revision(), rev_before + 1);
        assert_eq!(after, Pos { line: 1, col: 8 });
        assert_eq!(buf.rope().to_string(), format!("quux {gap}\nbar quux\n"));
        assert!(
            buf.undo_bytes < 512,
            "batch undo should not copy unchanged text: undo_bytes={}",
            buf.undo_bytes
        );
        assert_eq!(
            buf.last_edit_span(),
            Some((
                buf.revision(),
                LineEditSpan {
                    start_line: 0,
                    old_end_line: 2,
                    new_end_line: 2,
                }
            ))
        );

        assert!(buf.undo().is_some());
        assert_eq!(buf.rope().to_string(), initial);
        assert!(!buf.is_dirty());
        assert!(buf.redo().is_some());
        assert_eq!(buf.rope().to_string(), format!("quux {gap}\nbar quux\n"));
        assert!(buf.is_dirty());

        // Replacing text between a standalone '\r' and '\n' preserves logical line counts.
        let mut del_mid = TextBuffer::from_str_content("h\na\rb\nc\n");
        let (c1, _) = del_mid.replace_all("b", "", true, Pos::default(), None);
        assert_eq!(c1, 1);
        assert_eq!(del_mid.diff_line_count(), 4);
        assert_eq!(del_mid.line_text(1), "a");
        assert_eq!(del_mid.line_text(2), "");
        assert_eq!(del_mid.line_text(3), "c");
        assert!(del_mid.undo().is_some());
        assert_eq!(del_mid.rope().to_string(), "h\na\rb\nc\n");

        let mut ins_lf = TextBuffer::from_str_content("h\na\rb\nc\n");
        let (c2, _) = ins_lf.replace_all("b", "\n", true, Pos::default(), None);
        assert_eq!(c2, 1);
        assert_eq!(ins_lf.diff_line_count(), 5);
        assert_eq!(ins_lf.line_text(2), "");
        assert_eq!(ins_lf.line_text(3), "");
        assert!(ins_lf.undo().is_some());
        assert_eq!(ins_lf.rope().to_string(), "h\na\rb\nc\n");

        // CR-dominant buffer exercises the trailing-'\r' branch when replacing
        // text directly before an LF terminator.
        let mut ins_cr = TextBuffer::from_str_content("h\ra\rb\nc\r");
        let (c3, _) = ins_cr.replace_all("b", "\n", true, Pos::default(), None);
        assert_eq!(c3, 1);
        assert_eq!(ins_cr.diff_line_count(), 5);
        assert!(ins_cr.undo().is_some());
        assert_eq!(ins_cr.rope().to_string(), "h\ra\rb\nc\r");

        // Adjacent deletions between standalone '\r' and '\n' must not fuse into CRLF,
        // including consecutive standalone '\r' runs in both sparse and dense modes.
        for (input, query, expected_lines) in [
            ("h\raa\nb\n", "a", 3),
            ("h\ra\ra\nb\n", "a", 4),
            ("h\na\r\rb\nc\n", "b", 5),
            ("\r\ra\n", "a", 3),
            ("x\ra\r\ra\ny\n", "a", 5),
        ] {
            let mut buf = TextBuffer::from_str_content(input);
            let (replaced, _) = buf.replace_all(query, "", true, Pos::default(), None);
            assert!(replaced >= 1, "input={input:?}");
            assert_eq!(buf.diff_line_count(), expected_lines, "input={input:?}");
            assert!(buf.undo().is_some(), "input={input:?}");
            assert_eq!(buf.rope().to_string(), input);
        }

        // Dense replacements must fall back to a contiguous `Single` undo entry so
        // per-edit struct/heap overhead does not blow up memory or evade accounting.
        let dense_input = "a".repeat(2_000);
        let mut dense = TextBuffer::from_str_content(&dense_input);
        let (replaced, _) = dense.replace_all("a", "b", true, Pos::default(), None);
        assert_eq!(replaced, 2_000);
        assert!(matches!(dense.undo[0].payload, EditPayload::Single(_)));
        assert_eq!(dense.undo_bytes, 4_000);
        assert!(dense.undo().is_some());
        assert_eq!(dense.rope().to_string(), dense_input);

        // Dense replacement with consecutive '\r' runs matches sparse boundary semantics.
        let dense_cr = "h\ra\r\ra\r\ra\r\ra\nb\n";
        let mut dcr = TextBuffer::from_str_content(dense_cr);
        let orig_lines = dcr.diff_line_count();
        dcr.replace_all("a", "", true, Pos::default(), None);
        assert_eq!(dcr.diff_line_count(), orig_lines);
        assert!(dcr.undo().is_some());
        assert_eq!(dcr.rope().to_string(), dense_cr);
    }

    #[test]
    fn find_in_line_unicode_handles_overlapping_bounds_and_multi_char_expansion() {
        let mut line = String::from("é");
        line.push_str(&"a".repeat(5_000));
        let query = "a".repeat(1_000);
        let q_lower = lowercase_per_char(&query);
        assert_eq!(
            find_in_line(&line, &query, Some(&q_lower), StartBound::AtOrAfter(3_000), false, false),
            Some((3_000, 4_000))
        );
        assert_eq!(
            find_in_line(&line, &query, Some(&q_lower), StartBound::Before(3_000), false, true),
            Some((2_999, 3_999))
        );
        assert_eq!(
            find_in_line(&line, &query, Some(&q_lower), StartBound::Before(0), false, true),
            None
        );

        // `İ` (U+0130) expands to `i` + combining dot above; matches landing inside
        // the expansion must be rejected without skipping an earlier valid match.
        let dotted = "i\u{0307}x\u{0130}";
        let dot_q = "\u{0307}";
        let dot_l = lowercase_per_char(dot_q);
        assert_eq!(
            find_in_line(dotted, dot_q, Some(&dot_l), StartBound::Any, false, true),
            Some((1, 2))
        );
        assert_eq!(
            find_in_line(dotted, dot_q, Some(&dot_l), StartBound::AtOrAfter(2), false, false),
            None
        );

        // Dense multi-scalar expansion collisions must stay linear via the KMP
        // fallback and still locate a valid raw-aligned match on either side.
        let repeat_n = 5_000;
        let query_n = 500;
        let core = "i\u{0307}".repeat(query_n);
        let dense_q = format!("{core}ix");
        let dense_l = lowercase_per_char(&dense_q);
        let dense_line = format!(
            "{}ix{}ix",
            "\u{0130}".repeat(repeat_n),
            "\u{0130}".repeat(repeat_n)
        );
        // Forward: first valid match starts at `repeat_n - query_n` (ends after `ix`).
        assert_eq!(
            find_in_line(&dense_line, &dense_q, Some(&dense_l), StartBound::Any, false, false),
            Some((repeat_n - query_n, repeat_n + 2))
        );
        // Backward: second valid match starts at `2 * repeat_n + 2 - query_n`.
        let second_end = 2 * repeat_n + 4;
        assert_eq!(
            find_in_line(&dense_line, &dense_q, Some(&dense_l), StartBound::Any, false, true),
            Some((2 * repeat_n + 2 - query_n, second_end))
        );
        // Non-matching dense `İ` collision ending on an expansion boundary returns `None`.
        let bad_q = format!("{core}i");
        let bad_l = lowercase_per_char(&bad_q);
        let only_dotted = "\u{0130}".repeat(repeat_n);
        assert_eq!(
            find_in_line(&only_dotted, &bad_q, Some(&bad_l), StartBound::Any, false, false),
            None
        );
        assert_eq!(
            find_in_line(&only_dotted, &bad_q, Some(&bad_l), StartBound::Any, false, true),
            None
        );

        // `find_all_in_line` / `replace_all` must recover from an overlapping hit
        // ending inside `İ` (`U+0130`) instead of skipping the trailing literal match.
        let mut shadowed = TextBuffer::from_str_content("\u{0130}\u{0130}i");
        let (replaced, after) =
            shadowed.replace_all("\u{0130}i", "X", false, Pos::default(), None);
        assert_eq!(replaced, 1);
        assert_eq!(after, Pos { line: 0, col: 2 });
        assert_eq!(shadowed.rope().to_string(), "\u{0130}X");
    }

    #[test]
    fn replace_all_filters_noop_case_insensitive_matches_and_bounds_capacity() {
        let mut dense = TextBuffer::from_str_content("FOO foo");
        let (_, dense_after) = dense.replace_all("foo", "foo", false, Pos::default(), None);
        let gap = "x".repeat(200);
        let mut sparse = TextBuffer::from_str_content(&format!("FOO {gap} foo"));
        let (_, sparse_after) = sparse.replace_all("foo", "foo", false, Pos::default(), None);
        assert_eq!(dense_after, Pos { line: 0, col: 3 });
        assert_eq!(sparse_after, Pos { line: 0, col: 3 });

        // Many unchanged sparse matches must not retain dead `Vec<TextEdit>` capacity.
        let mut mostly_noop = String::from("A");
        for _ in 0..2_000 {
            mostly_noop.push_str(&gap);
            mostly_noop.push('a');
        }
        mostly_noop.push_str(&gap);
        mostly_noop.push('A');
        let mut buf = TextBuffer::from_str_content(&mostly_noop);
        let _ = buf.replace_all("a", "a", false, Pos::default(), None);
        assert!(
            buf.undo_bytes < 512,
            "unexpectedly large undo_bytes: {}",
            buf.undo_bytes
        );

        // `load_from_probed_reader` must enforce `max_bytes` even when `read_len > max_bytes`.
        let mut probe = *b"0123456789";
        let mut empty: &[u8] = &[];
        let outcome = TextBuffer::load_from_probed_reader(
            &mut probe,
            10,
            true,
            &mut empty,
            true,
            DiskStamp::Untracked,
            5,
        )
        .unwrap();
        assert!(outcome.read_only);
        assert_eq!(outcome.buffer.rope().len_bytes(), 0);
        assert!(outcome.notice.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn write_file_atomic_resolves_chained_dangling_symlinks_and_rejects_loops() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let target = dir.path().join("final.txt");
        let link2 = sub.join("link2");
        let link1 = dir.path().join("link1");
        std::os::unix::fs::symlink("../final.txt", &link2).unwrap();
        std::os::unix::fs::symlink("sub/link2", &link1).unwrap();

        write_file_atomic(&link1, false, |w| w.write_all(b"saved")).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"saved");
        assert!(fs::symlink_metadata(&link1).unwrap().file_type().is_symlink());
        assert!(fs::symlink_metadata(&link2).unwrap().file_type().is_symlink());

        // A chain exceeding MAX_SYMLINK_HOPS fails with an error.
        let loop_dir = dir.path().join("chain");
        fs::create_dir(&loop_dir).unwrap();
        for i in 0..=MAX_SYMLINK_HOPS {
            let link = loop_dir.join(format!("l{i}"));
            let next = if i == MAX_SYMLINK_HOPS {
                "missing_target".to_owned()
            } else {
                format!("l{}", i + 1)
            };
            std::os::unix::fs::symlink(next, &link).unwrap();
        }
        let head = loop_dir.join("l0");
        let err = resolve_dangling_symlink(&head).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert!(err.to_string().contains("symbolic links"));
        let write_err = write_file_atomic(&head, false, |w| w.write_all(b"nope")).unwrap_err();
        // `fs::canonicalize` maps `ELOOP` directly to `ErrorKind::FilesystemLoop` on
        // modern Unix kernels, while the dangling-chain fallback emits `ErrorKind::Other`.
        assert!(
            write_err.kind() == io::ErrorKind::Other
                || format!("{:?}", write_err.kind()) == "FilesystemLoop",
            "unexpected error kind: {write_err:?}"
        );
    }

    #[test]
    fn dirty_syntax_from_since_tracks_multiple_independent_observers_and_overflow() {
        let mut buf = TextBuffer::from_str_content("line0\nline1\nline2\nline3\nline4\n");
        let rev0 = buf.revision();
        assert_eq!(buf.dirty_syntax_from_since(rev0), None);

        // Edit line 3, then line 1.
        let pos3 = buf.pos_to_char(Pos { line: 3, col: 0 });
        buf.replace_chars(pos3..pos3, "x", Pos { line: 3, col: 0 }, None, EditGroup::Discrete);
        let rev1 = buf.revision();
        assert_eq!(buf.dirty_syntax_from_since(rev0), Some(3));

        let pos1 = buf.pos_to_char(Pos { line: 1, col: 0 });
        buf.replace_chars(pos1..pos1, "y", Pos { line: 1, col: 0 }, None, EditGroup::Discrete);
        let rev2 = buf.revision();

        // Observer A synced at rev0 sees min(3, 1) = 1; Observer B synced at rev1 sees 1;
        // neither query mutates the log for the other.
        assert_eq!(buf.dirty_syntax_from_since(rev0), Some(1));
        assert_eq!(buf.dirty_syntax_from_since(rev1), Some(1));
        assert_eq!(buf.dirty_syntax_from_since(rev2), None);

        // Overflowing the bounded dirty log falls back safely to line 0 for lagging observers.
        for _ in 0..(MAX_SYNTAX_DIRTY_LOG + 5) {
            let p = buf.pos_to_char(Pos { line: 4, col: 0 });
            buf.replace_chars(p..p, "z", Pos { line: 4, col: 0 }, None, EditGroup::Discrete);
        }
        assert_eq!(buf.dirty_syntax_from_since(rev0), Some(0));
    }
}
