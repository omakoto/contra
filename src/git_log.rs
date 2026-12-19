use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::git_vcs::{
    get_submodule_paths, git_command, git_literal_command, has_head_commit, GitDiffMode,
    GitDiffRequest, GitSide, EMPTY_TREE_SHA,
};

pub const DEFAULT_MAX_COMMITS: usize = 5000;
const FIRST_STREAM_BATCH: usize = 64;
const STREAM_BATCH_SIZE: usize = 128;
const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLogCommit {
    pub full_hash: String,
    pub short_hash: String,
    pub date: String,
    pub author_email: String,
    pub branches: Vec<String>,
    pub is_upstream_base: bool,
    pub subject: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmoduleInfo {
    pub rel_path: PathBuf,
    pub abs_path: PathBuf,
    pub dirty: bool,
    pub last_commit_time: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitLogRow {
    AllSubmodules,
    LocalChanges,
    ParentRepo(PathBuf),
    DirtySubmodule(SubmoduleInfo),
    SubmodulesMenu,
    Commit(GitLogCommit),
}

/// Identifies a row that can participate in single- or two-item diff selection
/// (commits and `[Local changes]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffTarget {
    LocalChanges,
    Commit {
        full_hash: String,
        short_hash: String,
    },
}

impl DiffTarget {
    pub fn short_label(&self) -> &str {
        match self {
            Self::LocalChanges => "[Local changes]",
            Self::Commit { short_hash, .. } => short_hash,
        }
    }
}

impl GitLogRow {
    pub fn diff_target(&self) -> Option<DiffTarget> {
        match self {
            Self::LocalChanges => Some(DiffTarget::LocalChanges),
            Self::Commit(c) => Some(DiffTarget::Commit {
                full_hash: c.full_hash.clone(),
                short_hash: c.short_hash.clone(),
            }),
            _ => None,
        }
    }

    /// Stable key used to preserve selection across log refreshes.
    pub fn stable_key(&self) -> String {
        match self {
            Self::AllSubmodules => "all_submodules".into(),
            Self::LocalChanges => "local_changes".into(),
            Self::ParentRepo(p) => format!("parent:{}", p.display()),
            Self::DirtySubmodule(s) => format!("dirty_sub:{}", s.rel_path.display()),
            Self::SubmodulesMenu => "submodules_menu".into(),
            Self::Commit(c) => format!("commit:{}", c.full_hash),
        }
    }
}

#[cfg(test)]
#[derive(Debug)]
pub struct GitLogData {
    pub rows: Vec<GitLogRow>,
    pub commit_count: usize,
}

#[derive(Debug)]
pub enum GitLogEvent {
    UpstreamBases(HashSet<String>),
    Meta {
        main_dirty: bool,
        parent_repo: Option<PathBuf>,
        submodules: Vec<SubmoduleInfo>,
    },
    CommitsBatch(Vec<GitLogCommit>),
    Error(String),
    Done {
        elapsed_ms: f32,
    },
}

/// Handle to a background streaming `git log` load. Dropping or calling `cancel()`
/// stops the worker and kills any running `git log` child process.
pub struct GitLogStreamHandle {
    pub rx: Receiver<GitLogEvent>,
    cancel: Arc<AtomicBool>,
}

impl GitLogStreamHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn from_receiver(rx: Receiver<GitLogEvent>) -> Self {
        Self {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Drop for GitLogStreamHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct GitLogPreviewResult {
    pub generation: u64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyFileItem {
    pub status_xy: String,
    pub path: PathBuf,
    pub orig_path: Option<PathBuf>,
    pub is_untracked: bool,
}

#[derive(Debug)]
pub enum GitLogMutationEvent {
    Output(String),
    Finished(Result<String, String>),
}

pub fn build_header_rows(
    main_dirty: bool,
    parent_repo: Option<PathBuf>,
    submodules: &[SubmoduleInfo],
) -> Vec<GitLogRow> {
    let dirty_submodules: Vec<SubmoduleInfo> =
        submodules.iter().filter(|s| s.dirty).cloned().collect();
    let mut rows = Vec::with_capacity(dirty_submodules.len() + 4);
    if !submodules.is_empty() && (!dirty_submodules.is_empty() || main_dirty) {
        rows.push(GitLogRow::AllSubmodules);
    }
    if main_dirty {
        rows.push(GitLogRow::LocalChanges);
    }
    if let Some(parent) = parent_repo {
        rows.push(GitLogRow::ParentRepo(parent));
    }
    for sub in dirty_submodules {
        rows.push(GitLogRow::DirtySubmodule(sub));
    }
    if !submodules.is_empty() {
        rows.push(GitLogRow::SubmodulesMenu);
    }
    rows
}

/// Spawns a cancellable streaming loader that immediately streams `git log`
/// commits in batches while resolving upstream merge-bases, dirty status, and
/// submodules in parallel so the UI renders the first commits without waiting
/// for all 5,000 commits or untracked-file scans to finish.
pub fn spawn_git_log_stream(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    subdir: Option<PathBuf>,
) -> GitLogStreamHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);

    thread::spawn(move || {
        let start = Instant::now();
        let has_head = has_head_commit(&repo_root);
        if cancel_worker.load(Ordering::Relaxed) {
            return;
        }

        // Run metadata checks (upstream merge-base, parent repo, submodules, dirty check)
        // in parallel with streaming `git log` so neither blocks the other.
        let meta_tx = tx.clone();
        let meta_notifier = notifier.clone();
        let meta_root = repo_root.clone();
        let meta_cancel = Arc::clone(&cancel_worker);
        let meta_handle = thread::spawn(move || {
            if has_head && !meta_cancel.load(Ordering::Relaxed) {
                let bases = get_upstream_merge_bases(&meta_root);
                if !bases.is_empty() && !meta_cancel.load(Ordering::Relaxed) {
                    let _ = meta_tx.send(GitLogEvent::UpstreamBases(bases));
                    meta_notifier.request_repaint();
                }
            }
            if meta_cancel.load(Ordering::Relaxed) {
                return;
            }
            let parent_repo = get_parent_repo(&meta_root);
            let submodules = load_submodules(&meta_root);
            if meta_cancel.load(Ordering::Relaxed) {
                return;
            }
            let main_dirty = is_repo_dirty(&meta_root, has_head);
            if !meta_cancel.load(Ordering::Relaxed) {
                let _ = meta_tx.send(GitLogEvent::Meta {
                    main_dirty,
                    parent_repo,
                    submodules,
                });
                meta_notifier.request_repaint();
            }
        });

        if has_head {
            if let Err(err) = stream_commits(
                &repo_root,
                subdir.as_deref(),
                DEFAULT_MAX_COMMITS,
                &cancel_worker,
                &tx,
                &notifier,
            ) {
                if !cancel_worker.load(Ordering::Relaxed) {
                    let _ = tx.send(GitLogEvent::Error(err));
                    notifier.request_repaint();
                }
            }
        }

        let _ = meta_handle.join();
        if !cancel_worker.load(Ordering::Relaxed) {
            let _ = tx.send(GitLogEvent::Done {
                elapsed_ms: start.elapsed().as_secs_f32() * 1000.0,
            });
            notifier.request_repaint();
        }
    });

    GitLogStreamHandle { rx, cancel }
}

fn stream_commits(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    cancel: &AtomicBool,
    tx: &mpsc::Sender<GitLogEvent>,
    notifier: &crate::RepaintNotifier,
) -> Result<(), String> {
    let mut cmd = git_command(repo_root);
    cmd.args([
        "log",
        "-z",
        "-n",
        &max_commits.to_string(),
        "--date=format:%Y-%m-%d %H:%M:%S",
        "--format=%H%x1f%h%x1f%ad%x1f%aE%x1f%D%x1f%s",
    ]);
    if let Some(sub) = subdir {
        if !sub.as_os_str().is_empty() && sub != Path::new(".") {
            cmd.arg("--").arg(sub);
        }
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to invoke git log: {err}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture git log stdout.".to_owned())?;
    let stderr = child.stderr.take();
    // Drain stderr concurrently so git log can never block on a full OS stderr pipe
    // while we are streaming stdout.
    let stderr_handle = thread::spawn(move || {
        const MAX_STDERR_BYTES: usize = 64 * 1024;
        let mut collected = Vec::new();
        if let Some(mut se) = stderr {
            let mut chunk = [0u8; 4096];
            loop {
                match se.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let remaining = MAX_STDERR_BYTES.saturating_sub(collected.len());
                        if remaining > 0 {
                            collected.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
        String::from_utf8_lossy(&collected).into_owned()
    });

    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut buf = Vec::with_capacity(512);
    let mut batch = Vec::with_capacity(STREAM_BATCH_SIZE);
    let mut sent_first_batch = false;
    let mut last_flush = Instant::now();
    let empty_bases = HashSet::new();

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stderr_handle.join();
            return Ok(());
        }
        buf.clear();
        let n = match reader.read_until(0, &mut buf) {
            Ok(n) => n,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stderr_handle.join();
                return Err(format!("Failed reading git log output: {err}"));
            }
        };
        if n == 0 {
            break;
        }
        if buf.last() == Some(&0) {
            buf.pop();
        }
        if let Some(commit) = parse_git_log_record(&buf, &empty_bases) {
            batch.push(commit);
            let target_batch = if sent_first_batch {
                STREAM_BATCH_SIZE
            } else {
                FIRST_STREAM_BATCH
            };
            if batch.len() >= target_batch || last_flush.elapsed() >= STREAM_FLUSH_INTERVAL {
                let to_send = std::mem::replace(&mut batch, Vec::with_capacity(STREAM_BATCH_SIZE));
                if tx.send(GitLogEvent::CommitsBatch(to_send)).is_err() {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stderr_handle.join();
                    return Ok(());
                }
                sent_first_batch = true;
                last_flush = Instant::now();
                notifier.request_repaint();
            }
        }
    }

    if !batch.is_empty() && !cancel.load(Ordering::Relaxed) {
        let _ = tx.send(GitLogEvent::CommitsBatch(batch));
        notifier.request_repaint();
    }

    let status = child
        .wait()
        .map_err(|err| format!("Failed waiting for git log: {err}"))?;
    let err_text = stderr_handle.join().unwrap_or_default();
    if !status.success() && !cancel.load(Ordering::Relaxed) {
        return Err(format!("git log failed: {}", err_text.trim()));
    }
    Ok(())
}

pub fn spawn_git_log_preview(
    notifier: crate::RepaintNotifier,
    generation: u64,
    repo_root: PathBuf,
    row: GitLogRow,
    submodules: Vec<SubmoduleInfo>,
) -> Receiver<GitLogPreviewResult> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let text = load_row_preview(&repo_root, &row, &submodules);
        let _ = tx.send(GitLogPreviewResult { generation, text });
        notifier.request_repaint();
    });
    rx
}

