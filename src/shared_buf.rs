//! Shared in-memory file buffer registry for tabs and editor panes.
//!
//! Files opened in multiple `FileDiffTab` panes or `MarkdownViewTab` instances
//! share a single [`SharedDocument`] (holding the `TextBuffer`, undo/redo
//! history, `DiskStamp`, and file-level notices) while each pane keeps its own
//! cursor, selection, scroll offset, wrap layout, and syntax/galley caches.

use std::cell::{Ref, RefCell, RefMut};
use std::collections::HashMap;
use std::fs;
use std::ops::{Deref, DerefMut, Range};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

use ropey::Rope;

#[cfg(test)]
use crate::text_buf::EditGroup;
use crate::text_buf::{DiskStamp, LoadOutcome, Pos, TextBuffer};

static NEXT_DOC_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_CONTENT_VERSION: AtomicU64 = AtomicU64::new(1);
static GLOBAL_CHANGE_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_doc_id() -> u64 {
    NEXT_DOC_ID.fetch_add(1, Ordering::Relaxed)
}

fn next_content_version() -> u64 {
    NEXT_CONTENT_VERSION.fetch_add(1, Ordering::Relaxed)
}

fn bump_global_change_seq() {
    GLOBAL_CHANGE_SEQ.fetch_add(1, Ordering::Relaxed);
}

/// Monotonic counter incremented whenever any [`SharedBuffer`] changes content,
/// dirty state, or file metadata, used to schedule cross-viewport repaints.
pub fn global_change_seq() -> u64 {
    GLOBAL_CHANGE_SEQ.load(Ordering::Relaxed)
}

/// Canonical filesystem key used to identify when two panes or tabs refer to
/// the same file on disk, including across relative paths, `..`, and symlinks
/// (even when the target file does not exist yet).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileKey(PathBuf);

impl FileKey {
    pub fn from_path(path: &Path) -> Self {
        let raw_abs = if path.is_relative() {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(path),
                Err(_) => path.to_path_buf(),
            }
        } else {
            path.to_path_buf()
        };
        // Canonicalize the raw path first so `..` following a symlinked
        // directory is resolved by the OS against the symlink target rather
        // than collapsed lexically onto the symlink's parent.
        if let Ok(canon) = fs::canonicalize(&raw_abs) {
            return Self(crate::git_vcs::normalize_canonical_path(canon));
        }
        // When the leaf does not exist yet, canonicalize the deepest existing
        // raw ancestor before lexically normalizing the remaining suffix.
        for ancestor in raw_abs.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            if let Ok(canon_anc) = fs::canonicalize(ancestor) {
                let resolved_anc = crate::git_vcs::normalize_canonical_path(canon_anc);
                let tail = raw_abs.strip_prefix(ancestor).unwrap_or(Path::new(""));
                let joined = resolved_anc.join(tail);
                return Self(crate::normalize_path(&joined, None));
            }
        }
        Self(crate::normalize_path(&raw_abs, None))
    }
}

/// Snapshot of a [`SharedBuffer`]'s identity and mutation state so observer
/// panes and previews can detect edits, reloads, metadata updates, or buffer
/// swaps without destructive flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct BufferVersion {
    pub doc_id: u64,
    pub doc_epoch: u64,
    pub meta_epoch: u64,
    pub revision: u64,
    pub content_version: u64,
}

struct SharedDocument {
    id: u64,
    doc_epoch: u64,
    meta_epoch: u64,
    content_version: u64,
    file_key: Option<FileKey>,
    buf: TextBuffer,
    disk_stamp: DiskStamp,
    file_read_only: bool,
    file_notice: Option<String>,
    last_edit_pane_uid: Option<u64>,
}

/// Mutable borrow guard over the [`TextBuffer`] inside a [`SharedBuffer`].
/// Automatically advances `content_version` and the global change counter on
/// drop whenever the buffer's revision or dirty state changed.
pub struct SharedBufferMut<'a> {
    inner: RefMut<'a, SharedDocument>,
    prev_rev: u64,
    prev_dirty: bool,
}

