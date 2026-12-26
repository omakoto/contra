use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use eframe::egui;

use crate::tree_list::{run_bounded_par_for_each, FileLineDelta, LineDeltaBatcher, LineDeltaMsg};

mod actions;
mod cli;
mod lfs;
mod parse;
mod tree;

#[cfg(test)]
mod tests;

pub use actions::{delete_worktree_entries, revert_entries};
pub(crate) use cli::git_diff_arg_consumes_next;
use cli::validate_git_diff_args;
pub use cli::{GitDiffCliSpec, GitDiffMode, GitDiffRequest, GitSide};
pub(crate) use lfs::{
    configure_fast_process_group, configure_isolated_process_group, finish_stderr,
    spawn_stderr_collector, SUBPROCESS_STDERR_CAP, SUBPROCESS_STDERR_DRAIN_WAIT,
};
use lfs::{trim_trailing_newlines, wait_cancellable_child};
pub use lfs::{
    fetch_local_lfs_object, find_local_lfs_object, format_byte_size, parse_lfs_pointer,
    LfsCancelToken, LfsFetchError, LfsPointer, MAX_LFS_POINTER_BYTES,
};
use parse::{parse_diff_numstat_z, parse_diff_raw_z_checked, parse_porcelain_v2_z};
#[cfg(test)]
pub use parse::parse_diff_raw_z;
#[cfg(test)]
pub use parse::parse_porcelain_z;
pub use tree::{
    any_matching_dir_entry, build_git_tree, collect_all_git_dir_paths,
    collect_initial_expanded_dirs, collect_matching_dir_entries, flatten_git_tree,
    row_is_untracked, FlatGitRow, GitEntry, GitStatusKind, GitTreeFilter, GitTreeNode,
};

/// Well-known SHA-1 of Git's empty tree object (`git hash-object -t tree /dev/null`),
/// used as the left base when diffing a root commit with no parent.
pub const EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Minimum abbreviated commit hash length passed to display-oriented `git log`
/// calls so repo-local overrides (such as ABFS's `core.abbrev = 40`) do not
/// expand compact hash columns, while still letting Git lengthen on collisions.
pub(crate) const SHORT_HASH_ABBREV_ARG: &str = "--abbrev=8";

/// Builds a Git blob specification such as `HEAD:<path>` or `:2:<path>` while
/// preserving arbitrary non-UTF-8 path bytes on Unix.
pub fn git_blob_spec(prefix: &str, rel_path: &Path) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let path_bytes = rel_path.as_os_str().as_bytes();
        let mut raw = Vec::with_capacity(prefix.len() + path_bytes.len());
        raw.extend_from_slice(prefix.as_bytes());
        raw.extend_from_slice(path_bytes);
        OsString::from_vec(raw)
    }
    #[cfg(not(unix))]
    {
        let mut spec = OsString::from(prefix);
        spec.push(rel_path.to_string_lossy().replace('\\', "/"));
        spec
    }
}

pub(crate) fn bytes_to_path_buf(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Isolates a subprocess (`git` or tools like `repo` that invoke `git`) from
/// inherited repo-pinning variables (`GIT_DIR`, `GIT_WORK_TREE`, etc.), locale
/// overrides, and forced software GL fallback.
pub(crate) fn sanitize_git_env(cmd: &mut Command) {
    crate::clear_inherited_gl_fallback(cmd);
    cmd.env("LC_ALL", "C")
        .env_remove("LANGUAGE")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_PREFIX")
        .env("GIT_OPTIONAL_LOCKS", "0");
}

/// Creates a `git` command pinned to the C locale and isolated from inherited
/// repo-pinning variables (`GIT_DIR`, `GIT_WORK_TREE`, etc.) so `-C <dir>`
/// always targets the intended repository even when launched from hooks or aliases.
pub(crate) fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    sanitize_git_env(&mut cmd);
    cmd.arg("-C").arg(dir);
    cmd
}

/// Creates a `git` command with literal pathspec semantics so repository paths
/// containing glob characters (`*`, `?`, `[...]`) or leading `:` match only exact
/// paths, clearing conflicting inherited pathspec variables first.
pub(crate) fn git_literal_command(dir: &Path) -> Command {
    let mut cmd = git_command(dir);
    cmd.env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS")
        .env("GIT_LITERAL_PATHSPECS", "1");
    cmd
}