#[cfg(test)]
pub fn load_git_log(repo_root: &Path, subdir: Option<&Path>) -> Result<GitLogData, String> {
    let has_head = has_head_commit(repo_root);

    let main_dirty = is_repo_dirty(repo_root, has_head);
    let parent_repo = get_parent_repo(repo_root);
    let submodules = load_submodules(repo_root);
    let merge_bases = if has_head {
        get_upstream_merge_bases(repo_root)
    } else {
        HashSet::new()
    };
    let commits = if has_head {
        load_commits(repo_root, subdir, &merge_bases, DEFAULT_MAX_COMMITS)?
    } else {
        Vec::new()
    };

    let mut rows = build_header_rows(main_dirty, parent_repo, &submodules);
    let commit_count = commits.len();
    for commit in commits {
        rows.push(GitLogRow::Commit(commit));
    }

    Ok(GitLogData { rows, commit_count })
}

fn is_repo_dirty(repo_root: &Path, has_head: bool) -> bool {
    if !has_head {
        return git_command(repo_root)
            .args(["status", "--porcelain", "--ignore-submodules"])
            .output()
            .is_ok_and(|o| o.status.success() && !o.stdout.is_empty());
    }
    // Use `git diff` (with `--no-ext-diff --no-textconv`) so files with stale index
    // stat metadata are content-checked instead of producing false-positive dirty results.
    if git_command(repo_root)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--quiet",
            "--ignore-submodules",
        ])
        .status()
        .is_ok_and(|s| !s.success())
    {
        return true;
    }
    if git_command(repo_root)
        .args(["diff-index", "--cached", "--quiet", "--ignore-submodules", "HEAD"])
        .status()
        .is_ok_and(|s| !s.success())
    {
        return true;
    }
    // Short-circuit untracked check on the first output byte and kill the child
    // so repos with many untracked files don't enumerate all of them.
    let Ok(mut child) = git_command(repo_root)
        .args(["ls-files", "--others", "--exclude-standard"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let mut has_untracked = false;
    if let Some(mut stdout) = child.stdout.take() {
        let mut byte = [0u8; 1];
        loop {
            match stdout.read(&mut byte) {
                Ok(1) => {
                    has_untracked = true;
                    let _ = child.kill();
                    break;
                }
                Ok(_) => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
    let _ = child.wait();
    has_untracked
}

fn get_parent_repo(repo_root: &Path) -> Option<PathBuf> {
    let output = git_command(repo_root)
        .args(["rev-parse", "--show-superproject-working-tree"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn load_submodules(repo_root: &Path) -> Vec<SubmoduleInfo> {
    let rel_paths = get_submodule_paths(repo_root);
    if rel_paths.is_empty() {
        return Vec::new();
    }
    let mut infos: Vec<SubmoduleInfo> = rel_paths
        .into_par_iter()
        .map(|rel_path| {
            let abs_path = repo_root.join(&rel_path);
            let dirty = is_submodule_dirty(&abs_path);
            let last_commit_time = get_submodule_commit_time(&abs_path);
            SubmoduleInfo {
                rel_path,
                abs_path,
                dirty,
                last_commit_time,
            }
        })
        .collect();
    infos.sort_by(|a, b| {
        b.last_commit_time
            .cmp(&a.last_commit_time)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    infos
}

fn is_submodule_dirty(sub_abs: &Path) -> bool {
    git_command(sub_abs)
        .args(["status", "--porcelain"])
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
}

fn get_submodule_commit_time(sub_abs: &Path) -> i64 {
    git_command(sub_abs)
        .args(["log", "-1", "--format=%ct"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<i64>().ok())
        .unwrap_or(0)
}

fn get_upstream_merge_bases(repo_root: &Path) -> HashSet<String> {
    let Ok(output) = git_command(repo_root)
        .args(["merge-base", "HEAD", "@{u}"])
        .output()
    else {
        return HashSet::new();
    };
    if !output.status.success() {
        return HashSet::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
fn load_commits(
    repo_root: &Path,
    subdir: Option<&Path>,
    merge_bases: &HashSet<String>,
    max_commits: usize,
) -> Result<Vec<GitLogCommit>, String> {
    let mut cmd = git_command(repo_root);
    cmd.args([
        "log",
        "-z",
        "-n",
        &max_commits.to_string(),
        "--date=format:%Y-%m-%d %H:%M:%S",
        "--format=%H%x1f%h%x1f%ad%x1f%aE%x1f%D%x1f%s",
    ]);
    if let Some(sub) = subdir {
        if !sub.as_os_str().is_empty() && sub != Path::new(".") {
            cmd.arg("--").arg(sub);
        }
    }
    let output = cmd
        .output()
        .map_err(|err| format!("Failed to invoke git log: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git log failed: {}", stderr.trim()));
    }
    Ok(parse_git_log_output(&output.stdout, merge_bases))
}

fn parse_git_log_record(record: &[u8], merge_bases: &HashSet<String>) -> Option<GitLogCommit> {
    if record.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(record);
    let mut fields = text.splitn(6, '\x1f');
    let full_hash = fields.next()?.trim().to_owned();
    if full_hash.is_empty() {
        return None;
    }
    let short_hash = fields.next()?.trim().to_owned();
    let date = fields.next()?.trim().to_owned();
    let author_email = fields.next()?.trim().to_owned();
    let decorations = fields.next()?;
    let subject = fields
        .next()
        .unwrap_or("")
        .trim_end_matches(&['\r', '\n'][..])
        .to_owned();
    let is_upstream_base = merge_bases.contains(&full_hash);
    let branches = parse_decorations(decorations);
    Some(GitLogCommit {
        full_hash,
        short_hash,
        date,
        author_email,
        branches,
        is_upstream_base,
        subject,
    })
}

/// Parses NUL-delimited `git log` records formatted with `%x1f` field separators.
#[cfg(test)]
pub fn parse_git_log_output(stdout: &[u8], merge_bases: &HashSet<String>) -> Vec<GitLogCommit> {
    stdout
        .split(|&b| b == 0)
        .filter_map(|record| parse_git_log_record(record, merge_bases))
        .collect()
}

/// Parses `%D` ref decorations the same way as `git-history-fzf`: skips tags,
/// splits `HEAD -> branch` into `branch` (keeping non-HEAD left sides if any),
/// and deduplicates while preserving order.
pub fn parse_decorations(deco: &str) -> Vec<String> {
    let mut branches = Vec::new();
    let mut push_unique = |name: &str| {
        if !name.is_empty() && !branches.iter().any(|b: &String| b == name) {
            branches.push(name.to_owned());
        }
    };
    for raw_item in deco.split(',') {
        let item = raw_item.trim();
        if item.is_empty() || item.starts_with("tag:") {
            continue;
        }
        if let Some((left, right)) = item.split_once("->") {
            let left = left.trim();
            let right = right.trim();
            if left != "HEAD" {
                push_unique(left);
            }
            push_unique(right);
        } else {
            push_unique(item);
        }
    }
    branches
}

fn commit_has_parent(repo_root: &Path, commit_hash: &str) -> bool {
    git_command(repo_root)
        .args(["rev-parse", "--verify", "--quiet", &format!("{commit_hash}^")])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn is_ancestor(repo_root: &Path, ancestor: &str, descendant: &str) -> bool {
    git_command(repo_root)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()
        .is_ok_and(|s| s.success())
}

fn order_commits_chronologically(
    repo_root: &Path,
    a: &str,
    b: &str,
) -> Result<(String, String), String> {
    // Prefer ancestry checks so commits with identical timestamps (e.g. after rebase)
    // always order oldest..newest regardless of which commit was marked as base.
    if is_ancestor(repo_root, a, b) {
        return Ok((a.to_owned(), b.to_owned()));
    }
    if is_ancestor(repo_root, b, a) {
        return Ok((b.to_owned(), a.to_owned()));
    }
    let output = git_command(repo_root)
        .args([
            "log",
            "--no-walk",
            "--date-order",
            "--reverse",
            "--format=%H",
            a,
            b,
        ])
        .output()
        .map_err(|err| format!("Failed to order commits: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed to order commits: {}", stderr.trim()));
    }
    let ordered: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    match ordered.as_slice() {
        [oldest, newest, ..] => Ok((oldest.clone(), newest.clone())),
        [single] => Ok((single.clone(), single.clone())),
        [] => Err("Could not resolve selected commits.".into()),
    }
}

/// Builds a `GitDiffRequest` for `[All submodules]`.
pub fn build_all_submodules_diff_request(repo_root: &Path) -> GitDiffRequest {
    GitDiffRequest {
        repo_root: repo_root.to_path_buf(),
        left: GitSide::Tree {
            rev: "HEAD".into(),
            label: "HEAD".into(),
        },
        right: GitSide::Worktree,
        mode: GitDiffMode::AllSubmodules {
            no_rename_detection: false,
        },
    }
}

/// Builds a `GitDiffRequest` for either a single target or an inclusive two-target
/// range (matching `git-meld-history`).
pub fn build_diff_request_for_targets(
    repo_root: &Path,
    base: Option<&DiffTarget>,
    current: &DiffTarget,
) -> Result<GitDiffRequest, String> {
    let effective_base = base.filter(|b| *b != current);
    match (effective_base, current) {
        (None, DiffTarget::LocalChanges) => Ok(GitDiffRequest::status(repo_root.to_path_buf())),
        (None, DiffTarget::Commit { full_hash, .. }) => {
            let range = if commit_has_parent(repo_root, full_hash) {
                format!("{full_hash}^..{full_hash}")
            } else {
                format!("{EMPTY_TREE_SHA}..{full_hash}")
            };
            GitDiffRequest::from_diff_cli(
                repo_root.to_path_buf(),
                vec![OsString::from(range)],
                false,
                false,
                false,
            )
        }
        (Some(DiffTarget::LocalChanges), DiffTarget::Commit { full_hash, .. })
        | (Some(DiffTarget::Commit { full_hash, .. }), DiffTarget::LocalChanges) => {
            let left_rev = if commit_has_parent(repo_root, full_hash) {
                format!("{full_hash}^")
            } else {
                EMPTY_TREE_SHA.to_owned()
            };
            GitDiffRequest::from_diff_cli(
                repo_root.to_path_buf(),
                vec![OsString::from(left_rev)],
                true,
                false,
                false,
            )
        }
        (
            Some(DiffTarget::Commit { full_hash: a, .. }),
            DiffTarget::Commit { full_hash: b, .. },
        ) => {
            let (oldest, newest) = order_commits_chronologically(repo_root, a, b)?;
            let range = if commit_has_parent(repo_root, &oldest) {
                format!("{oldest}^..{newest}")
            } else {
                format!("{EMPTY_TREE_SHA}..{newest}")
            };
            GitDiffRequest::from_diff_cli(
                repo_root.to_path_buf(),
                vec![OsString::from(range)],
                false,
                false,
                false,
            )
        }
        (Some(DiffTarget::LocalChanges), DiffTarget::LocalChanges) => {
            Ok(GitDiffRequest::status(repo_root.to_path_buf()))
        }
    }
}

fn run_git_text(dir: &Path, args: &[&str]) -> Option<String> {
    let output = git_command(dir).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Returns `true` when `commit_hash` is already reachable from the upstream
/// tracking branch (`@{u}`), matching `git-meld-history`'s remote safety check.
pub fn is_commit_on_remote(repo_root: &Path, commit_hash: &str) -> bool {
    let has_upstream = git_command(repo_root)
        .args(["rev-parse", "--verify", "--quiet", "@{u}"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_upstream {
        return false;
    }
    git_command(repo_root)
        .args(["merge-base", "--is-ancestor", commit_hash, "@{u}"])
        .status()
        .is_ok_and(|s| s.success())
}

/// Lists uncommitted (staged, unstaged, and untracked) files in `repo_root`,
/// ignoring submodules, for the Inject file picker.
pub fn list_dirty_files(repo_root: &Path) -> Result<Vec<DirtyFileItem>, String> {
    let output = git_command(repo_root)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--ignore-submodules",
        ])
        .output()
        .map_err(|err| format!("Failed to invoke git status: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git status failed: {}", stderr.trim()));
    }
    Ok(parse_porcelain_dirty_files(&output.stdout))
}

fn parse_porcelain_dirty_files(stdout: &[u8]) -> Vec<DirtyFileItem> {
    let mut items = Vec::new();
    let records: Vec<&[u8]> = stdout.split(|&b| b == 0).collect();
    let mut i = 0;
    while i < records.len() {
        let rec = records[i];
        i += 1;
        if rec.len() < 4 || rec[2] != b' ' {
            continue;
        }
        let x = rec[0] as char;
        let y = rec[1] as char;
        let status_xy = format!("{x}{y}");
        let is_untracked = x == '?' && y == '?';
        let path = bytes_to_path(&rec[3..]);
        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            let orig = records
                .get(i)
                .filter(|r| !r.is_empty())
                .map(|r| bytes_to_path(r));
            if orig.is_some() {
                i += 1;
            }
            orig
        } else {
            None
        };
        items.push(DirtyFileItem {
            status_xy,
            path,
            orig_path,
            is_untracked,
        });
    }
    items
}

fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

pub fn load_dirty_file_diff_preview(repo_root: &Path, item: &DirtyFileItem) -> String {
    if item.is_untracked {
        let output = git_literal_command(repo_root)
            .args(["diff", "--color=always", "--no-index", "/dev/null"])
            .arg(&item.path)
            .output();
        if let Ok(out) = output {
            // `git diff --no-index` exits 1 when differences exist (normal for untracked files).
            if !out.stdout.is_empty() {
                return String::from_utf8_lossy(&out.stdout).into_owned();
            }
        }
        return std::fs::read_to_string(repo_root.join(&item.path))
            .unwrap_or_else(|_| format!("Untracked file: {}", item.path.display()));
    }
    let mut cmd = git_literal_command(repo_root);
    cmd.args(["diff", "--color=always"]);
    if has_head_commit(repo_root) {
        cmd.arg("HEAD");
    }
    cmd.arg("--").arg(&item.path);
    match cmd.output() {
        Ok(out) if out.status.success() && !out.stdout.is_empty() => {
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
        _ => format!("No textual diff preview for {}.", item.path.display()),
    }
}

pub fn spawn_dirty_file_preview(
    notifier: crate::RepaintNotifier,
    generation: u64,
    repo_root: PathBuf,
    item: DirtyFileItem,
) -> Receiver<GitLogPreviewResult> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let text = load_dirty_file_diff_preview(&repo_root, &item);
        let _ = tx.send(GitLogPreviewResult { generation, text });
        notifier.request_repaint();
    });
    rx
}

pub fn get_commit_message(repo_root: &Path, commit_hash: &str) -> Result<String, String> {
    let output = git_command(repo_root)
        .args(["log", "-1", "--format=%B", commit_hash])
        .output()
        .map_err(|err| format!("Failed to read commit message: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed to read commit message: {}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Strips `#` comment lines and surrounding blank lines (matching Git's default
/// commit message cleanup).
pub fn strip_commit_message_comments(raw: &str) -> String {
    let kept: Vec<&str> = raw
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect();
    let start = kept.iter().position(|l| !l.trim().is_empty());
    let Some(start) = start else {
        return String::new();
    };
    let end = kept
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .unwrap_or(start);
    let mut out = kept[start..=end].join("\n");
    out.push('\n');
    out
}

/// Serializes streamed command output and tracks whether a trailing newline is
/// needed before emitting synthetic headers or status lines.
struct MutationLogSink<'a> {
    needs_newline: Mutex<bool>,
    emit: &'a (dyn Fn(String) + Sync),
}

impl<'a> MutationLogSink<'a> {
    fn new(emit: &'a (dyn Fn(String) + Sync)) -> Self {
        Self {
            needs_newline: Mutex::new(false),
            emit,
        }
    }

    fn emit_raw(&self, text: String) {
        if text.is_empty() {
            return;
        }
        let mut needs_nl = self.needs_newline.lock().unwrap_or_else(|e| e.into_inner());
        *needs_nl = !text.ends_with('\n');
        (self.emit)(text);
    }

    fn emit_line(&self, line: &str) {
        let mut needs_nl = self.needs_newline.lock().unwrap_or_else(|e| e.into_inner());
        let formatted = if *needs_nl {
            format!("\n{line}\n")
        } else {
            format!("{line}\n")
        };
        *needs_nl = false;
        (self.emit)(formatted);
    }
}

fn shell_quote_for_log(arg: &str) -> String {
    const NEEDS_QUOTE: &[char] = &[
        ' ', '\t', '\n', '\r', '\'', '"', '\\', '$', '`', '*', '?', '[', ']', '(', ')', ';', '&',
        '|', '<', '>', '#', '!',
    ];
    if !arg.is_empty() && !arg.contains(NEEDS_QUOTE) {
        return arg.to_owned();
    }
    let escaped = arg.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn format_git_command_for_log(cmd: &Command) -> String {
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // Skip the internal leading `-C <repo_root>` added by `git_command`.
    let display_args = if args.len() >= 2 && args[0] == "-C" {
        &args[2..]
    } else {
        &args[..]
    };
    let mut out = String::from("$ git");
    for arg in display_args {
        out.push(' ');
        out.push_str(&shell_quote_for_log(arg));
    }
    out
}

const MAX_STREAM_CHUNK_BYTES: usize = 8 * 1024;

/// Decodes the valid UTF-8 prefix of `buf` (replacing invalid sequences with
/// U+FFFD), retaining any incomplete trailing multi-byte sequence in `buf`
/// until `eof` so multi-byte characters split across pipe reads stay intact.
fn decode_utf8_prefix_lossy(buf: &mut Vec<u8>, eof: bool) -> String {
    let mut out = String::new();
    while !buf.is_empty() {
        match std::str::from_utf8(buf) {
            Ok(valid) => {
                out.push_str(valid);
                buf.clear();
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    // Safety: `from_utf8` verified `buf[..valid_up_to]` is valid UTF-8.
                    out.push_str(std::str::from_utf8(&buf[..valid_up_to]).unwrap());
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        buf.drain(..valid_up_to + bad_len);
                    }
                    None => {
                        if eof {
                            out.push('\u{FFFD}');
                            buf.clear();
                        } else if valid_up_to > 0 {
                            buf.drain(..valid_up_to);
                        }
                        break;
                    }
                }
            }
        }
    }
    out
}

/// Streams a subprocess pipe into `sink` in bounded chunks, splitting on both
/// `\n` and `\r` (collapsing `\r\n` across buffer boundaries) so live progress
/// updates appear immediately without unbounded line buffering.
fn stream_pipe_lines<R: Read>(reader: R, sink: &MutationLogSink<'_>) {
    let mut buf_reader = BufReader::new(reader);
    let mut raw = Vec::new();
    let mut pending_cr = false;

    loop {
        let avail = match buf_reader.fill_buf() {
            Ok(&[]) => break,
            Ok(bytes) => bytes,
            Err(_) => break,
        };
        if pending_cr {
            pending_cr = false;
            if avail[0] == b'\n' {
                buf_reader.consume(1);
                continue;
            }
        }

        let max_take = MAX_STREAM_CHUNK_BYTES.saturating_sub(raw.len()).max(1);
        let window = &avail[..avail.len().min(max_take)];
        if let Some(pos) = window.iter().position(|&b| b == b'\n' || b == b'\r') {
            raw.extend_from_slice(&window[..pos]);
            raw.push(b'\n');
            let consumed = if window[pos] == b'\r' {
                if pos + 1 < avail.len() && avail[pos + 1] == b'\n' {
                    pos + 2
                } else {
                    pending_cr = true;
                    pos + 1
                }
            } else {
                pos + 1
            };
            buf_reader.consume(consumed);
            let text = decode_utf8_prefix_lossy(&mut raw, false);
            sink.emit_raw(text);
        } else {
            raw.extend_from_slice(window);
            let consumed = window.len();
            buf_reader.consume(consumed);
            if raw.len() >= MAX_STREAM_CHUNK_BYTES {
                let text = decode_utf8_prefix_lossy(&mut raw, false);
                sink.emit_raw(text);
            }
        }
    }

    if !raw.is_empty() {
        let text = decode_utf8_prefix_lossy(&mut raw, true);
        sink.emit_raw(text);
    }
}

fn format_exit_status(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "terminated by signal".into(),
    }
}

/// Runs a git command with non-interactive stdio, streaming combined stdout and
/// stderr line-by-line into `sink` as the process executes.
fn run_streaming_git_command(
    cmd: &mut Command,
    label: &str,
    sink: &MutationLogSink<'_>,
) -> Result<(), String> {
    sink.emit_line(&format_git_command_for_log(cmd));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0");

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let msg = format!("Failed to run {label}: {err}");
            sink.emit_line(&msg);
            return Err(msg);
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    thread::scope(|scope| {
        let stderr_handle = stderr.map(|err_pipe| {
            scope.spawn(move || {
                stream_pipe_lines(err_pipe, sink);
            })
        });
        if let Some(out_pipe) = stdout {
            stream_pipe_lines(out_pipe, sink);
        }
        if let Some(handle) = stderr_handle {
            let _ = handle.join();
        }
    });

    let status = match child.wait() {
        Ok(status) => status,
        Err(err) => {
            let msg = format!("Failed to wait for {label}: {err}");
            sink.emit_line(&msg);
            return Err(msg);
        }
    };
    if !status.success() {
        let status_desc = format_exit_status(status);
        sink.emit_line(&format!("[{label} failed ({status_desc})]"));
        return Err(format!("{label} failed ({status_desc})."));
    }
    Ok(())
}

#[cfg(test)]
fn collect_mutation_result(
    work: impl FnOnce(&(dyn Fn(String) + Sync)) -> Result<String, String>,
) -> Result<String, String> {
    let log = Mutex::new(String::new());
    match work(&|chunk| {
        log.lock().unwrap_or_else(|e| e.into_inner()).push_str(&chunk);
    }) {
        Ok(ok) => Ok(ok),
        Err(err) => {
            let captured = log.into_inner().unwrap_or_else(|e| e.into_inner());
            let trimmed = captured.trim();
            if trimmed.is_empty() || trimmed == err.trim() {
                Err(err)
            } else {
                Err(format!("{err}\n{trimmed}"))
            }
        }
    }
}

fn spawn_mutation<F>(notifier: crate::RepaintNotifier, work: F) -> Receiver<GitLogMutationEvent>
where
    F: FnOnce(&(dyn Fn(String) + Sync)) -> Result<String, String> + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let out_tx = tx.clone();
        let out_notifier = notifier.clone();
        let outcome = work(&move |chunk| {
            let _ = out_tx.send(GitLogMutationEvent::Output(chunk));
            out_notifier.request_repaint();
        });
        let _ = tx.send(GitLogMutationEvent::Finished(outcome));
        notifier.request_repaint();
    });
    rx
}

/// Fixes up `target_hash` with the selected dirty files via `git add`,
/// `git commit --fixup`, and non-interactive `git rebase -i --autosquash --autostash`.
#[cfg(test)]
pub fn inject_files_into_commit(
    repo_root: &Path,
    target_hash: &str,
    items: &[DirtyFileItem],
) -> Result<String, String> {
    collect_mutation_result(|emit| {
        inject_files_into_commit_streaming(repo_root, target_hash, items, emit)
    })
}

pub fn inject_files_into_commit_streaming(
    repo_root: &Path,
    target_hash: &str,
    items: &[DirtyFileItem],
    on_output: &(dyn Fn(String) + Sync),
) -> Result<String, String> {
    let sink = MutationLogSink::new(on_output);
    if items.is_empty() {
        let msg = "Select at least one file to inject.";
        sink.emit_line(msg);
        return Err(msg.into());
    }
    if is_commit_on_remote(repo_root, target_hash) {
        let msg = "Cannot inject into commits already on remote (@{u}).";
        sink.emit_line(msg);
        return Err(msg.into());
    }

    let mut paths: Vec<&Path> = Vec::with_capacity(items.len());
    for item in items {
        paths.push(item.path.as_path());
        if let Some(orig) = &item.orig_path {
            paths.push(orig.as_path());
        }
    }

    let mut add_cmd = git_literal_command(repo_root);
    add_cmd.args(["add", "--"]).args(&paths);
    run_streaming_git_command(&mut add_cmd, "git add", &sink)?;

    let mut commit_cmd = git_literal_command(repo_root);
    commit_cmd
        .arg("commit")
        .arg(format!("--fixup={target_hash}"))
        .arg("--")
        .args(&paths);
    run_streaming_git_command(&mut commit_cmd, "git commit --fixup", &sink)?;

    let mut rebase_cmd = git_command(repo_root);
    rebase_cmd.args(["rebase", "-i", "--autosquash", "--autostash"]);
    if commit_has_parent(repo_root, target_hash) {
        rebase_cmd.arg(format!("{target_hash}^"));
    } else {
        rebase_cmd.arg("--root");
    }
    rebase_cmd.env("GIT_SEQUENCE_EDITOR", ":");

    if let Err(err) = run_streaming_git_command(&mut rebase_cmd, "git rebase", &sink) {
        return Err(format!(
            "{err} Resolve conflicts and run 'git rebase --continue', or abort with 'git rebase --abort' and undo the fixup commit with 'git reset HEAD~1'."
        ));
    }

    let short = &target_hash[..target_hash.len().min(7)];
    Ok(format!("Injected {} file(s) into {short}.", items.len()))
}

pub fn spawn_inject_files(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    target_hash: String,
    items: Vec<DirtyFileItem>,
) -> Receiver<GitLogMutationEvent> {
    spawn_mutation(notifier, move |emit| {
        inject_files_into_commit_streaming(&repo_root, &target_hash, &items, emit)
    })
}

/// Creates a unique, owner-only temporary file in the OS temp directory using
/// `create_new(true)` so it cannot follow pre-existing symlinks or collide across tabs.
pub fn create_private_temp_file(prefix: &str, content: &str) -> Result<PathBuf, String> {
    static NEXT_NONCE: AtomicU64 = AtomicU64::new(1);
    let pid = std::process::id();
    let temp_dir = std::env::temp_dir();
    for _ in 0..32 {
        let nonce = NEXT_NONCE.fetch_add(1, Ordering::Relaxed);
        let path = temp_dir.join(format!("{prefix}-{pid}-{nonce}.txt"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                file.write_all(content.as_bytes())
                    .map_err(|err| format!("Failed to write temp file: {err}"))?;
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("Failed to create temp file: {err}")),
        }
    }
    Err("Failed to allocate a unique temporary file.".into())
}

/// Amends/rewords the commit message of `target_hash` (using `git commit --amend --only`
/// when `target_hash` is `HEAD`, or `git rebase -i --autostash` for earlier commits).
#[cfg(test)]
pub fn amend_commit_message(
    repo_root: &Path,
    target_hash: &str,
    raw_message: &str,
) -> Result<String, String> {
    collect_mutation_result(|emit| {
        amend_commit_message_streaming(repo_root, target_hash, raw_message, emit)
    })
}

pub fn amend_commit_message_streaming(
    repo_root: &Path,
    target_hash: &str,
    raw_message: &str,
    on_output: &(dyn Fn(String) + Sync),
) -> Result<String, String> {
    let sink = MutationLogSink::new(on_output);
    if is_commit_on_remote(repo_root, target_hash) {
        let msg = "Cannot amend commit message of commits already on remote (@{u}).";
        sink.emit_line(msg);
        return Err(msg.into());
    }
    let cleaned = strip_commit_message_comments(raw_message);
    if cleaned.trim().is_empty() {
        let msg = "Aborting amend: commit message is empty.";
        sink.emit_line(msg);
        return Err(msg.into());
    }

    let msg_path = match create_private_temp_file(
        &format!("contra-amend-apply-{}", &target_hash[..target_hash.len().min(12)]),
        &cleaned,
    ) {
        Ok(path) => path,
        Err(err) => {
            sink.emit_line(&err);
            return Err(err);
        }
    };

    let head_hash = run_git_text(repo_root, &["rev-parse", "--verify", "HEAD"])
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();

    let result = if head_hash == target_hash {
        let mut cmd = git_command(repo_root);
        cmd.args(["commit", "--amend", "--only", "-F"])
            .arg(&msg_path);
        run_streaming_git_command(&mut cmd, "git commit --amend", &sink).map(|()| {
            let short = &target_hash[..target_hash.len().min(7)];
            format!("Amended commit message for {short}.")
        })
    } else {
        // Rewrite `pick <abbrev>` matching $CONTRA_REWORD_TARGET to `reword` via POSIX sh
        // so any core.abbrev length is handled without external dependencies.
        let seq_editor = "sh -c 'tmp=\"$1.tmp\"; while IFS= read -r line; do case \"$line\" in pick\\ *) rest=\"${line#pick }\"; sha=\"${rest%% *}\"; if [ -n \"$sha\" ]; then case \"$CONTRA_REWORD_TARGET\" in \"$sha\"*) printf \"reword %s\\n\" \"$rest\" ;; *) printf \"%s\\n\" \"$line\" ;; esac; else printf \"%s\\n\" \"$line\"; fi ;; *) printf \"%s\\n\" \"$line\" ;; esac; done < \"$1\" > \"$tmp\" && mv \"$tmp\" \"$1\"' --";
        let msg_editor = "sh -c 'cp \"$CONTRA_COMMIT_MSG_FILE\" \"$1\"' --";

        let mut rebase_cmd = git_command(repo_root);
        rebase_cmd.args([
            "-c",
            "rebase.abbreviateCommands=false",
            "rebase",
            "-i",
            "--no-autosquash",
            "--autostash",
        ]);
        if commit_has_parent(repo_root, target_hash) {
            rebase_cmd.arg(format!("{target_hash}^"));
        } else {
            rebase_cmd.arg("--root");
        }
        rebase_cmd
            .env("CONTRA_REWORD_TARGET", target_hash)
            .env("CONTRA_COMMIT_MSG_FILE", &msg_path)
            .env("GIT_SEQUENCE_EDITOR", seq_editor)
            .env("GIT_EDITOR", msg_editor);

        match run_streaming_git_command(&mut rebase_cmd, "git rebase", &sink) {
            Ok(()) => {
                let short = &target_hash[..target_hash.len().min(7)];
                Ok(format!("Amended commit message for {short}."))
            }
            Err(err) => Err(format!(
                "{err} Resolve in your terminal with 'git rebase --continue' or 'git rebase --abort'."
            )),
        }
    };

    let _ = std::fs::remove_file(&msg_path);
    result
}

pub fn spawn_amend_commit_message(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    target_hash: String,
    raw_message: String,
) -> Receiver<GitLogMutationEvent> {
    spawn_mutation(notifier, move |emit| {
        amend_commit_message_streaming(&repo_root, &target_hash, &raw_message, emit)
    })
}

fn format_repo_summary_preview(header: &str, dir: &Path) -> String {
    let mut out = format!("\x1b[36m{header}\x1b[m\n");
    if let Some(status) = run_git_text(dir, &["-c", "color.status=always", "status", "--short"]) {
        if !status.trim().is_empty() {
            out.push('\n');
            out.push_str(&status);
        }
    }
    if let Some(log) = run_git_text(dir, &["log", "-n", "5", "--oneline", "--color=always"]) {
        if !log.trim().is_empty() {
            out.push_str("\n\x1b[36mRecent commits:\x1b[m\n");
            out.push_str(&log);
        }
    }
    out
}

fn load_row_preview(repo_root: &Path, row: &GitLogRow, submodules: &[SubmoduleInfo]) -> String {
    match row {
        GitLogRow::Commit(commit) => run_git_text(
            repo_root,
            &[
                "show",
                "--stat",
                "--color=always",
                "--format=fuller",
                &commit.full_hash,
            ],
        )
        .unwrap_or_else(|| format!("Failed to load details for commit {}.", commit.short_hash)),
        GitLogRow::LocalChanges => {
            let mut out = String::new();
            if let Some(status) = run_git_text(
                repo_root,
                &[
                    "-c",
                    "color.status=always",
                    "status",
                    "--short",
                    "--ignore-submodules",
                ],
            ) {
                if !status.trim().is_empty() {
                    out.push_str(&status);
                }
            }
            if has_head_commit(repo_root) {
                if let Some(stat) = run_git_text(
                    repo_root,
                    &[
                        "diff",
                        "--stat",
                        "--color=always",
                        "--ignore-submodules",
                        "HEAD",
                    ],
                ) {
                    if !stat.trim().is_empty() {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(&stat);
                    }
                }
            }
            if out.trim().is_empty() {
                "No local changes.".into()
            } else {
                out
            }
        }
        GitLogRow::AllSubmodules => {
            let mut out = String::new();
            if let Some(main_status) = run_git_text(
                repo_root,
                &[
                    "-c",
                    "color.status=always",
                    "status",
                    "--short",
                    "--ignore-submodules",
                ],
            ) {
                if !main_status.trim().is_empty() {
                    out.push_str("\x1b[36m=== (Main Repository) ===\x1b[m\n");
                    out.push_str(&main_status);
                    out.push('\n');
                }
            }
            for sub in submodules.iter().filter(|s| s.dirty) {
                if let Some(sub_status) =
                    run_git_text(&sub.abs_path, &["-c", "color.status=always", "status", "--short"])
                {
                    if !sub_status.trim().is_empty() {
                        out.push_str(&format!("\x1b[36m=== {} ===\x1b[m\n", sub.rel_path.display()));
                        out.push_str(&sub_status);
                        out.push('\n');
                    }
                }
            }
            if out.trim().is_empty() {
                "No dirty changes across repository or submodules.".into()
            } else {
                out
            }
        }
        GitLogRow::ParentRepo(parent_dir) => format_repo_summary_preview(
            &format!("Parent Repository: {}", parent_dir.display()),
            parent_dir,
        ),
        GitLogRow::DirtySubmodule(sub) => format_repo_summary_preview(
            &format!("Submodule: {}", sub.rel_path.display()),
            &sub.abs_path,
        ),
        GitLogRow::SubmodulesMenu => {
            if submodules.is_empty() {
                return "No initialized submodules.".into();
            }
            let mut out = String::from("\x1b[36mSubmodules (newest commit first):\x1b[m\n\n");
            for sub in submodules {
                if sub.dirty {
                    out.push_str(&format!(
                        "  {}  \x1b[31m(dirty)\x1b[m\n",
                        sub.rel_path.display()
                    ));
                } else {
                    out.push_str(&format!("  {}\n", sub.rel_path.display()));
                }
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git command should run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn parse_decorations_skips_tags_and_splits_head_pointer() {
        assert_eq!(
            parse_decorations("HEAD -> main, origin/main, tag: v1.0, feature"),
            vec!["main", "origin/main", "feature"]
        );
        assert_eq!(
            parse_decorations("HEAD -> main, main, tag: v2.0"),
            vec!["main"]
        );
        assert_eq!(parse_decorations("HEAD"), vec!["HEAD"]);
        assert_eq!(parse_decorations(""), Vec::<String>::new());
    }

    #[test]
    fn parse_git_log_output_marks_upstream_base() {
        let raw = b"aaaa1111\x1faaaa111\x1f2026-12-18 10:00:00\x1fdev@example.com\x1fHEAD -> main\x1fSecond commit\0\
bbbb2222\x1fbbbb222\x1f2026-12-17 09:00:00\x1fdev@example.com\x1forigin/main\x1fFirst commit\0";
        let mut bases = HashSet::new();
        bases.insert("bbbb2222".to_owned());
        let commits = parse_git_log_output(raw, &bases);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].short_hash, "aaaa111");
        assert_eq!(commits[0].branches, vec!["main"]);
        assert!(!commits[0].is_upstream_base);
        assert_eq!(commits[0].subject, "Second commit");
        assert!(commits[1].is_upstream_base);
        assert_eq!(commits[1].branches, vec!["origin/main"]);
    }

    #[test]
    fn load_git_log_and_build_diff_requests_work_on_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), "one\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial commit"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("sub/b.txt"), "two\n").unwrap();
        run_git(root, &["add", "sub/b.txt"]);
        run_git(root, &["commit", "-q", "-m", "add sub/b.txt"]);
        let c2 = run_git(root, &["rev-parse", "HEAD"]);

        // Clean repo: no [Local changes] row.
        let clean = load_git_log(root, None).unwrap();
        assert_eq!(clean.commit_count, 2);
        assert!(!clean.rows.iter().any(|r| matches!(r, GitLogRow::LocalChanges)));

        // Subdir filter limits commits to those touching `sub`.
        let sub_only = load_git_log(root, Some(Path::new("sub"))).unwrap();
        assert_eq!(sub_only.commit_count, 1);

        // Dirty repo: [Local changes] appears at the top.
        fs::write(root.join("a.txt"), "modified\n").unwrap();
        let dirty = load_git_log(root, None).unwrap();
        assert!(matches!(dirty.rows.first(), Some(GitLogRow::LocalChanges)));

        // Single root commit uses EMPTY_TREE_SHA..c1.
        let t1 = DiffTarget::Commit {
            full_hash: c1.clone(),
            short_hash: c1[..7].to_owned(),
        };
        let t2 = DiffTarget::Commit {
            full_hash: c2.clone(),
            short_hash: c2[..7].to_owned(),
        };
        let root_req = build_diff_request_for_targets(root, None, &t1).unwrap();
        assert!(matches!(
            root_req.left,
            GitSide::Tree { ref rev, .. } if rev == EMPTY_TREE_SHA
        ));

        // Two-commit inclusive range works in either base/current order (including equal timestamps).
        for (base, cur) in [(&t2, &t1), (&t1, &t2)] {
            let range_req = build_diff_request_for_targets(root, Some(base), cur).unwrap();
            assert!(matches!(
                range_req.left,
                GitSide::Tree { ref rev, .. } if rev == EMPTY_TREE_SHA
            ));
            assert!(matches!(
                range_req.right,
                GitSide::Tree { ref rev, .. } if rev.starts_with(&c2[..7]) || rev == &c2
            ));
        }

        // Commit + LocalChanges includes untracked against worktree.
        let wt_req =
            build_diff_request_for_targets(root, Some(&t2), &DiffTarget::LocalChanges).unwrap();
        assert!(wt_req.right.is_worktree());

        // Streaming loader emits Meta, CommitsBatch, and Done.
        let handle = spawn_git_log_stream(crate::RepaintNotifier::new(), root.to_path_buf(), None);
        let mut saw_dirty = false;
        let mut streamed_commits = 0usize;
        let mut saw_done = false;
        while let Ok(ev) = handle.rx.recv() {
            match ev {
                GitLogEvent::Meta { main_dirty, .. } => saw_dirty = main_dirty,
                GitLogEvent::CommitsBatch(batch) => streamed_commits += batch.len(),
                GitLogEvent::Done { .. } => {
                    saw_done = true;
                    break;
                }
                GitLogEvent::Error(err) => panic!("unexpected stream error: {err}"),
                GitLogEvent::UpstreamBases(_) => {}
            }
        }
        assert!(saw_dirty);
        assert_eq!(streamed_commits, 2);
        assert!(saw_done);
    }

    #[test]
    fn strip_commit_message_comments_removes_comments_and_blank_edges() {
        let raw = "\n# header comment\nFix bug\n\nBody line\n# trailing comment\n\n";
        assert_eq!(strip_commit_message_comments(raw), "Fix bug\n\nBody line\n");
        assert_eq!(strip_commit_message_comments("# only comments\n  \n"), "");
    }

    #[test]
    fn inject_and_amend_work_on_head_and_earlier_commits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "first commit"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("b.txt"), "b1\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", "-m", "second commit"]);

        // Dirty two files, inject only a.txt into c1 (root commit).
        fs::write(root.join("a.txt"), "v2\n").unwrap();
        fs::write(root.join("c.txt"), "untracked\n").unwrap();
        let dirty = list_dirty_files(root).unwrap();
        assert_eq!(dirty.len(), 2);
        let only_a: Vec<DirtyFileItem> = dirty
            .into_iter()
            .filter(|d| d.path == Path::new("a.txt"))
            .collect();
        inject_files_into_commit(root, &c1, &only_a).unwrap();

        // c.txt should still be untracked, while the root commit now has v2.
        let remaining = list_dirty_files(root).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, Path::new("c.txt"));
        let new_root = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        assert_eq!(run_git(root, &["show", &format!("{new_root}:a.txt")]), "v2");

        // Amend message on non-HEAD (root) commit.
        amend_commit_message(root, &new_root, "reworded first\n# ignored\n").unwrap();
        let reworded_root = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        assert_eq!(
            run_git(root, &["log", "-1", "--format=%s", &reworded_root]),
            "reworded first"
        );

        // Amend message on HEAD commit.
        let head = run_git(root, &["rev-parse", "HEAD"]);
        amend_commit_message(root, &head, "reworded second\n").unwrap();
        assert_eq!(
            run_git(root, &["log", "-1", "--format=%s", "HEAD"]),
            "reworded second"
        );
    }

    #[test]
    fn inject_streaming_captures_stdout_and_stderr_on_rebase_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "base\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "first"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("a.txt"), "second\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "second"]);

        // Injecting a conflicting change into c1 forces a rebase conflict when replaying c2.
        fs::write(root.join("a.txt"), "conflicting\n").unwrap();
        let dirty = list_dirty_files(root).unwrap();
        let log = Mutex::new(String::new());
        let res = inject_files_into_commit_streaming(root, &c1, &dirty, &|chunk| {
            log.lock().unwrap().push_str(&chunk);
        });
        assert!(res.is_err(), "expected rebase conflict error");
        let full_log = log.into_inner().unwrap();
        assert!(full_log.contains("$ git add -- a.txt"), "log:\n{full_log}");
        assert!(
            full_log.contains(&format!("$ git commit --fixup={c1}")),
            "log:\n{full_log}"
        );
        assert!(full_log.contains("$ git rebase"), "log:\n{full_log}");
        assert!(
            full_log.contains("CONFLICT"),
            "expected stdout CONFLICT details in streamed log:\n{full_log}"
        );
        assert!(
            full_log.contains("[git rebase failed (exit code"),
            "expected exit code marker in streamed log:\n{full_log}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn amend_streaming_captures_both_stdout_and_stderr_from_failing_hook() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);

        let hook_path = root.join(".git/hooks/commit-msg");
        fs::write(
            &hook_path,
            "#!/bin/sh\necho 'hook-stdout-line'\necho 'hook-stderr-line' >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

        let log = Mutex::new(String::new());
        let res = amend_commit_message_streaming(root, &head, "updated message\n", &|chunk| {
            log.lock().unwrap().push_str(&chunk);
        });
        assert!(res.is_err(), "expected commit-msg hook failure");
        let full_log = log.into_inner().unwrap();
        assert!(
            full_log.contains("$ git commit --amend --only -F"),
            "log:\n{full_log}"
        );
        assert!(
            full_log.contains("hook-stdout-line"),
            "expected hook stdout in streamed log:\n{full_log}"
        );
        assert!(
            full_log.contains("hook-stderr-line"),
            "expected hook stderr in streamed log:\n{full_log}"
        );
        assert!(
            full_log.contains("[git commit --amend failed (exit code 1)]"),
            "log:\n{full_log}"
        );
    }

    #[test]
    fn stream_pipe_lines_handles_cr_crlf_utf8_boundaries_and_log_formatting() {
        // Test bare \r, \r\n, multi-byte UTF-8 split across MAX_STREAM_CHUNK_BYTES,
        // and trailing text without newline followed by emit_line.
        let mut payload = Vec::new();
        payload.extend_from_slice(b"10%\r50%\r100%\r\n");
        let pad_len = MAX_STREAM_CHUNK_BYTES - 1;
        payload.extend(std::iter::repeat(b'x').take(pad_len));
        // 4-byte UTF-8 character straddling the MAX_STREAM_CHUNK_BYTES boundary.
        payload.extend_from_slice("🚀".as_bytes());
        payload.extend_from_slice(b"tail");

        let chunks = Mutex::new(Vec::new());
        let emit = |chunk| {
            chunks.lock().unwrap().push(chunk);
        };
        let sink = MutationLogSink::new(&emit);
        stream_pipe_lines(std::io::Cursor::new(payload), &sink);
        sink.emit_line("[done]");

        let chunks = chunks.into_inner().unwrap();
        assert_eq!(chunks[0], "10%\n");
        assert_eq!(chunks[1], "50%\n");
        assert_eq!(chunks[2], "100%\n");
        let combined: String = chunks.into_iter().collect();
        assert!(
            combined.contains("🚀tail\n[done]\n"),
            "split UTF-8 char and trailing newline boundary should stay intact"
        );
        assert!(
            !combined.contains('\u{FFFD}'),
            "valid split UTF-8 must not produce replacement chars"
        );

        let mut cmd = git_command(Path::new("/tmp/some repo"));
        cmd.args(["add", "--", "plain.txt", "file with spaces.txt", "it's.txt"]);
        assert_eq!(
            format_git_command_for_log(&cmd),
            "$ git add -- plain.txt 'file with spaces.txt' 'it'\\''s.txt'"
        );
    }

    #[test]
    fn amend_streaming_reword_on_earlier_commit_streams_rebase_command() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "first"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("b.txt"), "v2\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", "-m", "second"]);

        let log = Mutex::new(String::new());
        amend_commit_message_streaming(root, &c1, "reworded earlier\n", &|chunk| {
            log.lock().unwrap().push_str(&chunk);
        })
        .unwrap();
        let full_log = log.into_inner().unwrap();
        assert!(
            full_log.contains("$ git -c rebase.abbreviateCommands=false rebase -i"),
            "log:\n{full_log}"
        );
        let new_root = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        assert_eq!(
            run_git(root, &["log", "-1", "--format=%s", &new_root]),
            "reworded earlier"
        );
    }
}