impl Deref for SharedBufferMut<'_> {
    type Target = TextBuffer;

    fn deref(&self) -> &TextBuffer {
        &self.inner.buf
    }
}

impl DerefMut for SharedBufferMut<'_> {
    fn deref_mut(&mut self) -> &mut TextBuffer {
        &mut self.inner.buf
    }
}

impl Drop for SharedBufferMut<'_> {
    fn drop(&mut self) {
        let rev = self.inner.buf.revision();
        let dirty = self.inner.buf.is_dirty();
        if rev != self.prev_rev {
            self.inner.content_version = next_content_version();
            bump_global_change_seq();
        } else if dirty != self.prev_dirty {
            self.inner.meta_epoch = self.inner.meta_epoch.wrapping_add(1);
            bump_global_change_seq();
        }
    }
}

/// Cheaply cloneable handle to an in-memory document that may be shared by
/// multiple [`crate::editor_pane::EditorPane`]s and
/// [`crate::markdown_view::MarkdownViewTab`]s on the UI thread.
#[derive(Clone)]
pub struct SharedBuffer {
    inner: Rc<RefCell<SharedDocument>>,
}

impl SharedBuffer {
    pub fn new_standalone(buf: TextBuffer) -> Self {
        Self::from_load_outcome(
            LoadOutcome {
                buffer: buf,
                notice: None,
                read_only: false,
                disk_stamp: DiskStamp::Untracked,
            },
            None,
        )
    }

    pub fn from_load_outcome(outcome: LoadOutcome, file_key: Option<FileKey>) -> Self {
        Self {
            inner: Rc::new(RefCell::new(SharedDocument {
                id: next_doc_id(),
                doc_epoch: 1,
                meta_epoch: 1,
                content_version: next_content_version(),
                file_key,
                buf: outcome.buffer,
                disk_stamp: outcome.disk_stamp,
                file_read_only: outcome.read_only,
                file_notice: outcome.notice,
                last_edit_pane_uid: None,
            })),
        }
    }

    pub fn doc_id(&self) -> u64 {
        self.inner.borrow().id
    }

    pub fn content_version(&self) -> u64 {
        self.inner.borrow().content_version
    }

    pub fn version(&self) -> BufferVersion {
        let doc = self.inner.borrow();
        BufferVersion {
            doc_id: doc.id,
            doc_epoch: doc.doc_epoch,
            meta_epoch: doc.meta_epoch,
            revision: doc.buf.revision(),
            content_version: doc.content_version,
        }
    }

    pub fn file_key(&self) -> Option<FileKey> {
        self.inner.borrow().file_key.clone()
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn borrow(&self) -> Ref<'_, TextBuffer> {
        Ref::map(self.inner.borrow(), |doc| &doc.buf)
    }