/// Splits `paths` into batches bounded by both item count and total path bytes
/// so git invocations stay well below OS argv limits (including Windows' 32 KiB
/// `CreateProcessW` cap).
pub(crate) fn chunk_paths_for_argv<'a>(paths: &'a [&'a Path]) -> Vec<&'a [&'a Path]> {
    const MAX_PATHS_PER_CALL: usize = 256;
    const MAX_BYTES_PER_CALL: usize = 16 * 1024;
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < paths.len() {
        let mut end = start;
        let mut bytes = 0usize;
        while end < paths.len() && (end - start) < MAX_PATHS_PER_CALL {
            let len = paths[end].as_os_str().len().saturating_add(4);
            if end > start && bytes + len > MAX_BYTES_PER_CALL {
                break;
            }
            bytes += len;
            end += 1;
        }
        chunks.push(&paths[start..end]);
        start = end;
    }
    chunks
}

pub struct GitScanResult {
    pub resolved_request: Option<GitDiffRequest>,
    pub entries: Result<Vec<GitEntry>, String>,
    pub tree: Vec<GitTreeNode>,
    pub header_summary: Option<String>,
    pub elapsed_ms: f32,
    pub cancelled: bool,
}

pub struct GitScanHandle {
    pub rx: Receiver<GitScanResult>,
    pub cancel: Arc<LfsCancelToken>,
}

impl GitScanHandle {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

impl Drop for GitScanHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(any(test, windows))]
fn is_windows_reserved_component(component: &str) -> bool {
    if component.ends_with('.') || component.ends_with(' ') {
        return true;
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Strips a Windows verbatim path prefix (`\\?\C:\...` or `\\?\UNC\server\share\...`)
/// when the resulting Win32 path is safe under `MAX_PATH` and contains no reserved
/// device names or trailing dots/spaces, so user-visible repo roots and `git -C`
/// arguments stay readable.
#[cfg(any(test, windows))]
fn strip_windows_verbatim_str(raw: &str) -> Option<String> {
    const WINDOWS_MAX_PATH: usize = 260;
    let (candidate, components_str) = if let Some(unc_rest) = raw.strip_prefix(r"\\?\UNC\") {
        if unc_rest.is_empty() {
            return None;
        }
        (format!(r"\\{unc_rest}"), unc_rest)
    } else {
        let rest = raw.strip_prefix(r"\\?\")?;
        let bytes = rest.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || (bytes[2] != b'\\' && bytes[2] != b'/')
        {
            return None;
        }
        (rest.to_owned(), &rest[3..])
    };

    if candidate.len() >= WINDOWS_MAX_PATH {
        return None;
    }
    if components_str
        .split(['\\', '/'])
        .filter(|c| !c.is_empty())
        .any(is_windows_reserved_component)
    {
        return None;
    }
    Some(candidate)
}

#[cfg(windows)]
pub(crate) fn normalize_canonical_path(path: PathBuf) -> PathBuf {
    path.to_str()
        .and_then(strip_windows_verbatim_str)
        .map(PathBuf::from)
        .unwrap_or(path)
}

#[cfg(not(windows))]
pub(crate) fn normalize_canonical_path(path: PathBuf) -> PathBuf {
    path
}

/// Repository-discovery override variables preserved by `sanitize_git_env`
/// (`GIT_DIR` and `GIT_WORK_TREE` are intentionally stripped for subprocess isolation).
const GIT_PATH_OVERRIDE_ENVS: &[&str] = &["GIT_CEILING_DIRECTORIES"];

fn has_git_path_override_env() -> bool {
    GIT_PATH_OVERRIDE_ENVS
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()))
}

/// Fast pure-Rust repository root lookup that walks ancestors for a `.git`
/// directory or gitfile without spawning a `git` subprocess. Returns `None`
/// when `GIT_CEILING_DIRECTORIES` is active (while `GIT_DIR` and `GIT_WORK_TREE`
/// are ignored to match `sanitize_git_env`), when `path` is inside `.git`, or
/// when no `.git` marker is found.
pub fn find_repo_root_fast(path: &Path) -> Option<PathBuf> {
    if has_git_path_override_env() {
        return None;
    }
    let dir = if path.is_dir() {
        path
    } else {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    };
    let canon = normalize_canonical_path(dir.canonicalize().ok()?);
    if canon
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(name) if name == ".git"))
    {
        return None;
    }
    for ancestor in canon.ancestors() {
        if ancestor.join(".git").exists() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

fn find_repo_root_via_git(path: &Path) -> Result<PathBuf, String> {
    let dir = if path.is_dir() {
        path
    } else {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    };
    let output = git_command(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|err| format!("Failed to run git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Not a Git repository ({}): {}",
            path.display(),
            stderr.trim()
        ));
    }
    let raw = trim_trailing_newlines(&output.stdout);
    Ok(bytes_to_path_buf(raw))
}

/// Returns `Some(repo_root)` when `path` exists inside a Git working tree, or `None`
/// otherwise. Avoids spawning `git` outside repositories unless
/// `GIT_CEILING_DIRECTORIES` is active (`GIT_DIR` and `GIT_WORK_TREE` are stripped
/// by `sanitize_git_env`).
pub fn try_find_repo_root(path: &Path) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    if has_git_path_override_env() {
        find_repo_root_via_git(path).ok()
    } else {
        find_repo_root_fast(path)
    }
}

pub fn find_repo_root(path: &Path) -> Result<PathBuf, String> {
    if let Some(root) = find_repo_root_fast(path) {
        return Ok(root);
    }
    find_repo_root_via_git(path)
}

pub fn repo_relative_path(repo_root: &Path, file_path: &Path) -> Result<PathBuf, String> {
    let abs_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    // Canonicalize only the parent directory so tracked symlinks retain their repository path.
    let abs_file = match (file_path.parent(), file_path.file_name()) {
        (Some(parent), Some(name)) => {
            let dir = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            dir.canonicalize()
                .map(|p| p.join(name))
                .unwrap_or_else(|_| file_path.to_path_buf())
        }
        _ => file_path
            .canonicalize()
            .unwrap_or_else(|_| file_path.to_path_buf()),
    };
    let rel = abs_file.strip_prefix(&abs_root).map_err(|_| {
        format!(
            "{} is outside repository root {}",
            file_path.display(),
            repo_root.display()
        )
    })?;
    #[cfg(unix)]
    {
        Ok(rel.to_path_buf())
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(rel.to_string_lossy().replace('\\', "/")))
    }
}

pub fn spawn_git_scan(ctx: egui::Context, request: GitDiffRequest) -> GitScanHandle {
    spawn_git_scan_with_notifier(crate::RepaintNotifier::from_ctx(ctx), request)
}

pub fn spawn_git_scan_with_notifier(
    notifier: crate::RepaintNotifier,
    request: GitDiffRequest,
) -> GitScanHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let worker_cancel = Arc::clone(&cancel);
    let _ = thread::Builder::new()
        .name("contra-git-scan".into())
        .spawn(move || {
            let started = Instant::now();
            let header_summary = resolve_header_summary(&request, &worker_cancel);
            let (entries, tree, cancelled) = match run_git_scan_cancellable(&request, &worker_cancel)
            {
                Ok(Some(entries)) => {
                    let tree = build_git_tree(&entries);
                    (Ok(entries), tree, false)
                }
                Ok(None) => (Ok(Vec::new()), Vec::new(), true),
                Err(err) => (Err(err), Vec::new(), worker_cancel.is_cancelled()),
            };
            let _ = tx.send(GitScanResult {
                resolved_request: None,
                entries,
                tree,
                header_summary,
                elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
                cancelled,
            });
            notifier.request_repaint();
        });
    GitScanHandle { rx, cancel }
}

