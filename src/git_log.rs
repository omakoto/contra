use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::git_vcs::{
    get_submodule_paths, git_command, has_head_commit, GitDiffMode, GitDiffRequest, GitSide,
    EMPTY_TREE_SHA,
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
}