    pub fn borrow_mut(&self) -> SharedBufferMut<'_> {
        let inner = self.inner.borrow_mut();
        let prev_rev = inner.buf.revision();
        let prev_dirty = inner.buf.is_dirty();
        SharedBufferMut {
            inner,
            prev_rev,
            prev_dirty,
        }
    }

    pub fn disk_stamp(&self) -> DiskStamp {
        self.inner.borrow().disk_stamp
    }

    pub fn set_disk_stamp(&self, stamp: DiskStamp) {
        let mut doc = self.inner.borrow_mut();
        if doc.disk_stamp != stamp {
            doc.disk_stamp = stamp;
            doc.meta_epoch = doc.meta_epoch.wrapping_add(1);
            bump_global_change_seq();
        }
    }

    pub fn file_read_only(&self) -> bool {
        self.inner.borrow().file_read_only
    }

    pub fn file_notice(&self) -> Option<String> {
        self.inner.borrow().file_notice.clone()
    }

    pub fn set_file_notice(&self, notice: Option<String>) {
        let mut doc = self.inner.borrow_mut();
        if doc.file_notice != notice {
            doc.file_notice = notice;
            doc.meta_epoch = doc.meta_epoch.wrapping_add(1);
            bump_global_change_seq();
        }
    }

    pub fn last_edit_pane_uid(&self) -> Option<u64> {
        self.inner.borrow().last_edit_pane_uid
    }

    pub fn set_last_edit_pane_uid(&self, uid: Option<u64>) {
        self.inner.borrow_mut().last_edit_pane_uid = uid;
    }

    /// Replaces the shared document contents in place (used on explicit Reload),
    /// advancing `doc_epoch` and `content_version` so all observing panes and
    /// previews resynchronize cleanly.
    pub fn replace_from_load(&self, outcome: LoadOutcome) {
        let mut doc = self.inner.borrow_mut();
        doc.buf = outcome.buffer;
        doc.disk_stamp = outcome.disk_stamp;
        doc.file_read_only = outcome.read_only;
        doc.file_notice = outcome.notice;
        doc.last_edit_pane_uid = None;
        doc.doc_epoch = doc.doc_epoch.wrapping_add(1);
        doc.meta_epoch = doc.meta_epoch.wrapping_add(1);
        doc.content_version = next_content_version();
        bump_global_change_seq();
    }

    /// Replaces the shared document with freshly saved content from Save As.
    pub fn replace_from_save_as(&self, buf: TextBuffer, disk_stamp: DiskStamp) {
        self.replace_from_load(LoadOutcome {
            buffer: buf,
            notice: None,
            read_only: false,
            disk_stamp,
        });
    }

    /// Creates a clean, standalone copy of the current text preserving line endings.
    pub fn clone_clean_text_buffer(&self) -> TextBuffer {
        let doc = self.inner.borrow();
        TextBuffer::from_rope_with_line_ending(doc.buf.rope().clone(), doc.buf.line_ending())
    }

    // --- Convenience forwarding methods to the inner `TextBuffer` ---

    pub fn rope(&self) -> Rope {
        self.inner.borrow().buf.rope().clone()
    }

    pub fn revision(&self) -> u64 {
        self.inner.borrow().buf.revision()
    }

    pub fn is_dirty(&self) -> bool {
        self.inner.borrow().buf.is_dirty()
    }

    pub fn can_undo(&self) -> bool {
        self.inner.borrow().buf.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.inner.borrow().buf.can_redo()
    }

    pub fn top_undo_order(&self) -> Option<u64> {
        self.inner.borrow().buf.top_undo_order()
    }

    pub fn top_redo_order(&self) -> Option<u64> {
        self.inner.borrow().buf.top_redo_order()
    }

    pub fn break_undo_coalescing(&self) {
        self.inner.borrow_mut().buf.break_undo_coalescing();
    }

    pub fn dirty_syntax_from_since(&self, seen_rev: u64) -> Option<usize> {
        self.inner.borrow().buf.dirty_syntax_from_since(seen_rev)
    }

    pub fn editor_line_count(&self) -> usize {
        self.inner.borrow().buf.editor_line_count()
    }

    pub fn diff_line_count(&self) -> usize {
        self.inner.borrow().buf.diff_line_count()
    }

    pub fn ends_with_eol(&self) -> bool {
        self.inner.borrow().buf.ends_with_eol()
    }

    pub fn line_range_raw(&self, range: Range<usize>) -> String {
        self.inner.borrow().buf.line_range_raw(range)
    }

    #[cfg(test)]
    pub fn pos_to_char(&self, pos: Pos) -> usize {
        self.inner.borrow().buf.pos_to_char(pos)
    }

    #[cfg(test)]
    pub fn replace_chars(
        &self,
        char_range: Range<usize>,
        text: &str,
        cursor_before: Pos,
        anchor_before: Option<Pos>,
        group: EditGroup,
    ) -> Pos {
        self.borrow_mut()
            .replace_chars(char_range, text, cursor_before, anchor_before, group)
    }

    pub fn clamp_pos(&self, pos: Pos) -> Pos {
        self.inner.borrow().buf.clamp_pos(pos)
    }

    pub fn first_line_prefix(&self, max_bytes: usize) -> Option<String> {
        self.inner.borrow().buf.first_line_prefix(max_bytes)
    }
}

