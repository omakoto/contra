use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

use eframe::egui;

use crate::git_vcs::{
    fetch_local_lfs_object, find_local_lfs_object, format_byte_size,
    parse_lfs_pointer, read_git_blob_text_probed, try_find_repo_root, GitBlobTextLoad,
    LfsCancelToken,
    LfsFetchError, LfsPointer, MAX_LFS_POINTER_BYTES,
};
use crate::text_buf::{DiskStamp, LoadOutcome, TextBuffer};

use super::bars::format_size_with_bytes;

pub struct PaneSpec {
    pub label: String,
    pub path: Option<PathBuf>,
    pub save_path: Option<PathBuf>,
    pub source: PaneSource,
    pub reload_source: Option<PaneSource>,
}

#[derive(Clone)]
pub enum PaneSource {
    File(PathBuf),
    GitBlob {
        repo_root: PathBuf,
        spec: OsString,
        syntax_hint: PathBuf,
        missing_notice: String,
        /// Optional working-tree path to compare against the loaded blob; when it
        /// is a regular file with byte-for-byte identical content, the pane binds
        /// to this working-tree file as editable.
        worktree_match: Option<PathBuf>,
    },
    Empty {
        notice: Option<String>,
        read_only: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PaneLfsInfo {

    pub(super) repo_root: PathBuf,
    pub(super) pointer: LfsPointer,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PaneLfsState {

    pub(super) info: Option<PaneLfsInfo>,
    pub(super) showing_content: bool,
    pub(super) requested_content: bool,
    /// `true` when `showing_content` actually loaded the cached LFS object rather
    /// than falling back to the raw pointer due to a cache miss or read error.
    pub(super) content_loaded: bool,
    /// Active loader mode for this pane while `pane.loading` is `true`, so an
    /// overlapping reload batch preserves it accurately.
    pub(super) in_flight_mode: Option<LfsLoadMode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LfsLoadMode {
    DetectOnly,
    /// Load cached LFS content when available; on cache miss, keep pointer with notice.
    ResolveCache,
    /// Load cached LFS content when available; on cache miss, ask whether to fetch it.
    ResolveCachePrompt,
    /// Fetch the confirmed LFS pointer via `git lfs smudge` into local cache, then load it.
    FetchAndResolve(LfsPointer),
    Disabled,
}

impl LfsLoadMode {
    pub(super) fn resolves_lfs(&self) -> bool {
        matches!(
            self,
            Self::ResolveCache | Self::ResolveCachePrompt | Self::FetchAndResolve(_)
        )
    }

    pub(super) fn fetch_pointer(&self) -> Option<&LfsPointer> {
        match self {
            Self::FetchAndResolve(ptr) => Some(ptr),
            _ => None,
        }
    }
}

pub(crate) struct PrefetchedFileLoad {
    pub(super) rx: Receiver<Vec<LoadedPane>>,
    pub(super) cancel: Arc<LfsCancelToken>,
}

pub(crate) fn prefetch_file_load(
    notifier: crate::RepaintNotifier,
    specs: &[PaneSpec],
) -> Option<PrefetchedFileLoad> {
    let mut file_jobs = Vec::new();
    for (index, spec) in specs.iter().enumerate() {
        if matches!(spec.source, PaneSource::File(_) | PaneSource::GitBlob { .. }) {
            file_jobs.push(LoadJob {
                index,
                source: spec.source.clone(),
                lfs_mode: LfsLoadMode::DetectOnly,
                is_reload: false,
                confirmed_discard: false,
            });
        }
    }
    if file_jobs.is_empty() {
        None
    } else {
        let (rx, cancel) = spawn_file_loader_with_notifier(notifier, file_jobs);
        Some(PrefetchedFileLoad { rx, cancel })
    }
}

pub(super) struct LoadJob {
    pub(super) index: usize,
    pub(super) source: PaneSource,
    pub(super) lfs_mode: LfsLoadMode,
    /// `true` for explicit user Reload (`Ctrl+R` / conflict reload), which
    /// replaces any existing shared buffer in place rather than adopting it.
    pub(super) is_reload: bool,
    /// `true` when the user explicitly confirmed discarding unsaved edits
    /// before starting this reload.
    pub(super) confirmed_discard: bool,
}

pub(super) struct LoadedPane {
    pub(super) index: usize,
    pub(super) is_reload: bool,
    pub(super) confirmed_discard: bool,
    pub(super) syntax_hint: Option<PathBuf>,
    pub(super) outcome: Result<LoadOutcome, String>,
    pub(super) force_read_only: bool,
    pub(super) bound_worktree: Option<PathBuf>,
    pub(super) lfs_info: Option<PaneLfsInfo>,
    pub(super) resolved_lfs: bool,
    pub(super) lfs_content_loaded: bool,
    pub(super) prompt_fetch_lfs: bool,
}


/// Returns the file's `DiskStamp` when `path` is a regular working-tree file
/// whose raw bytes match `blob_bytes` identically.
///
/// Rejects symlinks, non-regular files, and files modified concurrently during
/// comparison so the pane only binds to an exact, stable working-tree match.
#[cfg(test)]
pub(super) fn match_worktree_file(path: &Path, blob_bytes: &[u8]) -> Option<DiskStamp> {
    match_worktree_file_chunks(path, blob_bytes.len() as u64, std::iter::once(blob_bytes))
}

fn match_worktree_file_rope(path: &Path, rope: &ropey::Rope) -> Option<DiskStamp> {
    match_worktree_file_chunks(path, rope.len_bytes() as u64, rope.chunks().map(str::as_bytes))
}

fn match_worktree_file_chunks<'a>(
    path: &Path,
    expected_len: u64,
    mut chunks: impl Iterator<Item = &'a [u8]>,
) -> Option<DiskStamp> {
    let sym_meta = fs::symlink_metadata(path).ok()?;
    if !sym_meta.file_type().is_file() || sym_meta.len() != expected_len {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() != expected_len {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if sym_meta.dev() != meta.dev() || sym_meta.ino() != meta.ino() {
            return None;
        }
    }
    let stamp = DiskStamp::from_metadata(&meta);
    let mut buf = [0u8; 64 * 1024];
    let mut current: &[u8] = &[];
    let mut total = 0u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        total = total.checked_add(n as u64)?;
        if total > expected_len {
            return None;
        }
        let mut slice = &buf[..n];
        while !slice.is_empty() {
            if current.is_empty() {
                current = chunks.next()?;
            }
            let take = slice.len().min(current.len());
            if slice[..take] != current[..take] {
                return None;
            }
            slice = &slice[take..];
            current = &current[take..];
        }
    }
    if total != expected_len || !current.is_empty() || chunks.any(|c| !c.is_empty()) {
        return None;
    }
    let after_meta = file.metadata().ok()?;
    if DiskStamp::from_metadata(&after_meta) != stamp {
        return None;
    }
    // Re-stat the path itself so an atomic rename/delete/symlink swap after open is rejected.
    let after_path_meta = fs::symlink_metadata(path).ok()?;
    if !after_path_meta.file_type().is_file() || DiskStamp::from_metadata(&after_path_meta) != stamp
    {
        return None;
    }
    Some(stamp)
}

pub(super) fn detect_buffer_lfs_info(path: &Path, buf: &TextBuffer) -> Option<PaneLfsInfo> {
    if buf.rope().len_bytes() > MAX_LFS_POINTER_BYTES {
        return None;
    }
    let text = buf.rope().to_string();
    let pointer = parse_lfs_pointer(text.as_bytes())?;
    let repo_root = try_find_repo_root(path)?;
    Some(PaneLfsInfo { repo_root, pointer })
}

fn format_missing_lfs_notice(pointer: &LfsPointer) -> String {
    format!(
        "LFS object not in local cache (sha256:{}..., {}). Showing LFS pointer; run 'git lfs fetch' to download.",
        pointer.short_oid(),
        format_byte_size(pointer.size),
    )
}

enum LocalLfsResolution {
    /// Cached object was loaded (may be text, lossy UTF-8, or binary notice).
    Loaded(LoadOutcome),
    /// Object is absent from local cache during an explicit toggle; keep pointer and prompt to fetch.
    PromptFetch(LoadOutcome),
    /// Object is absent or unreadable during reload; keep checkbox checked with warning banner.
    FallbackChecked(LoadOutcome),
    /// Explicit remote fetch failed or was cancelled; revert checkbox to unchecked with notice.
    FetchFailed(LoadOutcome),
}

fn load_cached_lfs_object(obj_path: &Path, pointer: &LfsPointer) -> io::Result<LoadOutcome> {
    let mut outcome = TextBuffer::load_from_path(obj_path)?;
    if let DiskStamp::Present(stamp) = outcome.disk_stamp {
        if stamp.len != pointer.size {
            let mismatch = format!(
                "Cached LFS object size ({}) differs from pointer size ({}).",
                format_size_with_bytes(stamp.len),
                format_size_with_bytes(pointer.size),
            );
            outcome.notice = Some(match outcome.notice.take() {
                Some(existing) => format!("{existing} {mismatch}"),
                None => mismatch,
            });
        }
    }
    outcome.read_only = true;
    outcome.disk_stamp = DiskStamp::Untracked;
    Ok(outcome)
}

struct AppliedLfs {
    outcome: LoadOutcome,
    force_read_only: bool,
    resolved_lfs: bool,
    content_loaded: bool,
    prompt_fetch: bool,
}

fn apply_lfs_resolution(
    resolution: LocalLfsResolution,
    default_read_only: bool,
) -> AppliedLfs {
    match resolution {
        LocalLfsResolution::Loaded(outcome) => AppliedLfs {
            outcome,
            force_read_only: true,
            resolved_lfs: true,
            content_loaded: true,
            prompt_fetch: false,
        },
        LocalLfsResolution::FallbackChecked(outcome) => AppliedLfs {
            outcome,
            force_read_only: true,
            resolved_lfs: true,
            content_loaded: false,
            prompt_fetch: false,
        },
        LocalLfsResolution::PromptFetch(outcome) => AppliedLfs {
            outcome,
            force_read_only: default_read_only,
            resolved_lfs: false,
            content_loaded: false,
            prompt_fetch: true,
        },
        LocalLfsResolution::FetchFailed(outcome) => AppliedLfs {
            outcome,
            force_read_only: default_read_only,
            resolved_lfs: false,
            content_loaded: false,
            prompt_fetch: false,
        },
    }
}

fn resolve_missing_lfs_object(
    repo_root: &Path,
    pointer: &LfsPointer,
    mut pointer_outcome: LoadOutcome,
    mode: &LfsLoadMode,
    cancel: &LfsCancelToken,
) -> LocalLfsResolution {
    match mode {
        LfsLoadMode::ResolveCachePrompt => LocalLfsResolution::PromptFetch(pointer_outcome),
        LfsLoadMode::FetchAndResolve(expected) => {
            if pointer.oid != expected.oid {
                pointer_outcome.notice = Some(format!(
                    "LFS pointer changed before fetch (expected sha256:{}..., found sha256:{}...). Click 'LFS content' again to confirm.",
                    expected.short_oid(),
                    pointer.short_oid(),
                ));
                return LocalLfsResolution::FetchFailed(pointer_outcome);
            }
            match fetch_local_lfs_object(repo_root, pointer, cancel) {
                Ok(obj_path) => match load_cached_lfs_object(&obj_path, pointer) {
                    Ok(outcome) => LocalLfsResolution::Loaded(outcome),
                    Err(err) => {
                        pointer_outcome.notice = Some(format!(
                            "Fetched LFS object, but failed to read {}: {err}. Showing LFS pointer.",
                            obj_path.display()
                        ));
                        LocalLfsResolution::FetchFailed(pointer_outcome)
                    }
                },
                Err(LfsFetchError::Cancelled) => LocalLfsResolution::FetchFailed(pointer_outcome),
                Err(LfsFetchError::Failed(err)) => {
                    let detail = err.trim_end_matches('.');
                    pointer_outcome.notice = Some(format!(
                        "Failed to fetch LFS object: {detail}. Showing LFS pointer."
                    ));
                    LocalLfsResolution::FetchFailed(pointer_outcome)
                }
            }
        }
        _ => {
            pointer_outcome.read_only = true;
            pointer_outcome.notice = Some(format_missing_lfs_notice(pointer));
            LocalLfsResolution::FallbackChecked(pointer_outcome)
        }
    }
}

fn resolve_local_lfs_outcome(
    repo_root: &Path,
    pointer: &LfsPointer,
    mut pointer_outcome: LoadOutcome,
    mode: &LfsLoadMode,
    cancel: &LfsCancelToken,
) -> LocalLfsResolution {
    match find_local_lfs_object(repo_root, pointer) {
        Ok(Some(obj_path)) => match load_cached_lfs_object(&obj_path, pointer) {
            Ok(outcome) => LocalLfsResolution::Loaded(outcome),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                resolve_missing_lfs_object(repo_root, pointer, pointer_outcome, mode, cancel)
            }
            Err(err) => {
                pointer_outcome.notice = Some(format!(
                    "Failed to read cached LFS object {}: {err}. Showing LFS pointer.",
                    obj_path.display()
                ));
                if matches!(mode, LfsLoadMode::FetchAndResolve(_)) {
                    LocalLfsResolution::FetchFailed(pointer_outcome)
                } else {
                    pointer_outcome.read_only = true;
                    LocalLfsResolution::FallbackChecked(pointer_outcome)
                }
            }
        },
        Ok(None) => resolve_missing_lfs_object(repo_root, pointer, pointer_outcome, mode, cancel),
        Err(err) => {
            let detail = err.trim_end_matches('.');
            pointer_outcome.notice = Some(format!(
                "Failed to locate local LFS cache: {detail}. Showing LFS pointer."
            ));
            if matches!(mode, LfsLoadMode::FetchAndResolve(_)) {
                LocalLfsResolution::FetchFailed(pointer_outcome)
            } else {
                pointer_outcome.read_only = true;
                LocalLfsResolution::FallbackChecked(pointer_outcome)
            }
        }
    }
}

fn load_file_pane(
    index: usize,
    path: PathBuf,
    lfs_mode: &LfsLoadMode,
    is_reload: bool,
    confirmed_discard: bool,
    cancel: &LfsCancelToken,
) -> LoadedPane {
    let mut force_read_only = false;
    let mut lfs_info = None;
    let mut resolved_lfs = false;
    let mut lfs_content_loaded = false;
    let mut prompt_fetch_lfs = false;
    let outcome = match TextBuffer::load_from_path(&path) {
        Ok(loaded) => {
            if !matches!(lfs_mode, LfsLoadMode::Disabled)
                && matches!(loaded.disk_stamp, DiskStamp::Present(_))
                && !loaded.read_only
            {
                lfs_info = detect_buffer_lfs_info(&path, &loaded.buffer);
            }
            if let Some(info) = lfs_info.as_ref().filter(|_| lfs_mode.resolves_lfs()) {
                let applied = apply_lfs_resolution(
                    resolve_local_lfs_outcome(
                        &info.repo_root,
                        &info.pointer,
                        loaded,
                        lfs_mode,
                        cancel,
                    ),
                    false,
                );
                force_read_only = applied.force_read_only;
                resolved_lfs = applied.resolved_lfs;
                lfs_content_loaded = applied.content_loaded;
                prompt_fetch_lfs = applied.prompt_fetch;
                Ok(applied.outcome)
            } else {
                Ok(loaded)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(LoadOutcome {
            buffer: TextBuffer::new(),
            notice: Some(format!("File does not exist yet: {}", path.display())),
            read_only: false,
            disk_stamp: DiskStamp::Missing,
        }),
        Err(err) => Err(format!("Failed to read {}: {err}", path.display())),
    };
    LoadedPane {
        index,
        is_reload,
        confirmed_discard,
        syntax_hint: Some(path),
        outcome,
        force_read_only,
        bound_worktree: None,
        lfs_info,
        resolved_lfs,
        lfs_content_loaded,
        prompt_fetch_lfs,
    }
}

#[allow(clippy::too_many_arguments)]
fn load_git_blob_pane(
    index: usize,
    repo_root: PathBuf,
    spec: OsString,
    syntax_hint: PathBuf,
    missing_notice: String,
    worktree_match: Option<PathBuf>,
    lfs_mode: &LfsLoadMode,
    is_reload: bool,
    confirmed_discard: bool,
    cancel: &LfsCancelToken,
) -> LoadedPane {
    let mut force_read_only = true;
    let mut bound_worktree = None;
    let mut lfs_info = None;
    let mut resolved_lfs = false;
    let mut lfs_content_loaded = false;
    let mut prompt_fetch_lfs = false;
    let check_lfs = !matches!(lfs_mode, LfsLoadMode::Disabled);
    let outcome = match read_git_blob_text_probed(&repo_root, &spec, check_lfs, cancel) {
        Ok(GitBlobTextLoad::Text(blob)) => {
            if let Some(pointer) = blob.lfs_pointer {
                lfs_info = Some(PaneLfsInfo {
                    repo_root: repo_root.clone(),
                    pointer,
                });
            }
            let mut outcome = blob.outcome;
            if let Some(info) = lfs_info.as_ref().filter(|_| lfs_mode.resolves_lfs()) {
                let applied = apply_lfs_resolution(
                    resolve_local_lfs_outcome(
                        &info.repo_root,
                        &info.pointer,
                        outcome,
                        lfs_mode,
                        cancel,
                    ),
                    true,
                );
                outcome = applied.outcome;
                force_read_only = applied.force_read_only;
                resolved_lfs = applied.resolved_lfs;
                lfs_content_loaded = applied.content_loaded;
                prompt_fetch_lfs = applied.prompt_fetch;
            } else if !outcome.read_only {
                if let Some(wt_path) = worktree_match {
                    // Valid UTF-8 blobs retain exact raw bytes in `rope`, so we can
                    // verify the worktree file without keeping a contiguous copy.
                    if let Some(stamp) = match_worktree_file_rope(&wt_path, outcome.buffer.rope()) {
                        outcome.disk_stamp = stamp;
                        force_read_only = false;
                        bound_worktree = Some(wt_path);
                    }
                }
            }
            Ok(outcome)
        }
        Ok(GitBlobTextLoad::Binary) => Ok(TextBuffer::binary_load_outcome()),
        Ok(GitBlobTextLoad::Missing) => Ok(LoadOutcome {
            buffer: TextBuffer::new(),
            notice: Some(missing_notice),
            read_only: true,
            disk_stamp: DiskStamp::Untracked,
        }),
        Err(err) => Err(err),
    };
    LoadedPane {
        index,
        is_reload,
        confirmed_discard,
        syntax_hint: Some(syntax_hint),
        outcome,
        force_read_only,
        bound_worktree,
        lfs_info,
        resolved_lfs,
        lfs_content_loaded,
        prompt_fetch_lfs,
    }
}

pub(super) fn spawn_file_loader(
    ctx: egui::Context,
    jobs: Vec<LoadJob>,
) -> (Receiver<Vec<LoadedPane>>, Arc<LfsCancelToken>) {
    spawn_file_loader_with_notifier(crate::RepaintNotifier::from_ctx(ctx), jobs)
}

pub(super) fn spawn_file_loader_with_notifier(
    notifier: crate::RepaintNotifier,
    jobs: Vec<LoadJob>,
) -> (Receiver<Vec<LoadedPane>>, Arc<LfsCancelToken>) {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let worker_cancel = Arc::clone(&cancel);
    thread::Builder::new()
        .name("contra-loader".into())
        .spawn(move || {
            let run_job = |job: LoadJob| match job.source {
                PaneSource::File(path) => load_file_pane(
                    job.index,
                    path,
                    &job.lfs_mode,
                    job.is_reload,
                    job.confirmed_discard,
                    &worker_cancel,
                ),
                PaneSource::GitBlob {
                    repo_root,
                    spec,
                    syntax_hint,
                    missing_notice,
                    worktree_match,
                } => load_git_blob_pane(
                    job.index,
                    repo_root,
                    spec,
                    syntax_hint,
                    missing_notice,
                    worktree_match,
                    &job.lfs_mode,
                    job.is_reload,
                    job.confirmed_discard,
                    &worker_cancel,
                ),
                PaneSource::Empty { .. } => {
                    unreachable!("empty pane sources are not queued for async loading")
                }
            };
            // Run blocking file/Git I/O on dedicated scoped threads rather than
            // Rayon's global CPU pool so slow or blocked reads cannot starve diffs.
            let results: Vec<LoadedPane> = if jobs.len() <= 1 {
                jobs.into_iter().map(run_job).collect()
            } else {
                thread::scope(|s| {
                    let handles: Vec<_> = jobs
                        .into_iter()
                        .map(|job| {
                            let run = &run_job;
                            s.spawn(move || run(job))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("pane loader worker panicked"))
                        .collect()
                })
            };
            let _ = tx.send(results);
            notifier.request_repaint();
        })
        .expect("failed to spawn file loader thread");
    (rx, cancel)
}