/// Resolves a `--git-diff` CLI specification and runs the scan on a single
/// background thread so `git rev-parse` / `merge-base` never block window startup.
pub fn spawn_deferred_git_diff_scan(
    notifier: crate::RepaintNotifier,
    spec: GitDiffCliSpec,
) -> GitScanHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let worker_cancel = Arc::clone(&cancel);
    let _ = thread::Builder::new()
        .name("contra-git-scan".into())
        .spawn(move || {
            let started = Instant::now();
            let result = if worker_cancel.is_cancelled() {
                GitScanResult {
                    resolved_request: None,
                    entries: Ok(Vec::new()),
                    tree: Vec::new(),
                    header_summary: None,
                    elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
                    cancelled: true,
                }
            } else {
                match spec.resolve() {
                    Ok(request) => {
                        let header_summary = resolve_header_summary(&request, &worker_cancel);
                        let (entries, tree, cancelled) =
                            match run_git_scan_cancellable(&request, &worker_cancel) {
                                Ok(Some(entries)) => {
                                    let tree = build_git_tree(&entries);
                                    (Ok(entries), tree, false)
                                }
                                Ok(None) => (Ok(Vec::new()), Vec::new(), true),
                                Err(err) => (Err(err), Vec::new(), worker_cancel.is_cancelled()),
                            };
                        GitScanResult {
                            resolved_request: Some(request),
                            entries,
                            tree,
                            header_summary,
                            elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
                            cancelled,
                        }
                    }
                    Err(err) => GitScanResult {
                        resolved_request: None,
                        entries: Err(err),
                        tree: Vec::new(),
                        header_summary: None,
                        elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
                        cancelled: worker_cancel.is_cancelled(),
                    },
                }
            };
            let _ = tx.send(result);
            notifier.request_repaint();
        });
    GitScanHandle { rx, cancel }
}

pub(super) fn run_cancellable_output(
    cmd: &mut Command,
    cancel: &LfsCancelToken,
) -> io::Result<Option<std::process::Output>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    configure_fast_process_group(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0");
    let mut child = cmd.spawn()?;
    if !cancel.register_pid(child.id()) {
        cancel.terminate_and_clear(&mut child);
        return Ok(None);
    }
    let stderr_collector = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, SUBPROCESS_STDERR_CAP));
    let mut stdout = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        if let Err(err) = pipe.read_to_end(&mut stdout) {
            drop(pipe);
            cancel.terminate_and_clear(&mut child);
            if cancel.is_cancelled() {
                return Ok(None);
            }
            return Err(err);
        }
    }
    let Some(status) = wait_cancellable_child(cancel, &mut child)? else {
        return Ok(None);
    };
    let stderr = finish_stderr(
        stderr_collector,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    Ok(Some(std::process::Output {
        status,
        stdout,
        stderr,
    }))
}

fn resolve_header_summary(request: &GitDiffRequest, cancel: &LfsCancelToken) -> Option<String> {
    let target_rev = match (&request.left, &request.right) {
        (_, GitSide::Tree { rev, .. }) if rev != EMPTY_TREE_SHA => Some(rev.as_str()),
        (GitSide::Tree { rev, .. }, _) if rev != EMPTY_TREE_SHA && rev != "HEAD" => {
            Some(rev.as_str())
        }
        _ => None,
    }?;
    let mut cmd = git_command(&request.repo_root);
    cmd.args([
        "log",
        "-1",
        "--no-show-signature",
        SHORT_HASH_ABBREV_ARG,
        "--format=%h %s",
        target_rev,
        "--",
    ]);
    let output = run_cancellable_output(&mut cmd, cancel).ok()??;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!line.is_empty()).then_some(line)
}

#[cfg(test)]
pub fn run_git_scan(request: &GitDiffRequest) -> Result<Vec<GitEntry>, String> {
    let cancel = LfsCancelToken::new();
    run_git_scan_cancellable(request, &cancel).map(|opt| opt.unwrap_or_default())
}

fn run_git_scan_cancellable(
    request: &GitDiffRequest,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<GitEntry>>, String> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    match &request.mode {
        GitDiffMode::Status => run_git_status_cancellable(&request.repo_root, cancel),
        GitDiffMode::Diff {
            work_dir,
            raw_diff_args,
            pathspecs,
            include_untracked,
            no_rename_detection,
        } => {
            let Some(mut entries) = run_git_diff_raw(
                &request.repo_root,
                work_dir,
                Path::new(""),
                raw_diff_args,
                *no_rename_detection,
                cancel,
            )?
            else {
                return Ok(None);
            };
            if *include_untracked
                && request.right.is_worktree()
                && !append_untracked_entries(
                    &request.repo_root,
                    work_dir,
                    Path::new(""),
                    pathspecs,
                    &mut entries,
                    cancel,
                )?
            {
                return Ok(None);
            }
            Ok(Some(entries))
        }
        GitDiffMode::AllSubmodules {
            no_rename_detection,
        } => run_all_submodules_scan(&request.repo_root, *no_rename_detection, cancel),
    }
}

#[cfg(test)]
fn run_git_status(repo_root: &Path) -> Result<Vec<GitEntry>, String> {
    let cancel = LfsCancelToken::new();
    run_git_status_cancellable(repo_root, &cancel).map(|opt| opt.unwrap_or_default())
}

fn run_git_status_cancellable(
    repo_root: &Path,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<GitEntry>>, String> {
    // `--porcelain=v2` includes HEAD/index/stage modes inline so `160000` gitlinks
    // are filtered without spawning follow-up `ls-files` or `ls-tree` processes.
    let mut cmd = git_command(repo_root);
    cmd.args([
        "status",
        "--porcelain=v2",
        "-z",
        "-uall",
        "--ignore-submodules=all",
    ]);
    let Some(output) = run_cancellable_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to invoke git status: {err}"))?
    else {
        return Ok(None);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git status failed: {}", stderr.trim()));
    }
    Ok(Some(parse_porcelain_v2_z(repo_root, &output.stdout)))
}

fn build_git_diff_command(
    work_dir: &Path,
    mode_args: &[&str],
    raw_diff_args: &[OsString],
    no_rename_detection: bool,
) -> Result<Command, String> {
    validate_git_diff_args(raw_diff_args)?;

    // Pin `diff.relative=false` and place `--no-color`, `--no-ext-diff`, and
    // `--no-relative` before user args so bare pathspecs (without `--`) stay valid
    // while `diff.relative` / `diff.external` config is neutralized (`validate_git_diff_args`
    // already rejects `--relative` and `--ext-diff` in `raw_diff_args`).
    let mut cmd = git_command(work_dir);
    cmd.args(["-c", "diff.relative=false", "diff", "-z"]);
    cmd.args(mode_args);
    cmd.args([
        "--no-color",
        "--no-ext-diff",
        "--no-relative",
        "--ignore-submodules",
    ]);

    let has_git_no_renames = raw_diff_args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--no-renames");
    if no_rename_detection && !has_git_no_renames {
        cmd.arg("--no-renames");
    }

    let mut after_double_dash = false;
    for arg in raw_diff_args {
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
            } else if arg == "--no-rename-detection" {
                continue;
            }
        }
        cmd.arg(arg);
    }
    Ok(cmd)
}