/// Weak-referenced registry mapping canonical [`FileKey`]s to live
/// [`SharedBuffer`]s. Dropping the last tab or pane referencing a buffer
/// automatically frees it without explicit unregistration.
#[derive(Clone, Default)]
pub struct BufferRegistry {
    entries: Rc<RefCell<HashMap<FileKey, Weak<RefCell<SharedDocument>>>>>,
}

impl BufferRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &FileKey) -> Option<SharedBuffer> {
        let mut map = self.entries.borrow_mut();
        if let Some(weak) = map.get(key) {
            if let Some(rc) = weak.upgrade() {
                return Some(SharedBuffer { inner: rc });
            }
            map.remove(key);
        }
        None
    }

    pub fn get_by_path(&self, path: &Path) -> Option<SharedBuffer> {
        self.get(&FileKey::from_path(path))
    }

    /// Returns the already-registered buffer for `key` if one is alive
    /// (preserving live edits), or registers a new [`SharedBuffer`] from
    /// `outcome`.
    pub fn register_or_adopt(&self, key: FileKey, outcome: LoadOutcome) -> SharedBuffer {
        let mut map = self.entries.borrow_mut();
        map.retain(|_, w| w.strong_count() > 0);
        if let Some(rc) = map.get(&key).and_then(Weak::upgrade) {
            return SharedBuffer { inner: rc };
        }
        let shared = SharedBuffer::from_load_outcome(outcome, Some(key.clone()));
        map.insert(key, Rc::downgrade(&shared.inner));
        shared
    }

    /// Updates an existing registered buffer for `key` in place (used for
    /// explicit Reload from disk), or registers a new [`SharedBuffer`].
    pub fn register_or_replace(&self, key: FileKey, outcome: LoadOutcome) -> SharedBuffer {
        let existing = self.get(&key);
        if let Some(shared) = existing {
            shared.replace_from_load(outcome);
            return shared;
        }
        let mut map = self.entries.borrow_mut();
        map.retain(|_, w| w.strong_count() > 0);
        let shared = SharedBuffer::from_load_outcome(outcome, Some(key.clone()));
        map.insert(key, Rc::downgrade(&shared.inner));
        shared
    }

    /// Updates an existing registered buffer for `key` in place after Save As,
    /// or registers a new clean [`SharedBuffer`].
    pub fn register_or_replace_from_save_as(
        &self,
        key: FileKey,
        buf: TextBuffer,
        disk_stamp: DiskStamp,
    ) -> SharedBuffer {
        let existing = self.get(&key);
        if let Some(shared) = existing {
            shared.replace_from_save_as(buf, disk_stamp);
            return shared;
        }
        let mut map = self.entries.borrow_mut();
        map.retain(|_, w| w.strong_count() > 0);
        let shared = SharedBuffer::from_load_outcome(
            LoadOutcome {
                buffer: buf,
                notice: None,
                read_only: false,
                disk_stamp,
            },
            Some(key.clone()),
        );
        map.insert(key, Rc::downgrade(&shared.inner));
        shared
    }

    /// Removes the registry mapping for `doc_id` (used when discarding unsaved
    /// edits on closing the last editable tab while a read-only preview remains).
    pub fn evict_doc(&self, doc_id: u64) {
        let mut map = self.entries.borrow_mut();
        map.retain(|_, weak| {
            let Some(rc) = weak.upgrade() else {
                return false;
            };
            let mut doc = rc.borrow_mut();
            if doc.id == doc_id {
                doc.file_key = None;
                false
            } else {
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn file_key_normalizes_relative_and_nonexistent_paths() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let file = sub.join("hello.txt");
        fs::write(&file, "hi\n").unwrap();

        let via_dotdot = sub.join("..").join("sub").join("hello.txt");
        assert_eq!(FileKey::from_path(&file), FileKey::from_path(&via_dotdot));

        let missing_a = sub.join("missing.txt");
        let missing_b = sub.join("..").join("sub").join("missing.txt");
        assert_eq!(
            FileKey::from_path(&missing_a),
            FileKey::from_path(&missing_b)
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_key_resolves_symlinks_for_existing_and_new_files() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let real_dir = dir.path().join("real");
        let link_dir = dir.path().join("link");
        fs::create_dir(&real_dir).unwrap();
        symlink(&real_dir, &link_dir).unwrap();

        let real_file = real_dir.join("a.txt");
        fs::write(&real_file, "abc\n").unwrap();
        let link_file = dir.path().join("a_link.txt");
        symlink(&real_file, &link_file).unwrap();

        assert_eq!(
            FileKey::from_path(&real_file),
            FileKey::from_path(&link_file)
        );
        assert_eq!(
            FileKey::from_path(&real_dir.join("new.txt")),
            FileKey::from_path(&link_dir.join("new.txt"))
        );

        // `..` after a symlinked directory must resolve via the symlink target,
        // never colliding lexically with a sibling file next to the symlink.
        let nested_dir = real_dir.join("sub");
        fs::create_dir(&nested_dir).unwrap();
        let nested_link = dir.path().join("nested_link");
        symlink(&nested_dir, &nested_link).unwrap();
        let outer_file = dir.path().join("a.txt");
        fs::write(&outer_file, "outer\n").unwrap();

        let via_symlink_dotdot = nested_link.join("..").join("a.txt");
        assert_eq!(
            FileKey::from_path(&via_symlink_dotdot),
            FileKey::from_path(&real_file)
        );
        assert_ne!(
            FileKey::from_path(&via_symlink_dotdot),
            FileKey::from_path(&outer_file)
        );

        let new_via_symlink_dotdot = nested_link.join("..").join("brand_new.txt");
        assert_eq!(
            FileKey::from_path(&new_via_symlink_dotdot),
            FileKey::from_path(&real_dir.join("brand_new.txt"))
        );
        assert_ne!(
            FileKey::from_path(&new_via_symlink_dotdot),
            FileKey::from_path(&dir.path().join("brand_new.txt"))
        );
    }

    #[test]
    fn registry_adopts_replaces_and_evicts_weak_buffers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("doc.txt");
        let key = FileKey::from_path(&path);
        let reg = BufferRegistry::new();

        let first = reg.register_or_adopt(
            key.clone(),
            LoadOutcome {
                buffer: TextBuffer::from_str_content("v1\n"),
                notice: None,
                read_only: false,
                disk_stamp: DiskStamp::Untracked,
            },
        );
        first.replace_chars(0..2, "v1_edited", Pos::default(), None, EditGroup::Discrete);

        // Adopting must preserve the live edited buffer instead of overwriting it.
        let second = reg.register_or_adopt(
            key.clone(),
            LoadOutcome {
                buffer: TextBuffer::from_str_content("disk\n"),
                notice: None,
                read_only: false,
                disk_stamp: DiskStamp::Untracked,
            },
        );
        assert!(first.ptr_eq(&second));
        assert_eq!(second.rope().to_string(), "v1_edited\n");

        // Explicit replace updates both handles in place and bumps doc_epoch.
        let prev_ver = first.version();
        let reloaded = reg.register_or_replace(
            key.clone(),
            LoadOutcome {
                buffer: TextBuffer::from_str_content("v2\n"),
                notice: None,
                read_only: false,
                disk_stamp: DiskStamp::Untracked,
            },
        );
        assert!(first.ptr_eq(&reloaded));
        assert_eq!(first.rope().to_string(), "v2\n");
        assert_ne!(first.version().doc_epoch, prev_ver.doc_epoch);
        assert_ne!(first.version().content_version, prev_ver.content_version);

        // Dropping all strong handles frees the weak entry automatically.
        drop(first);
        drop(second);
        drop(reloaded);
        assert!(reg.get(&key).is_none());
    }
}
