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
    configure_isolated_process_group, finish_stderr, spawn_stderr_collector,
    SUBPROCESS_STDERR_CAP, SUBPROCESS_STDERR_DRAIN_WAIT,
};
use lfs::{trim_trailing_newlines, wait_cancellable_child};
pub use lfs::{
    fetch_local_lfs_object, find_local_lfs_object, format_byte_size, parse_lfs_pointer,
    LfsCancelToken, LfsFetchError, LfsPointer, MAX_LFS_POINTER_BYTES,
};
use parse::{parse_diff_numstat_z, parse_diff_raw_z_checked};
#[cfg(test)]
pub use parse::parse_diff_raw_z;
pub use parse::parse_porcelain_z;
pub use tree::{
    any_matching_dir_entry, build_git_tree, collect_all_git_dir_paths,
    collect_initial_expanded_dirs, collect_matching_dir_entries, flatten_git_tree, FlatGitRow,
    GitEntry, GitStatusKind, GitTreeFilter, GitTreeNode,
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
pub(super) fn chunk_paths_for_argv<'a>(paths: &'a [&'a Path]) -> Vec<&'a [&'a Path]> {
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

const GIT_PATH_OVERRIDE_ENVS: &[&str] = &["GIT_DIR", "GIT_WORK_TREE", "GIT_CEILING_DIRECTORIES"];

fn has_git_path_override_env() -> bool {
    GIT_PATH_OVERRIDE_ENVS
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()))
}

/// Fast pure-Rust repository root lookup that walks ancestors for a `.git`
/// directory or gitfile without spawning a `git` subprocess. Returns `None`
/// when Git path overrides (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_CEILING_DIRECTORIES`)
/// are active, when `path` is inside `.git`, or when no `.git` marker is found.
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
/// otherwise. Avoids spawning `git` outside repositories unless Git path
/// environment overrides (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_CEILING_DIRECTORIES`)
/// are active.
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

fn run_cancellable_output(
    cmd: &mut Command,
    cancel: &LfsCancelToken,
) -> io::Result<Option<std::process::Output>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    configure_isolated_process_group(cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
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
    let mut cmd = git_command(repo_root);
    cmd.args([
        "status",
        "--porcelain=v1",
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
    let mut entries = parse_porcelain_z(repo_root, &output.stdout);
    let gitlinks = collect_gitlink_paths(repo_root, &entries, cancel);
    if cancel.is_cancelled() {
        return Ok(None);
    }
    if !gitlinks.is_empty() {
        entries.retain(|e| {
            !gitlinks.contains(&e.rel_path)
                && e.orig_path
                    .as_ref()
                    .is_none_or(|orig| !gitlinks.contains(orig))
        });
    }
    Ok(Some(entries))
}

/// Identifies `160000` gitlink (submodule) paths among tracked status entries so
/// staged or deleted submodules are omitted consistently with `git diff --raw`.
fn collect_gitlink_paths(
    repo_root: &Path,
    entries: &[GitEntry],
    cancel: &LfsCancelToken,
) -> HashSet<PathBuf> {
    let mut candidates: Vec<&Path> = Vec::new();
    for entry in entries {
        if entry.kind != GitStatusKind::Untracked {
            candidates.push(entry.rel_path.as_path());
            if let Some(orig) = entry.orig_path.as_deref() {
                candidates.push(orig);
            }
        }
    }
    let mut gitlinks = HashSet::new();
    if candidates.is_empty() || cancel.is_cancelled() {
        return gitlinks;
    }

    // Query in bounded literal-pathspec batches so large dirty trees never exceed
    // OS argv limits and glob characters in filenames match only exact paths.
    let batches = chunk_paths_for_argv(&candidates);
    for chunk in &batches {
        if cancel.is_cancelled() {
            return gitlinks;
        }
        let mut ls_files = git_literal_command(repo_root);
        ls_files.args(["ls-files", "-z", "--stage", "--"]);
        for p in *chunk {
            ls_files.arg(p);
        }
        if let Ok(Some(out)) = run_cancellable_output(&mut ls_files, cancel) {
            if out.status.success() {
                collect_mode_160000_records(&out.stdout, &mut gitlinks);
            }
        }
    }

    // Also inspect `HEAD` so a submodule staged for deletion (`D  submod`) whose
    // index entry and working directory are already gone is still detected as `160000`.
    if !cancel.is_cancelled() && has_head_commit(repo_root) {
        for chunk in &batches {
            if cancel.is_cancelled() {
                return gitlinks;
            }
            let mut ls_tree = git_literal_command(repo_root);
            ls_tree.args(["ls-tree", "-z", "HEAD", "--"]);
            for p in *chunk {
                ls_tree.arg(p);
            }
            if let Ok(Some(out)) = run_cancellable_output(&mut ls_tree, cancel) {
                if out.status.success() {
                    collect_mode_160000_records(&out.stdout, &mut gitlinks);
                }
            }
        }
    }
    gitlinks
}

fn collect_mode_160000_records(raw: &[u8], out: &mut HashSet<PathBuf>) {
    for record in raw.split(|&b| b == 0) {
        if record.starts_with(b"160000 ") {
            if let Some(tab_pos) = record.iter().position(|&b| b == b'\t') {
                let path_bytes = &record[tab_pos + 1..];
                if !path_bytes.is_empty() {
                    out.insert(bytes_to_path_buf(path_bytes));
                }
            }
        }
    }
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
    repos.extend(get_submodule_paths(toplevel));

    let head_args = [OsString::from("HEAD")];
    for sub in repos {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let sub_abs = if sub.as_os_str().is_empty() {
            toplevel.to_path_buf()
        } else {
            toplevel.join(&sub)
        };
        let mut sub_entries = if has_head_commit(&sub_abs) {
            let Some(entries) =
                run_git_diff_raw(&sub_abs, &sub_abs, &sub, &head_args, no_rename_detection, cancel)?
            else {
                return Ok(None);
            };
            entries
        } else {
            Vec::new()
        };
        if !append_untracked_entries(&sub_abs, &sub_abs, &sub, &[], &mut sub_entries, cancel)? {
            return Ok(None);
        }
        all_entries.extend(sub_entries);
    }
    Ok(Some(all_entries))
}

pub(crate) fn get_submodule_paths(toplevel: &Path) -> Vec<PathBuf> {
    let gitmodules = toplevel.join(".gitmodules");
    if !gitmodules.exists() {
        return Vec::new();
    }
    // Use `-z` so submodule keys containing whitespace and non-UTF-8 paths parse unambiguously.
    let Ok(output) = git_command(toplevel)
        .arg("config")
        .arg("--file")
        .arg(&gitmodules)
        .args(["-z", "--get-regexp", r"^submodule\..*\.path$"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let mut subs = Vec::new();
    for record in output.stdout.split(|&b| b == 0) {
        if let Some(nl_pos) = record.iter().position(|&b| b == b'\n') {
            let value = &record[nl_pos + 1..];
            if value.is_empty() {
                continue;
            }
            let sub_path = bytes_to_path_buf(value);
            if toplevel.join(&sub_path).join(".git").exists() {
                subs.push(sub_path);
            }
        }
    }
    subs
}

pub(crate) fn has_head_commit(repo_dir: &Path) -> bool {
    git_command(repo_dir)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .is_ok_and(|o| o.status.success())
}

const GIT_BLOB_BINARY_PROBE_BYTES: usize = 8 * 1024;

pub enum GitBlobLoad {
    /// Complete blob bytes (no NUL byte found in the initial 8 KiB probe).
    Bytes(Vec<u8>),
    /// NUL byte detected in the initial 8 KiB probe; `git cat-file` was terminated
    /// early without buffering the rest of a potentially huge binary object.
    Binary,
    /// Path or index stage does not exist in Git.
    Missing,
}

/// Streams a Git blob via `git cat-file blob`, probing the first 8 KiB for NUL
/// bytes and terminating early on binary blobs instead of buffering them in RAM.
pub fn read_git_blob_probed(
    repo_root: &Path,
    spec: &OsStr,
    cancel: &LfsCancelToken,
) -> Result<GitBlobLoad, String> {
    if cancel.is_cancelled() {
        return Err("Cancelled reading Git blob.".into());
    }
    let mut cmd = git_command(repo_root);
    cmd.arg("cat-file")
        .arg("blob")
        .arg(spec)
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
    let mut probe_len = 0usize;
    let mut hit_eof = false;
    while probe_len < probe.len() {
        match stdout_pipe.read(&mut probe[probe_len..]) {
            Ok(0) => {
                hit_eof = true;
                break;
            }
            Ok(n) => {
                probe_len += n;
                if probe[..probe_len].contains(&0) {
                    drop(stdout_pipe);
                    cancel.terminate_and_clear(&mut child);
                    return Ok(GitBlobLoad::Binary);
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

    let mut bytes = Vec::with_capacity(probe_len);
    bytes.extend_from_slice(&probe[..probe_len]);
    if !hit_eof {
        if let Err(err) = stdout_pipe.read_to_end(&mut bytes) {
            drop(stdout_pipe);
            cancel.terminate_and_clear(&mut child);
            if cancel.is_cancelled() {
                return Err("Cancelled reading Git blob.".into());
            }
            return Err(format!("Failed to read git cat-file output: {err}"));
        }
    }
    drop(stdout_pipe);
    let status = match wait_cancellable_child(cancel, &mut child) {
        Ok(Some(status)) => status,
        Ok(None) => return Err("Cancelled reading Git blob.".into()),
        Err(err) => return Err(format!("Failed to wait for git cat-file: {err}")),
    };
    if status.success() {
        return Ok(GitBlobLoad::Bytes(bytes));
    }
    let stderr_bytes = finish_stderr(
        stderr_collector,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let trimmed = stderr.trim();
    if is_missing_git_object(trimmed) || spec_targets_unborn_head(repo_root, spec) {
        return Ok(GitBlobLoad::Missing);
    }
    Err(format!(
        "git cat-file blob {} failed: {trimmed}",
        spec.to_string_lossy()
    ))
}

pub struct GitLineDeltaHandle {
    pub rx: Receiver<LineDeltaMsg>,
    cancel: Arc<LfsCancelToken>,
}

impl GitLineDeltaHandle {
    pub fn cancel(&self) {
        self.cancel.cancel();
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
    let base = if has_head_commit(repo_root) {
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
    batcher: &LineDeltaBatcher,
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
            if !batcher.push_many(batch) {
                cancel.cancel();
            }
        }
    });
    stream_untracked_line_deltas(&untracked, batcher, cancel);
}

/// Spawns a cancellable background worker that computes per-file line deltas
/// (`+added, -removed` or `Binary`) for `entries` and streams updates back to
/// `GitVcsTab` asynchronously via `LineDeltaMsg`.
pub fn spawn_git_line_deltas(
    ctx: egui::Context,
    request: GitDiffRequest,
    entries: Vec<GitEntry>,
) -> GitLineDeltaHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);
    if entries.is_empty() {
        let _ = tx.send(LineDeltaMsg::Finished);
        return GitLineDeltaHandle { rx, cancel };
    }

    let _ = thread::Builder::new()
        .name("contra-git-line-deltas".into())
        .spawn(move || {
            let batcher = LineDeltaBatcher::new(tx, ctx);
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
                            if !batcher.push_many(batch) {
                                cancel_worker.cancel();
                                return;
                            }
                        }
                    }
                    stream_untracked_line_deltas(&untracked, &batcher, &cancel_worker);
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
                            if !batcher.push_many(batch) {
                                cancel_worker.cancel();
                                return;
                            }
                        }
                    }
                    if *include_untracked && request.right.is_worktree() {
                        stream_untracked_line_deltas(&untracked, &batcher, &cancel_worker);
                    }
                }
                GitDiffMode::AllSubmodules {
                    no_rename_detection,
                } => {
                    stream_all_submodules_line_deltas(
                        &entries,
                        *no_rename_detection,
                        &batcher,
                        &cancel_worker,
                    );
                }
            }
            if !cancel_worker.is_cancelled() {
                batcher.finish();
            }
        });

    GitLineDeltaHandle { rx, cancel }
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