fn run_git_diff_raw(
    repo_root: &Path,
    work_dir: &Path,
    tree_prefix: &Path,
    raw_diff_args: &[OsString],
    no_rename_detection: bool,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<GitEntry>>, String> {
    let mut cmd = build_git_diff_command(work_dir, &["--raw"], raw_diff_args, no_rename_detection)?;
    let Some(output) = run_cancellable_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to invoke git diff: {err}"))?
    else {
        return Ok(None);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git diff failed: {}", stderr.trim()));
    }
    parse_diff_raw_z_checked(repo_root, tree_prefix, &output.stdout).map(Some)
}

fn append_untracked_entries(
    repo_root: &Path,
    work_dir: &Path,
    tree_prefix: &Path,
    pathspecs: &[OsString],
    entries: &mut Vec<GitEntry>,
    cancel: &LfsCancelToken,
) -> Result<bool, String> {
    let existing: HashSet<PathBuf> = entries.iter().map(|e| e.rel_path.clone()).collect();
    // Without pathspecs, `git diff` scans the entire repository regardless of cwd,
    // so run `git ls-files` from `repo_root` to avoid missing untracked files outside `work_dir`.
    let ls_dir = if pathspecs.is_empty() {
        repo_root
    } else {
        work_dir
    };
    let Some(untracked) = list_untracked_files(ls_dir, pathspecs, cancel)? else {
        return Ok(false);
    };
    for (rel_path, is_dir_entry) in untracked {
        if is_dir_entry
            || std::fs::symlink_metadata(repo_root.join(&rel_path))
                .is_ok_and(|m| m.file_type().is_dir())
        {
            continue;
        }
        if existing.contains(&rel_path) {
            continue;
        }
        let tree_path = if tree_prefix.as_os_str().is_empty() {
            rel_path.clone()
        } else {
            tree_prefix.join(&rel_path)
        };
        entries.push(GitEntry {
            repo_root: repo_root.to_path_buf(),
            tree_path,
            rel_path,
            orig_path: None,
            status_code: "??".into(),
            similarity: None,
            kind: GitStatusKind::Untracked,
            left_present: false,
            right_present: true,
            right_is_symlink: false,
        });
    }
    Ok(true)
}

fn list_untracked_files(
    work_dir: &Path,
    pathspecs: &[OsString],
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<(PathBuf, bool)>>, String> {
    let mut cmd = git_command(work_dir);
    cmd.args(["ls-files", "-z", "--others", "--exclude-standard", "--full-name"]);
    if !pathspecs.is_empty() {
        cmd.arg("--");
        cmd.args(pathspecs);
    }
    let Some(output) = run_cancellable_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to invoke git ls-files: {err}"))?
    else {
        return Ok(None);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git ls-files failed: {}", stderr.trim()));
    }
    Ok(Some(
        output
            .stdout
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| {
                let is_dir_entry = part.ends_with(b"/");
                let trimmed = part.strip_suffix(b"/").unwrap_or(part);
                (bytes_to_path_buf(trimmed), is_dir_entry)
            })
            .collect(),
    ))
}

fn run_all_submodules_scan(
    toplevel: &Path,
    no_rename_detection: bool,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<GitEntry>>, String> {
    let mut all_entries = Vec::new();
    let mut repos: Vec<PathBuf> = vec![PathBuf::new()];
    repos.extend(get_submodule_paths_with_cancel(toplevel, Some(cancel)));
    if cancel.is_cancelled() {
        return Ok(None);
    }

    for sub in repos {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let sub_abs = if sub.as_os_str().is_empty() {
            toplevel.to_path_buf()
        } else {
            toplevel.join(&sub)
        };
        let has_head = has_head_commit_with_cancel(&sub_abs, Some(cancel));
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let base = if has_head {
            "HEAD"
        } else {
            EMPTY_TREE_SHA
        };
        let diff_args = [OsString::from(base), OsString::from("--")];
        let Some(mut sub_entries) =
            run_git_diff_raw(&sub_abs, &sub_abs, &sub, &diff_args, no_rename_detection, cancel)?
        else {
            return Ok(None);
        };
        if !append_untracked_entries(&sub_abs, &sub_abs, &sub, &[], &mut sub_entries, cancel)? {
            return Ok(None);
        }
        all_entries.extend(sub_entries);
    }
    Ok(Some(all_entries))
}

#[cfg(test)]
pub(crate) fn get_submodule_paths(toplevel: &Path) -> Vec<PathBuf> {
    get_submodule_paths_with_cancel(toplevel, None)
}

pub(crate) fn get_submodule_paths_with_cancel(
    toplevel: &Path,
    cancel: Option<&LfsCancelToken>,
) -> Vec<PathBuf> {
    if cancel.is_some_and(LfsCancelToken::is_cancelled) {
        return Vec::new();
    }
    let gitmodules = toplevel.join(".gitmodules");
    if !gitmodules.exists() {
        return Vec::new();
    }
    // Use `-z` so submodule keys containing whitespace and non-UTF-8 paths parse unambiguously.
    let mut cmd = git_command(toplevel);
    cmd.arg("config")
        .arg("--file")
        .arg(&gitmodules)
        .args(["-z", "--get-regexp", r"^submodule\..*\.path$"]);
    let output = match cancel {
        Some(token) => match run_cancellable_output(&mut cmd, token) {
            Ok(Some(o)) => o,
            Ok(None) | Err(_) => return Vec::new(),
        },
        None => match cmd.stdin(Stdio::null()).output() {
            Ok(o) => o,
            Err(_) => return Vec::new(),
        },
    };
    if !output.status.success() {
        return Vec::new();
    }
    let Ok(canon_toplevel) = std::fs::canonicalize(toplevel) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut subs = Vec::new();
    for record in output.stdout.split(|&b| b == 0) {
        let Some(nl_pos) = record.iter().position(|&b| b == b'\n') else {
            continue;
        };
        let sub_path = bytes_to_path_buf(&record[nl_pos + 1..]);
        let Ok(candidate) = crate::dir_diff::checked_child_path(toplevel, &sub_path) else {
            continue;
        };
        if !candidate.join(".git").exists() {
            continue;
        }
        let Ok(canon_cand) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if !canon_cand.starts_with(&canon_toplevel) || canon_cand == canon_toplevel {
            continue;
        }
        if seen.insert(canon_cand) {
            subs.push(sub_path);
        }
    }
    subs
}

pub(crate) fn has_head_commit(repo_dir: &Path) -> bool {
    has_head_commit_with_cancel(repo_dir, None)
}

pub(crate) fn has_head_commit_with_cancel(
    repo_dir: &Path,
    cancel: Option<&LfsCancelToken>,
) -> bool {
    if cancel.is_some_and(LfsCancelToken::is_cancelled) {
        return false;
    }
    let mut cmd = git_command(repo_dir);
    cmd.args(["rev-parse", "--verify", "--quiet", "HEAD"]);
    match cancel {
        Some(token) => run_cancellable_output(&mut cmd, token)
            .ok()
            .flatten()
            .is_some_and(|o| o.status.success()),
        None => cmd
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success()),
    }
}

const GIT_BLOB_BINARY_PROBE_BYTES: usize = 8 * 1024;

#[cfg(test)]
pub enum GitBlobLoad {
    /// Complete blob bytes (no NUL byte found in the initial 8 KiB probe).
    Bytes(Vec<u8>),
    /// NUL byte detected in the initial 8 KiB probe; `git cat-file` was terminated
    /// early without buffering the rest of a potentially huge binary object.
    Binary,
    /// Path or index stage does not exist in Git.
    Missing,
}

fn blob_too_large_error(max_bytes: usize) -> String {
    crate::text_buf::TextBuffer::too_large_load_outcome(max_bytes)
        .notice
        .unwrap_or_else(|| {
            format!("File exceeds the {max_bytes} byte limit; display and editing disabled.")
        })
}

/// Streams a Git blob via `git cat-file blob`, probing the first 8 KiB for NUL
/// bytes and terminating early on binary blobs or blobs exceeding
/// `MAX_TEXT_LOAD_BYTES` instead of buffering them unboundedly in RAM.
#[cfg(test)]
pub fn read_git_blob_probed(
    repo_root: &Path,
    spec: &OsStr,
    cancel: &LfsCancelToken,
) -> Result<GitBlobLoad, String> {
    read_git_blob_probed_with_limit(
        repo_root,
        spec,
        cancel,
        crate::text_buf::MAX_TEXT_LOAD_BYTES,
    )
}

pub struct GitBlobText {
    pub outcome: crate::text_buf::LoadOutcome,
    pub lfs_pointer: Option<LfsPointer>,
}

pub enum GitBlobTextLoad {
    Text(Box<GitBlobText>),
    Binary,
    Missing,
}

struct ProbedGitBlob {
    child: std::process::Child,
    stdout_pipe: std::process::ChildStdout,
    stderr_collector: Option<lfs::SharedStderr>,
    probe: [u8; GIT_BLOB_BINARY_PROBE_BYTES],
    probe_len: usize,
    hit_eof: bool,
}

enum ProbeOutcome {
    Stream(Box<ProbedGitBlob>),
    Binary,
}

fn spawn_and_probe_git_blob(
    repo_root: &Path,
    spec: &OsStr,
    cancel: &LfsCancelToken,
    max_bytes: usize,
) -> Result<ProbeOutcome, String> {
    if cancel.is_cancelled() {
        return Err("Cancelled reading Git blob.".into());
    }
    let mut cmd = git_command(repo_root);
    cmd.arg("cat-file")
        .arg("blob")
        .arg("--")
        .arg(spec)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_isolated_process_group(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to invoke git cat-file: {err}"))?;
    if !cancel.register_pid(child.id()) {
        cancel.terminate_and_clear(&mut child);
        return Err("Cancelled reading Git blob.".into());
    }
    let Some(mut stdout_pipe) = child.stdout.take() else {
        cancel.terminate_and_clear(&mut child);
        return Err("git cat-file stdout pipe unavailable".to_owned());
    };
    let stderr_collector = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, SUBPROCESS_STDERR_CAP));

    let mut probe = [0u8; GIT_BLOB_BINARY_PROBE_BYTES];
    let probe_cap = GIT_BLOB_BINARY_PROBE_BYTES.min(max_bytes.saturating_add(1));
    let mut probe_len = 0usize;
    let mut hit_eof = false;
    while probe_len < probe_cap {
        match stdout_pipe.read(&mut probe[probe_len..probe_cap]) {
            Ok(0) => {
                hit_eof = true;
                break;
            }
            Ok(n) => {
                probe_len += n;
                if probe[..probe_len].contains(&0) {
                    drop(stdout_pipe);
                    cancel.terminate_and_clear(&mut child);
                    return Ok(ProbeOutcome::Binary);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                drop(stdout_pipe);
                cancel.terminate_and_clear(&mut child);
                if cancel.is_cancelled() {
                    return Err("Cancelled reading Git blob.".into());
                }
                return Err(format!("Failed to read git cat-file output: {err}"));
            }
        }
    }
    if probe_len > max_bytes {
        drop(stdout_pipe);
        cancel.terminate_and_clear(&mut child);
        return Err(blob_too_large_error(max_bytes));
    }
    Ok(ProbeOutcome::Stream(Box::new(ProbedGitBlob {
        child,
        stdout_pipe,
        stderr_collector,
        probe,
        probe_len,
        hit_eof,
    })))
}

fn finish_git_blob_error(
    repo_root: &Path,
    spec: &OsStr,
    stderr_collector: Option<lfs::SharedStderr>,
) -> Option<String> {
    let stderr_bytes = finish_stderr(
        stderr_collector,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let trimmed = stderr.trim();
    if is_missing_git_object(trimmed) || spec_targets_unborn_head(repo_root, spec) {
        None
    } else {
        Some(format!(
            "git cat-file blob {} failed: {trimmed}",
            spec.to_string_lossy()
        ))
    }
}

/// Streams a Git blob directly into a [`crate::text_buf::LoadOutcome`] `Rope`
/// (capped at `MAX_TEXT_LOAD_BYTES`) so large blobs never allocate a second
/// contiguous buffer or trigger lossy-UTF-8 string copies.
pub fn read_git_blob_text_probed(
    repo_root: &Path,
    spec: &OsStr,
    check_lfs_pointer: bool,
    cancel: &LfsCancelToken,
) -> Result<GitBlobTextLoad, String> {
    let max_bytes = crate::text_buf::MAX_TEXT_LOAD_BYTES;
    let mut probed = match spawn_and_probe_git_blob(repo_root, spec, cancel, max_bytes)? {
        ProbeOutcome::Binary => return Ok(GitBlobTextLoad::Binary),
        ProbeOutcome::Stream(s) => s,
    };
    let lfs_pointer = (check_lfs_pointer
        && probed.hit_eof
        && probed.probe_len <= MAX_LFS_POINTER_BYTES)
        .then(|| parse_lfs_pointer(&probed.probe[..probed.probe_len]))
        .flatten();
    let stream_res = crate::text_buf::TextBuffer::load_from_probed_reader(
        &mut probed.probe,
        probed.probe_len,
        probed.hit_eof,
        &mut probed.stdout_pipe,
        true,
        crate::text_buf::DiskStamp::Untracked,
        max_bytes,
    );
    drop(probed.stdout_pipe);
    let outcome = match stream_res {
        Ok(outcome) => outcome,
        Err(err) => {
            cancel.terminate_and_clear(&mut probed.child);
            if cancel.is_cancelled() {
                return Err("Cancelled reading Git blob.".into());
            }
            return Err(format!("Failed to read git cat-file output: {err}"));
        }
    };
    if outcome.read_only && outcome.buffer.rope().len_bytes() == 0 && outcome.notice.is_some() {
        // Oversized blob rejected mid-stream before reaching EOF.
        cancel.terminate_and_clear(&mut probed.child);
        return Err(outcome
            .notice
            .unwrap_or_else(|| blob_too_large_error(max_bytes)));
    }
    let status = match wait_cancellable_child(cancel, &mut probed.child) {
        Ok(Some(status)) => status,
        Ok(None) => return Err("Cancelled reading Git blob.".into()),
        Err(err) => return Err(format!("Failed to wait for git cat-file: {err}")),
    };
    if status.success() {
        return Ok(GitBlobTextLoad::Text(Box::new(GitBlobText {
            outcome,
            lfs_pointer,
        })));
    }
    match finish_git_blob_error(repo_root, spec, probed.stderr_collector) {
        None => Ok(GitBlobTextLoad::Missing),
        Some(err) => Err(err),
    }
}

#[cfg(test)]
fn read_git_blob_probed_with_limit(
    repo_root: &Path,
    spec: &OsStr,
    cancel: &LfsCancelToken,
    max_bytes: usize,
) -> Result<GitBlobLoad, String> {
    let mut probed = match spawn_and_probe_git_blob(repo_root, spec, cancel, max_bytes)? {
        ProbeOutcome::Binary => return Ok(GitBlobLoad::Binary),
        ProbeOutcome::Stream(s) => s,
    };
    let mut bytes = Vec::with_capacity(probed.probe_len);
    bytes.extend_from_slice(&probed.probe[..probed.probe_len]);
    if !probed.hit_eof {
        // Read in fixed chunks and check overflow before extending so reading the
        // 1-byte overflow sentinel never triggers `Vec` doubling past `max_bytes`.
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            match probed.stdout_pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if bytes.len().saturating_add(n) > max_bytes {
                        drop(probed.stdout_pipe);
                        cancel.terminate_and_clear(&mut probed.child);
                        return Err(blob_too_large_error(max_bytes));
                    }
                    let needed = bytes.len() + n;
                    if bytes.capacity() < needed {
                        let target = needed
                            .checked_next_power_of_two()
                            .unwrap_or(max_bytes)
                            .min(max_bytes);
                        bytes.reserve_exact(target - bytes.len());
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    drop(probed.stdout_pipe);
                    cancel.terminate_and_clear(&mut probed.child);
                    if cancel.is_cancelled() {
                        return Err("Cancelled reading Git blob.".into());
                    }
                    return Err(format!("Failed to read git cat-file output: {err}"));
                }
            }
        }
    }
    drop(probed.stdout_pipe);
    let status = match wait_cancellable_child(cancel, &mut probed.child) {
        Ok(Some(status)) => status,
        Ok(None) => return Err("Cancelled reading Git blob.".into()),
        Err(err) => return Err(format!("Failed to wait for git cat-file: {err}")),
    };
    if status.success() {
        return Ok(GitBlobLoad::Bytes(bytes));
    }
    match finish_git_blob_error(repo_root, spec, probed.stderr_collector) {
        None => Ok(GitBlobLoad::Missing),
        Some(err) => Err(err),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitDeltaPoll {
    Pending,
    Completed,
    Disconnected,
}

/// Handle to a background Git line-delta scan. Separate tracked and untracked
/// channels let `LineDeltaBatcher` be reused while keeping duplicate tree paths
/// (such as `D  foo` alongside `?? foo`) tagged distinctly via `is_untracked`.
pub struct GitLineDeltaHandle {
    tracked_rx: Receiver<LineDeltaMsg>,
    untracked_rx: Receiver<LineDeltaMsg>,
    tracked_finished: bool,
    untracked_finished: bool,
    cancel: Arc<LfsCancelToken>,
}

fn drain_delta_channel(
    rx: &Receiver<LineDeltaMsg>,
    finished: &mut bool,
    is_untracked: bool,
    on_item: &mut impl FnMut(PathBuf, bool, FileLineDelta),
) -> bool {
    if *finished {
        return true;
    }
    loop {
        match rx.try_recv() {
            Ok(LineDeltaMsg::Batch(items)) => {
                for (path, delta) in items {
                    on_item(path, is_untracked, delta);
                }
            }
            Ok(LineDeltaMsg::Finished) => {
                *finished = true;
                return true;
            }
            Err(mpsc::TryRecvError::Disconnected) => return false,
            Err(mpsc::TryRecvError::Empty) => return true,
        }
    }
}

impl GitLineDeltaHandle {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn poll(&mut self, mut on_item: impl FnMut(PathBuf, bool, FileLineDelta)) -> GitDeltaPoll {
        let tracked_ok = drain_delta_channel(
            &self.tracked_rx,
            &mut self.tracked_finished,
            false,
            &mut on_item,
        );
        let untracked_ok = drain_delta_channel(
            &self.untracked_rx,
            &mut self.untracked_finished,
            true,
            &mut on_item,
        );
        if !tracked_ok || !untracked_ok {
            GitDeltaPoll::Disconnected
        } else if self.tracked_finished && self.untracked_finished {
            GitDeltaPoll::Completed
        } else {
            GitDeltaPoll::Pending
        }
    }
}

impl Drop for GitLineDeltaHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn run_git_diff_numstat(
    work_dir: &Path,
    raw_diff_args: &[OsString],
    no_rename_detection: bool,
    cancel: &LfsCancelToken,
) -> Option<HashMap<PathBuf, FileLineDelta>> {
    let mut cmd = build_git_diff_command(
        work_dir,
        &["--numstat", "--no-textconv"],
        raw_diff_args,
        no_rename_detection,
    )
    .ok()?;
    let output = run_cancellable_output(&mut cmd, cancel).ok()??;
    if !output.status.success() {
        return None;
    }
    Some(parse_diff_numstat_z(&output.stdout))
}

fn run_status_numstat(
    repo_root: &Path,
    no_rename_detection: bool,
    cancel: &LfsCancelToken,
) -> Option<HashMap<PathBuf, FileLineDelta>> {
    let has_head = has_head_commit_with_cancel(repo_root, Some(cancel));
    if cancel.is_cancelled() {
        return None;
    }
    let base = if has_head {
        "HEAD"
    } else {
        EMPTY_TREE_SHA
    };
    let args = [OsString::from(base), OsString::from("--")];
    run_git_diff_numstat(repo_root, &args, no_rename_detection, cancel)
}

fn partition_tracked_untracked(entries: &[GitEntry]) -> (Vec<&GitEntry>, Vec<&GitEntry>) {
    let mut tracked = Vec::new();
    let mut untracked = Vec::new();
    for entry in entries {
        if entry.kind == GitStatusKind::Untracked {
            untracked.push(entry);
        } else {
            tracked.push(entry);
        }
    }
    (tracked, untracked)
}

fn map_tracked_numstat(
    tracked: &[&GitEntry],
    numstat: &HashMap<PathBuf, FileLineDelta>,
    fill_unchanged_zero: bool,
) -> Vec<(PathBuf, FileLineDelta)> {
    let mut batch = Vec::with_capacity(tracked.len());
    for entry in tracked {
        let matched = numstat.get(&entry.rel_path).copied().or_else(|| {
            // For `RD` (staged rename followed by worktree deletion), `git diff HEAD --numstat`
            // reports deletion under the original `HEAD` path rather than the renamed target.
            if !entry.right_present && entry.kind == GitStatusKind::Renamed {
                entry
                    .orig_path
                    .as_deref()
                    .and_then(|orig| numstat.get(orig).copied())
            } else {
                None
            }
        });
        if let Some(delta) = matched {
            batch.push((entry.tree_path.clone(), delta));
        } else if (fill_unchanged_zero && entry.left_present == entry.right_present)
            || (!entry.left_present && !entry.right_present)
        {
            // Only synthesize `(+0, -0)` when both sides are present or both are absent
            // (e.g. `MM` edits that cancel out, `AD`, `DD`); a missing one-sided path can
            // happen when `git diff` pairs a delete with a separate staged add.
            batch.push((
                entry.tree_path.clone(),
                FileLineDelta::Lines {
                    added: 0,
                    removed: 0,
                },
            ));
        }
    }
    batch
}

fn stream_untracked_line_deltas(
    untracked: &[&GitEntry],
    batcher: &LineDeltaBatcher,
    cancel: &LfsCancelToken,
) {
    if untracked.is_empty() || cancel.is_cancelled() {
        return;
    }
    run_bounded_par_for_each(untracked, "contra-git-delta", |entry| {
        if cancel.is_cancelled() {
            return;
        }
        let path = entry.abs_worktree_path();
        if let Some(delta) = crate::diff_engine::count_single_file_delta(
            &path,
            true,
            false,
            &|| cancel.is_cancelled(),
        ) {
            if !batcher.push(entry.tree_path.clone(), delta) {
                cancel.cancel();
            }
        }
    });
}

fn stream_all_submodules_line_deltas(
    entries: &[GitEntry],
    no_rename_detection: bool,
    tracked_batcher: &LineDeltaBatcher,
    untracked_batcher: &LineDeltaBatcher,
    cancel: &LfsCancelToken,
) {
    let mut groups: Vec<(PathBuf, Vec<&GitEntry>)> = Vec::new();
    let mut group_idx: HashMap<PathBuf, usize> = HashMap::new();
    let mut untracked = Vec::new();
    for entry in entries {
        if entry.kind == GitStatusKind::Untracked {
            untracked.push(entry);
        } else if let Some(&idx) = group_idx.get(&entry.repo_root) {
            groups[idx].1.push(entry);
        } else {
            let idx = groups.len();
            group_idx.insert(entry.repo_root.clone(), idx);
            groups.push((entry.repo_root.clone(), vec![entry]));
        }
    }
    run_bounded_par_for_each(&groups, "contra-git-subdelta", |(sub_root, sub_entries)| {
        if cancel.is_cancelled() {
            return;
        }
        if let Some(numstat) = run_status_numstat(sub_root, no_rename_detection, cancel) {
            let batch = map_tracked_numstat(sub_entries, &numstat, false);
            if !tracked_batcher.push_many(batch) {
                cancel.cancel();
            }
        }
    });
    stream_untracked_line_deltas(&untracked, untracked_batcher, cancel);
}

/// Spawns a cancellable background worker that computes per-file line deltas
/// (`+added, -removed` or `Binary`) for `entries` and streams updates back to
/// `GitVcsTab` asynchronously, keeping tracked and untracked entries separate.
pub fn spawn_git_line_deltas(
    ctx: egui::Context,
    request: GitDiffRequest,
    entries: Vec<GitEntry>,
) -> GitLineDeltaHandle {
    let (tracked_tx, tracked_rx) = mpsc::channel();
    let (untracked_tx, untracked_rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);
    if entries.is_empty() {
        let _ = tracked_tx.send(LineDeltaMsg::Finished);
        let _ = untracked_tx.send(LineDeltaMsg::Finished);
        return GitLineDeltaHandle {
            tracked_rx,
            untracked_rx,
            tracked_finished: false,
            untracked_finished: false,
            cancel,
        };
    }

    let _ = thread::Builder::new()
        .name("contra-git-line-deltas".into())
        .spawn(move || {
            let tracked_batcher = LineDeltaBatcher::new(tracked_tx, ctx.clone());
            let untracked_batcher = LineDeltaBatcher::new(untracked_tx, ctx);
            match &request.mode {
                GitDiffMode::Status => {
                    let (tracked, untracked) = partition_tracked_untracked(&entries);
                    if !tracked.is_empty() && !cancel_worker.is_cancelled() {
                        // Use `--no-renames` for one-sided status entries so an unstaged
                        // deletion + staged addition are never paired into a bogus rename
                        // delta that disagrees with `git status` and `FileDiffTab`.
                        let has_staged_renames = tracked.iter().any(|e| e.orig_path.is_some());
                        if let Some(mut numstat) =
                            run_status_numstat(&request.repo_root, true, &cancel_worker)
                        {
                            if has_staged_renames && !cancel_worker.is_cancelled() {
                                if let Some(renamed_numstat) =
                                    run_status_numstat(&request.repo_root, false, &cancel_worker)
                                {
                                    for entry in tracked.iter().filter(|e| e.orig_path.is_some()) {
                                        if let Some(&delta) = renamed_numstat.get(&entry.rel_path) {
                                            numstat.insert(entry.rel_path.clone(), delta);
                                        }
                                    }
                                }
                            }
                            let batch = map_tracked_numstat(&tracked, &numstat, true);
                            if !tracked_batcher.push_many(batch) {
                                cancel_worker.cancel();
                                return;
                            }
                        }
                    }
                    stream_untracked_line_deltas(&untracked, &untracked_batcher, &cancel_worker);
                }
                GitDiffMode::Diff {
                    work_dir,
                    raw_diff_args,
                    include_untracked,
                    no_rename_detection,
                    ..
                } => {
                    let (tracked, untracked) = partition_tracked_untracked(&entries);
                    if !tracked.is_empty() && !cancel_worker.is_cancelled() {
                        if let Some(numstat) = run_git_diff_numstat(
                            work_dir,
                            raw_diff_args,
                            *no_rename_detection,
                            &cancel_worker,
                        ) {
                            let batch = map_tracked_numstat(&tracked, &numstat, false);
                            if !tracked_batcher.push_many(batch) {
                                cancel_worker.cancel();
                                return;
                            }
                        }
                    }
                    if *include_untracked && request.right.is_worktree() {
                        stream_untracked_line_deltas(
                            &untracked,
                            &untracked_batcher,
                            &cancel_worker,
                        );
                    }
                }
                GitDiffMode::AllSubmodules {
                    no_rename_detection,
                } => {
                    stream_all_submodules_line_deltas(
                        &entries,
                        *no_rename_detection,
                        &tracked_batcher,
                        &untracked_batcher,
                        &cancel_worker,
                    );
                }
            }
            if !cancel_worker.is_cancelled() {
                tracked_batcher.finish();
                untracked_batcher.finish();
            }
        });

    GitLineDeltaHandle {
        tracked_rx,
        untracked_rx,
        tracked_finished: false,
        untracked_finished: false,
        cancel,
    }
}

/// Reads the raw bytes of a Git blob specification (e.g. `HEAD:src/main.rs` or
/// `:2:src/main.rs`), returning `Ok(None)` when Git reports the path or index
/// stage is absent and `Err` for other failures.
#[cfg(test)]
pub fn read_git_blob(repo_root: &Path, spec: &OsStr) -> Result<Option<Vec<u8>>, String> {
    let output = git_command(repo_root)
        .arg("cat-file")
        .arg("blob")
        .arg(spec)
        .output()
        .map_err(|err| format!("Failed to invoke git cat-file: {err}"))?;
    if output.status.success() {
        return Ok(Some(output.stdout));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let trimmed = stderr.trim();
    if is_missing_git_object(trimmed) || spec_targets_unborn_head(repo_root, spec) {
        return Ok(None);
    }
    Err(format!(
        "git cat-file blob {} failed: {trimmed}",
        spec.to_string_lossy()
    ))
}

fn spec_targets_unborn_head(repo_root: &Path, spec: &OsStr) -> bool {
    let starts_with_head = {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            spec.as_bytes().starts_with(b"HEAD:")
        }
        #[cfg(not(unix))]
        {
            spec.to_string_lossy().starts_with("HEAD:")
        }
    };
    starts_with_head && !has_head_commit(repo_root)
}

fn is_missing_git_object(stderr: &str) -> bool {
    stderr.contains("does not exist in")
        || stderr.contains("does not exist (neither on disk nor in the index)")
        || stderr.contains("exists on disk, but not in")
        || stderr.contains("is in the index, but not at stage")
}

